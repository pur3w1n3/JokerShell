//! VNC/RFB 客户端：版本协商、安全类型、像素格式、编码回退决策 + 真实 wire I/O。
//! 协议状态机为纯逻辑可单测；`client` 模块提供 TCP 握手与帧缓冲解码。

pub mod client;
pub mod codec;

use jsh_core::{DomainError, Result};

pub use client::{Framebuffer, VncCancelHandle, VncClient, VncWriter};

/// 剪贴板文本上限（字节）：接收 ServerCutText 与发送 ClientCutText 共用。
/// 超出上限的服务器剪贴板消息会被完整排空后忽略，避免内存耗尽与流错位。
pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;

/// RFB 协议版本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RfbVersion {
    V3_3,
    V3_7,
    V3_8,
    /// RFB 4.0。握手与安全类型列表流程与 3.7/3.8 相同；4.0 的
    /// ExtendedDesktopSize 伪编码已支持（含屏幕布局解析）。
    /// 握手通常回落到 3.8（双方最高公共版本）。
    V4_0,
}

impl RfbVersion {
    /// 解析服务器版本行 "RFB 003.008\n"。
    pub fn parse(line: &[u8]) -> Result<Self> {
        let s = String::from_utf8_lossy(line);
        let s = s.trim();
        if !s.starts_with("RFB ") {
            return Err(DomainError::protocol("vnc", "无效的 RFB 版本头"));
        }
        match s.split_whitespace().nth(1) {
            Some("003.003") => Ok(Self::V3_3),
            Some("003.007") => Ok(Self::V3_7),
            Some("003.008") => Ok(Self::V3_8),
            Some("004.000") => Ok(Self::V4_0),
            Some(v) => Err(DomainError::protocol("vnc", format!("不支持的版本: {v}"))),
            None => Err(DomainError::protocol("vnc", "版本行缺少版本号")),
        }
    }

    pub fn client_line(self) -> &'static str {
        match self {
            Self::V3_3 => "RFB 003.003\n",
            Self::V3_7 => "RFB 003.007\n",
            Self::V3_8 => "RFB 003.008\n",
            Self::V4_0 => "RFB 004.000\n",
        }
    }

    /// 取双方都支持的最高版本（枚举序即版本序）。
    pub fn negotiate(client: Self, server: Self) -> Self {
        if (client as u8) <= (server as u8) {
            client
        } else {
            server
        }
    }
}

/// RFB 安全类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SecurityType {
    None = 1,
    VncAuth = 2,
    Tight = 16,
    Ultra = 17,
    Tls = 18,
    VeNCrypt = 19,
}

impl SecurityType {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::None,
            2 => Self::VncAuth,
            16 => Self::Tight,
            17 => Self::Ultra,
            18 => Self::Tls,
            19 => Self::VeNCrypt,
            _ => return None,
        })
    }
}

/// VeNCrypt 子类型（RFB 扩展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VeNCryptSubtype {
    Plain = 256,
    TlsNone = 257,
    TlsVnc = 258,
    TlsPlain = 259,
    X509None = 260,
    X509Vnc = 261,
    X509Plain = 262,
}

impl VeNCryptSubtype {
    pub fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            256 => Self::Plain,
            257 => Self::TlsNone,
            258 => Self::TlsVnc,
            259 => Self::TlsPlain,
            260 => Self::X509None,
            261 => Self::X509Vnc,
            262 => Self::X509Plain,
            _ => return None,
        })
    }

    /// 是否需要先完成 TLS 升级。
    pub fn needs_tls(self) -> bool {
        matches!(
            self,
            Self::TlsNone
                | Self::TlsVnc
                | Self::TlsPlain
                | Self::X509None
                | Self::X509Vnc
                | Self::X509Plain
        )
    }

    /// X509 变体在 TLS 之前有证书链前导。
    pub fn is_x509(self) -> bool {
        matches!(self, Self::X509None | Self::X509Vnc | Self::X509Plain)
    }

    /// 该子类型选完后的认证数据格式。
    ///
    /// Plain 家族直接发送「u32 长度 + 用户名」「u32 长度 + 密码」两个字符串；
    /// Vnc 家族是标准 VNC Auth（16 字节 DES 挑战-应答），用户名完全不参与；
    /// None 家族没有任何凭证交换。三者 wire 格式互不相同，不能混用。
    pub fn auth_kind(self) -> VeNCryptAuthKind {
        match self {
            Self::Plain | Self::TlsPlain | Self::X509Plain => VeNCryptAuthKind::PlainCredentials,
            Self::TlsVnc | Self::X509Vnc => VeNCryptAuthKind::VncAuth,
            Self::TlsNone | Self::X509None => VeNCryptAuthKind::None,
        }
    }
}

/// VeNCrypt 子类型的三种认证数据格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VeNCryptAuthKind {
    /// 明文凭证：u32 长度前缀的用户名 + 密码（Plain/TlsPlain/X509Plain）。
    PlainCredentials,
    /// VNC Auth：16 字节 DES 挑战-应答（TlsVnc/X509Vnc）。
    VncAuth,
    /// 无凭证交换（TlsNone/X509None）。
    None,
}

/// 客户端凭证（决定安全类型选择策略）。
#[derive(Debug, Clone, Default)]
pub struct VncCredentials {
    pub username: Option<String>,
    pub password: Option<String>,
}

/// TLS 服务器证书校验策略（默认 `SystemRoots`：校验系统根证书与主机名）。
/// 自签证书服务器应显式使用 `Pinned`（建议）或显式选择 `AcceptAny`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum VncTlsPolicy {
    /// 接受任意证书，不校验证书链与主机名（仅显式 opt-in 时使用）。
    AcceptAny,
    /// 系统根证书校验（加载系统根失败时回退 webpki 内置根），同时校验主机名。
    #[default]
    SystemRoots,
    /// 证书固定：只信任给定的 DER 编码证书，同时由 rustls 校验主机名。
    Pinned(Vec<Vec<u8>>),
}

impl VncTlsPolicy {
    /// 解析连接配置里的 `vnc_tls_policy` 字符串。
    ///
    /// - `""`（旧版本持久化配置缺少该字段时的 serde 默认值）→ `AcceptAny`，
    ///   保持旧自签证书服务器可用；
    /// - `"acceptAny"` 及下划线/连字符变体 → `AcceptAny`；
    /// - `"systemRoots"` 及变体（以及其他未知值）→ `SystemRoots`（严格校验）。
    ///
    /// `Pinned` 需要 DER 证书数据，不能从字符串构造，需直接传入枚举值。
    pub fn from_config_str(value: &str) -> Self {
        match value.trim() {
            "" | "acceptAny" | "accept_any" | "accept-any" => Self::AcceptAny,
            _ => Self::SystemRoots,
        }
    }
}

/// 依据服务器提供的安全类型列表与客户端凭证，返回按优先级排列的候选安全类型。
///
/// - 有凭证（用户名/密码）：`VeNCrypt > Tls > VncAuth > None`
///   - 仅在没有 TLS/VeNCrypt 且提供密码时才使用明文 DES 的 VncAuth；
///   - `None` 仅作为最后兜底（例如 RFB 3.3 服务器单方面选择 None、或旧设备只开放无密码访问），
///     不再因为“已保存凭证”而硬性拒绝连接；客户端会在日志中给出降级警告。
/// - 无凭证：`VeNCrypt`（匿名 TLS 子类型）> `Tls > None`。
/// - 仅返回服务器实际提供、且客户端可执行的类型（例如无密码不会列 VncAuth）。
///
/// 调用方（握手）按此顺序逐个尝试；某个类型的协商/子类型/TLS 失败时重新连接
/// 并尝试下一个候选，而不是直接失败。
pub fn security_candidates(supported: &[u8], creds: &VncCredentials) -> Vec<SecurityType> {
    let has_user = !creds.username.as_deref().unwrap_or("").is_empty();
    let has_pass = !creds.password.as_deref().unwrap_or("").is_empty();
    let has_creds = has_user || has_pass;
    let mut types: Vec<SecurityType> = supported
        .iter()
        .filter_map(|&b| SecurityType::from_u8(b))
        .collect();
    types.sort();
    types.dedup();

    let order: &[SecurityType] = if has_creds {
        if has_pass {
            &[
                SecurityType::VeNCrypt,
                SecurityType::Tls,
                SecurityType::VncAuth,
                SecurityType::None,
            ]
        } else {
            // 只有用户名没有密码：VncAuth 不可用，仍可尝试匿名 TLS 或 None。
            &[SecurityType::VeNCrypt, SecurityType::Tls, SecurityType::None]
        }
    } else {
        &[SecurityType::VeNCrypt, SecurityType::Tls, SecurityType::None]
    };
    order
        .iter()
        .copied()
        .filter(|t| types.contains(t))
        .collect()
}

/// 依据服务器提供的安全类型列表与客户端凭证，选择可用且最安全的认证方式
/// （即 [`security_candidates`] 的首个候选）。
///
/// VeNCrypt 内部子类型由 [`choose_vencrypt_subtype`] 根据凭证进一步选择。
pub fn choose_security(supported: &[u8], creds: &VncCredentials) -> Result<SecurityType> {
    let has_user = !creds.username.as_deref().unwrap_or("").is_empty();
    let has_pass = !creds.password.as_deref().unwrap_or("").is_empty();
    let mut types: Vec<SecurityType> = supported
        .iter()
        .filter_map(|&b| SecurityType::from_u8(b))
        .collect();
    types.sort();
    types.dedup();
    let offered = format!("{types:?}");

    security_candidates(supported, creds)
        .into_iter()
        .next()
        .ok_or_else(|| {
            DomainError::protocol(
                "vnc",
                format!(
                    "服务器安全类型 {offered} 与提供的凭证不匹配（用户名: {has_user}, 密码: {has_pass}）"
                ),
            )
        })
}

/// 依据凭证与服务器提供的 VeNCrypt 子类型列表，选出最安全的可用子类型。
///
/// 优先级（先加密通道、最后才回退无 TLS 的 Plain 明文）：
/// - 用户名 + 密码：`X509Plain > TlsPlain > X509Vnc > TlsVnc > Plain`
///   —— Plain 家族把凭据作为字符串发送，只有在前两者都不可用时才考虑；
///   Vnc 家族走 DES 挑战应答，但至少有 TLS 保护；
/// - 仅密码：`X509Vnc > TlsVnc` —— VNC Auth 不需要用户名；
/// - 无凭证：`X509None > TlsNone` —— 匿名 TLS，不做任何凭证交换。
pub fn choose_vencrypt_subtype(offered: &[u32], creds: &VncCredentials) -> Result<VeNCryptSubtype> {
    use VeNCryptSubtype as S;

    let has_user = !creds.username.as_deref().unwrap_or("").is_empty();
    let has_pass = !creds.password.as_deref().unwrap_or("").is_empty();
    let has = |s: S| offered.contains(&(s as u32));

    let chosen = if has_user && has_pass {
        [S::X509Plain, S::TlsPlain, S::X509Vnc, S::TlsVnc, S::Plain]
            .into_iter()
            .find(|&s| has(s))
    } else if has_pass {
        [S::X509Vnc, S::TlsVnc].into_iter().find(|&s| has(s))
    } else {
        [S::X509None, S::TlsNone].into_iter().find(|&s| has(s))
    };
    chosen.ok_or_else(|| {
        DomainError::protocol(
            "vnc",
            format!("VeNCrypt 子类型 {offered:?} 中没有与当前凭证匹配的可用变体"),
        )
    })
}

/// 编码类型（按性能优先排序的回退链）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Raw = 0,
    CopyRect = 1,
    Rre = 2,
    Hextile = 5,
    Tight = 7,
    Zrle = 16,
}

/// 编码偏好链（同时作为 SetEncodings 的声明顺序）：只包含已实现解码器的编码。
/// Zrle(16) / Tight(7)（含 JPEG 子编码）/ Hextile(5) / RRE(2) 均已实现；
/// RRE 压缩率不如 Hextile，放在 Hextile 之后、CopyRect/Raw 之前。
/// 未实现解码器的编码绝不能声明，否则服务器会选用我们解不了的编码后立刻断连
/// ——真机验证暴露过的问题。
pub const ENCODING_FALLBACK: &[Encoding] = &[
    Encoding::Zrle,
    Encoding::Tight,
    Encoding::Hextile,
    Encoding::Rre,
    Encoding::CopyRect,
    Encoding::Raw,
];

/// 伪编码：桌面尺寸变化。矩形无附加数据，w/h 即新帧缓冲尺寸。
pub const PSEUDO_ENCODING_DESKTOP_SIZE: i32 = -223;
/// 伪编码：光标形状。热点 + 像素 + 掩码，客户端只做跳过处理。
pub const PSEUDO_ENCODING_CURSOR: i32 = -239;
/// 伪编码：ExtendedDesktopSize（RFB 4.x 多屏布局）。
/// 注意 IANA 官方注册表中 Fence 是 -312，不是 -308；-308 专属于 ExtendedDesktopSize。
pub const PSEUDO_ENCODING_EXTENDED_DESKTOP_SIZE: i32 = -308;
/// 伪编码：Fence（TigerVNC）。客户端声明后服务器会先发一条 ServerFence
/// 确认扩展可用；客户端收到带 Request 位的 Fence 必须原样回应
/// （清掉 Request 位与不认识的位）。
pub const PSEUDO_ENCODING_FENCE: i32 = -312;
/// 伪编码：ContinuousUpdates（TigerVNC）。声明后服务器发 EndOfContinuousUpdates
/// 确认支持；之后客户端可发 EnableContinuousUpdates 开启/关闭连续更新。
pub const PSEUDO_ENCODING_CONTINUOUS_UPDATES: i32 = -313;

/// Tight JPEG 质量伪编码：JPEG_0（TightVNC 经典质量等级）。
/// 声明后服务器才允许在 Tight 编码中使用 JPEG 子编码（control byte sub=9）。
pub const TIGHT_JPEG_QUALITY_JPEG_0: i32 = -256;
/// Tight JPEG 质量伪编码：TIGHT_JPEG_0（TurboVNC 细粒度质量等级起点）。
pub const TIGHT_JPEG_QUALITY_TIGHT_JPEG_0: i32 = -512;

/// SetEncodings 中一并声明的伪编码（改善尺寸变化/JPEG 兼容性）。
/// Fence(-312) 与 ContinuousUpdates(-313) 已实现（消息 248 / 150 的收发与状态机），
/// 因此声明；服务器只在客户端声明后才启用对应扩展。
/// Cursor(-239) 不声明：本客户端使用本地光标、不渲染远程光标，且真机上不同服务器
/// 对 Cursor 伪编码的数据格式实现差异较大，声明反而可能因解析错位导致帧失步；
/// 万一服务器仍主动发送，read_rectangle 已按 RFC 6143 正确解析并跳过。
pub const PSEUDO_ENCODINGS: &[i32] = &[
    PSEUDO_ENCODING_DESKTOP_SIZE,
    PSEUDO_ENCODING_EXTENDED_DESKTOP_SIZE,
    PSEUDO_ENCODING_FENCE,
    PSEUDO_ENCODING_CONTINUOUS_UPDATES,
    TIGHT_JPEG_QUALITY_JPEG_0,
    TIGHT_JPEG_QUALITY_TIGHT_JPEG_0,
];

/// 根据服务器支持的编码选择最佳编码；若无交集回退到 Raw。
pub fn choose_encoding(server_supported: &[i32]) -> Encoding {
    for &candidate in ENCODING_FALLBACK {
        let id = candidate as i32;
        if server_supported.contains(&id) {
            return candidate;
        }
    }
    Encoding::Raw
}

/// 像素矩形头（FramebufferUpdate 中的一个 rectangle）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectangleHeader {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub encoding: i32,
}

impl RectangleHeader {
    /// 从 12 字节矩形头解析。
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 12 {
            return Err(DomainError::protocol("vnc", "矩形头不足 12 字节"));
        }
        let u16at = |i: usize| u16::from_be_bytes([bytes[i], bytes[i + 1]]);
        let i32at =
            |i: usize| i32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
        Ok(Self {
            x: u16at(0),
            y: u16at(2),
            width: u16at(4),
            height: u16at(6),
            encoding: i32at(8),
        })
    }

    /// Raw 编码下像素数据字节数（假设 32bpp）。
    pub fn raw_data_len(self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

/// 帧缓冲尺寸。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramebufferSize {
    pub width: u16,
    pub height: u16,
}

impl FramebufferSize {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 4 {
            return Err(DomainError::protocol("vnc", "帧缓冲尺寸不足 4 字节"));
        }
        Ok(Self {
            width: u16::from_be_bytes([bytes[0], bytes[1]]),
            height: u16::from_be_bytes([bytes[2], bytes[3]]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_versions() {
        assert_eq!(
            RfbVersion::parse(b"RFB 003.008\n").unwrap(),
            RfbVersion::V3_8
        );
        assert_eq!(
            RfbVersion::parse(b"RFB 003.003\n").unwrap(),
            RfbVersion::V3_3
        );
        // RFB 4.x：解析成功，协商时回落到 3.8（客户端最高版本）。
        assert_eq!(
            RfbVersion::parse(b"RFB 004.000\n").unwrap(),
            RfbVersion::V4_0
        );
        assert_eq!(RfbVersion::V4_0.client_line(), "RFB 004.000\n");
        assert!(RfbVersion::parse(b"HTTP/1.1").is_err());
    }

    #[test]
    fn negotiate_versions() {
        assert_eq!(
            RfbVersion::negotiate(RfbVersion::V3_8, RfbVersion::V3_7),
            RfbVersion::V3_7
        );
        assert_eq!(
            RfbVersion::negotiate(RfbVersion::V3_7, RfbVersion::V3_8),
            RfbVersion::V3_7
        );
        // 枚举序即版本序：与 4.0 服务器协商取双方较低的 3.8。
        assert_eq!(
            RfbVersion::negotiate(RfbVersion::V3_8, RfbVersion::V4_0),
            RfbVersion::V3_8
        );
        assert_eq!(
            RfbVersion::negotiate(RfbVersion::V4_0, RfbVersion::V3_8),
            RfbVersion::V3_8
        );
        assert_eq!(
            RfbVersion::negotiate(RfbVersion::V4_0, RfbVersion::V4_0),
            RfbVersion::V4_0
        );
    }

    #[test]
    fn choose_security_respects_credentials() {
        let pw = VncCredentials {
            username: None,
            password: Some("secret".into()),
        };
        let user_pw = VncCredentials {
            username: Some("admin".into()),
            password: Some("secret".into()),
        };
        let none = VncCredentials::default();
        // 有用户名+密码 → 优先 VeNCrypt（即使同时提供 None）
        assert_eq!(
            choose_security(&[1, 2, 19], &user_pw).unwrap(),
            SecurityType::VeNCrypt
        );
        // 仅密码 → 优先 VeNCrypt，其次 TLS，绝不在有 TLS 时选 DES VncAuth
        assert_eq!(choose_security(&[19], &pw).unwrap(), SecurityType::VeNCrypt);
        assert_eq!(
            choose_security(&[2, 19], &pw).unwrap(),
            SecurityType::VeNCrypt
        );
        assert_eq!(choose_security(&[2, 18, 19], &pw).unwrap(), SecurityType::VeNCrypt);
        assert_eq!(choose_security(&[2, 18], &pw).unwrap(), SecurityType::Tls);
        // 只有无 TLS 的 VNC Auth 时，带密码仍可使用（但不会选 None）
        assert_eq!(
            choose_security(&[1, 2], &pw).unwrap(),
            SecurityType::VncAuth
        );
        // 有凭证但服务器只提供 None → 作为最后兜底仍允许连接（旧设备兼容），
        // 但候选顺序中永远排在最后。
        assert_eq!(choose_security(&[1], &pw).unwrap(), SecurityType::None);
        assert_eq!(choose_security(&[1], &user_pw).unwrap(), SecurityType::None);
        assert_eq!(
            security_candidates(&[1, 2, 18, 19], &pw),
            vec![
                SecurityType::VeNCrypt,
                SecurityType::Tls,
                SecurityType::VncAuth,
                SecurityType::None
            ]
        );
        assert_eq!(
            security_candidates(&[1, 2, 18, 19], &user_pw),
            vec![
                SecurityType::VeNCrypt,
                SecurityType::Tls,
                SecurityType::VncAuth,
                SecurityType::None
            ]
        );
        // 无凭证：优先 VeNCrypt，其次 TLS，最后才 None
        assert_eq!(
            choose_security(&[1, 2, 19], &none).unwrap(),
            SecurityType::VeNCrypt
        );
        assert_eq!(
            choose_security(&[1, 18], &none).unwrap(),
            SecurityType::Tls
        );
        assert_eq!(choose_security(&[1, 2], &none).unwrap(), SecurityType::None);
        assert_eq!(
            choose_security(&[1, 19], &none).unwrap(),
            SecurityType::VeNCrypt
        );
        // 只提供 VeNCrypt 且无凭证 → 走匿名 TLS 子类型
        assert_eq!(
            choose_security(&[19], &none).unwrap(),
            SecurityType::VeNCrypt
        );
        // 服务器只给 TLS 时作为前置升级路径（升级后重新列表）
        assert_eq!(choose_security(&[18], &pw).unwrap(), SecurityType::Tls);
        assert_eq!(choose_security(&[18], &none).unwrap(), SecurityType::Tls);
        // 凭证与服务器能力不匹配 → 明确报错（例如只有 VncAuth 但未提供密码）
        assert!(choose_security(&[99], &pw).is_err());
        assert!(choose_security(&[2], &none).is_err());
        assert!(choose_security(&[2], &VncCredentials {
            username: Some("only-user".into()),
            password: None,
        })
        .is_err());
        // 候选顺序：无凭证时无 VncAuth 候选
        assert_eq!(
            security_candidates(&[1, 2, 18, 19], &none),
            vec![SecurityType::VeNCrypt, SecurityType::Tls, SecurityType::None]
        );
    }

    #[test]
    fn vencrypt_subtype_selection_by_credentials() {
        use VeNCryptAuthKind as K;
        use VeNCryptSubtype as S;

        let user_pw = VncCredentials {
            username: Some("admin".into()),
            password: Some("secret".into()),
        };
        let pw_only = VncCredentials {
            password: Some("secret".into()),
            ..Default::default()
        };
        let none = VncCredentials::default();

        // 仅提供 Plain 家族时按 X509Plain > TlsPlain > Plain 选择。
        assert_eq!(
            choose_vencrypt_subtype(&[256, 259, 262], &user_pw).unwrap(),
            S::X509Plain
        );
        // TLS+Vnc 家族优先于无 TLS 的 Plain 明文凭证。
        assert_eq!(
            choose_vencrypt_subtype(&[256, 258, 261], &user_pw).unwrap(),
            S::X509Vnc
        );
        assert_eq!(
            choose_vencrypt_subtype(&[256, 258], &user_pw).unwrap(),
            S::TlsVnc
        );
        // 只有 Plain（无任何加密通道）才回退 Plain。
        assert_eq!(
            choose_vencrypt_subtype(&[256], &user_pw).unwrap(),
            S::Plain
        );
        assert_eq!(
            choose_vencrypt_subtype(&[256, 259], &user_pw).unwrap(),
            S::TlsPlain
        );
        // 凭据齐全但服务器只提供 DES 家族（曾经的缺口）。
        assert_eq!(
            choose_vencrypt_subtype(&[258, 261], &user_pw).unwrap(),
            S::X509Vnc
        );
        assert_eq!(
            choose_vencrypt_subtype(&[258], &user_pw).unwrap(),
            S::TlsVnc
        );
        // 只有密码时 Plain 家族不可用（缺用户名），选 Vnc 家族。
        assert_eq!(
            choose_vencrypt_subtype(&[256, 258, 261], &pw_only).unwrap(),
            S::X509Vnc
        );
        // 无凭证 → 匿名 TLS。
        assert_eq!(
            choose_vencrypt_subtype(&[256, 257, 260], &none).unwrap(),
            S::X509None
        );
        assert_eq!(choose_vencrypt_subtype(&[257], &none).unwrap(), S::TlsNone);
        // 没有与凭证匹配的变体 → 明确报错，而不是误用错误的线格式。
        assert!(choose_vencrypt_subtype(&[256, 259], &pw_only).is_err());
        assert!(choose_vencrypt_subtype(&[258, 261], &none).is_err());

        // 认证数据格式映射：三种家族互不混用。
        assert_eq!(S::Plain.auth_kind(), K::PlainCredentials);
        assert_eq!(S::TlsPlain.auth_kind(), K::PlainCredentials);
        assert_eq!(S::X509Plain.auth_kind(), K::PlainCredentials);
        assert_eq!(S::TlsVnc.auth_kind(), K::VncAuth);
        assert_eq!(S::X509Vnc.auth_kind(), K::VncAuth);
        assert_eq!(S::TlsNone.auth_kind(), K::None);
        assert_eq!(S::X509None.auth_kind(), K::None);
    }

    #[test]
    fn tls_policy_default_is_secure() {
        // 默认必须严格校验系统根证书与主机名，不能静默接受任意证书。
        assert_eq!(VncTlsPolicy::default(), VncTlsPolicy::SystemRoots);
        assert_ne!(VncTlsPolicy::AcceptAny, VncTlsPolicy::SystemRoots);
        assert!(matches!(
            VncTlsPolicy::Pinned(vec![vec![1, 2, 3]]),
            VncTlsPolicy::Pinned(ref v) if v.len() == 1
        ));
        // 配置映射：旧配置空串保持兼容（AcceptAny）；显式 systemRoots 才严格校验。
        assert_eq!(VncTlsPolicy::from_config_str(""), VncTlsPolicy::AcceptAny);
        assert_eq!(
            VncTlsPolicy::from_config_str("acceptAny"),
            VncTlsPolicy::AcceptAny
        );
        assert_eq!(
            VncTlsPolicy::from_config_str("systemRoots"),
            VncTlsPolicy::SystemRoots
        );
        assert_eq!(
            VncTlsPolicy::from_config_str("unknown"),
            VncTlsPolicy::SystemRoots
        );
    }

    #[test]
    fn encoding_fallback() {
        // Zrle/Tight 的非 JPEG 子集已实现，优先于 Hextile；RRE 在 Hextile 之后。
        assert_eq!(choose_encoding(&[0, 5, 7, 16]), Encoding::Zrle);
        assert_eq!(choose_encoding(&[0, 5, 7]), Encoding::Tight);
        assert_eq!(choose_encoding(&[0, 2, 5]), Encoding::Hextile);
        assert_eq!(choose_encoding(&[0, 2]), Encoding::Rre);
        assert_eq!(choose_encoding(&[0]), Encoding::Raw);
        assert_eq!(choose_encoding(&[999]), Encoding::Raw);
        // 伪编码随 SetEncodings 声明，但不参与 choose_encoding。
        assert!(PSEUDO_ENCODINGS.contains(&PSEUDO_ENCODING_DESKTOP_SIZE));
        // Cursor 不声明：本地光标 + 真机兼容性；read_rectangle 仍可解析服务器主动发送的 Cursor。
        assert!(!PSEUDO_ENCODINGS.contains(&PSEUDO_ENCODING_CURSOR));
        assert!(PSEUDO_ENCODINGS.contains(&PSEUDO_ENCODING_EXTENDED_DESKTOP_SIZE));
        assert!(PSEUDO_ENCODINGS.contains(&TIGHT_JPEG_QUALITY_JPEG_0));
        assert!(PSEUDO_ENCODINGS.contains(&TIGHT_JPEG_QUALITY_TIGHT_JPEG_0));
    }

    #[test]
    fn pseudo_encoding_values_match_iana_registry() {
        // IANA "Remote Framebuffer Encoding Types" 官方注册表核对结果：
        // -223 DesktopSize, -239 Cursor, -308 ExtendedDesktopSize,
        // -312 Fence（不是 -308）, -313 ContinuousUpdates。
        assert_eq!(PSEUDO_ENCODING_DESKTOP_SIZE, -223);
        assert_eq!(PSEUDO_ENCODING_CURSOR, -239);
        assert_eq!(PSEUDO_ENCODING_EXTENDED_DESKTOP_SIZE, -308);
        assert_eq!(PSEUDO_ENCODING_FENCE, -312);
        assert_eq!(PSEUDO_ENCODING_CONTINUOUS_UPDATES, -313);
        assert_eq!(TIGHT_JPEG_QUALITY_JPEG_0, -256);
        assert_eq!(TIGHT_JPEG_QUALITY_TIGHT_JPEG_0, -512);
        // Fence / ContinuousUpdates 已实现，必须声明，服务器才会启用扩展。
        assert!(PSEUDO_ENCODINGS.contains(&PSEUDO_ENCODING_FENCE));
        assert!(PSEUDO_ENCODINGS.contains(&PSEUDO_ENCODING_CONTINUOUS_UPDATES));
    }

    #[test]
    fn parse_rectangle_header() {
        let hdr = [0, 10, 0, 20, 0, 100, 0, 200, 0, 0, 0, 7];
        let r = RectangleHeader::parse(&hdr).unwrap();
        assert_eq!(
            (r.x, r.y, r.width, r.height, r.encoding),
            (10, 20, 100, 200, 7)
        );
        assert_eq!(r.raw_data_len(), 100 * 200 * 4);
    }

    #[test]
    fn parse_fb_size() {
        let size = FramebufferSize::parse(&[0x07, 0x80, 0x04, 0xB0]).unwrap();
        assert_eq!((size.width, size.height), (1920, 1200));
    }
}
