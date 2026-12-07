use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::{GroupId, ProfileId, SessionId, TabId, TransferId};
use crate::state_machine::{SessionState, TransferState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Protocol {
    Ssh,
    Rdp,
    Vnc,
    Telnet,
    Local,
    /// FTP / FTPS（显式 TLS 由 options.ftps 决定，不单独增加枚举变体）。
    Ftp,
    /// SMB2/3（支持密码 / NT hash pass-the-hash）
    Smb,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeColor {
    /// 十六进制 RGB，如 #2F4A6D
    Hex(String),
    Named(String),
}

/// 指向 keyring 的键，绝不存明文。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CredentialRef(pub String);

impl CredentialRef {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolOptions {
    /// 开启 SSH legacy host key / KEX 以兼容老服务器。
    pub legacy_algorithms: bool,
    /// RDP 后端选择：modern(纯 Rust) / legacy(FreeRDP 兜底) / auto(探测)。
    pub rdp_backend: RdpBackendChoice,
    pub color_depth: ColorDepth,
    /// 认证方式偏好顺序（SSH）。空 = 自动（按服务器 advertised methods 协商）。
    #[serde(default)]
    pub auth_preference: Vec<AuthMethod>,
    /// RDP 域名（本地账号留空，服务器按 NTLM 规则合并）。
    #[serde(default)]
    pub domain: String,
    /// VNC 是否启用「用户名 + 密码」认证（VeNCrypt Plain / TLSPlain）。
    /// false = 仅密码（VNC Auth DES 挑战）。
    #[serde(default)]
    pub vnc_username_auth: bool,
    /// SSH 经代理连接（SOCKS5 / HTTP CONNECT；隐私登录：服务端只记录代理出口 IP）。
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
    /// SSH 跳板机链：按顺序 client → jump_hosts[0] → jump_hosts[1] → … → target。
    /// 空 = 直连（不引入任何额外 hop）。各跳使用自身的 host/port/auth，
    /// 末跳的 direct-tcpip 通道作为目标 SSH 的底层 transport。
    #[serde(default)]
    pub jump_hosts: Vec<JumpHostConfig>,
    /// SSH 连接建立后、交互前自动执行的初始化命令（逐行顺序执行）。
    #[serde(default)]
    pub init_commands: Vec<String>,
    /// SSH 客户端标识（可选）。留空或含产品名时，SSH 后端每次连接随机选取
    /// 常见 OpenSSH/Dropbear 标识，降低固定指纹关联；不会携带本产品/库名。
    #[serde(default)]
    pub client_banner: Option<String>,
    /// 隐私登录：本地审计日志中来源主机/IP 做脱敏，命令历史仅在全局审计开启时保留。
    /// 注意：该开关不改变网络路径；隐藏真实来源 IP 需要另行配置 proxy。
    #[serde(default)]
    pub privacy_mode: bool,
    /// SSH：本连接强制开启服务端登录清理（登录即清，按本会话指纹擦除本次登录记录），
    /// 优先于全局「会话结束清理 → 服务端自动清理」。默认 false = 沿用全局设置。
    #[serde(default)]
    pub login_cleanup: bool,
    /// FTP：启用显式 TLS（AUTH TLS + PBSZ 0 + PROT P），即 FTPS。默认 false。
    #[serde(default)]
    pub ftps: bool,
    /// FTPS：仅在用户显式选择时信任自签/非法证书。默认 false（严格校验）。
    #[serde(default)]
    pub ftp_accept_invalid_certs: bool,
    /// 主机操作系统种类（统一契约见 `os_kind` 模块）。
    /// SSH 连接成功后异步探测并回写；未识别时为 None（前端展示 "unknown"）。
    #[serde(default)]
    pub os_kind: Option<String>,
    /// VNC TLS 证书策略："acceptAny"（默认，兼容自签）/ "systemRoots"（校验系统根）。
    #[serde(default)]
    pub vnc_tls_policy: String,
    pub extra: std::collections::BTreeMap<String, String>,
}

/// 主机操作系统种类：前后端共用的字符串值集合。
///
/// 空字符串 / 不在集合内的值一律视为 `unknown`。
pub mod os_kind {
    pub const WINDOWS10: &str = "windows10";
    pub const WINDOWS11: &str = "windows11";
    pub const WINDOWSSERVER: &str = "windowsserver";
    pub const UBUNTU: &str = "ubuntu";
    pub const DEBIAN: &str = "debian";
    pub const REDHAT: &str = "redhat";
    pub const CENTOS: &str = "centos";
    pub const FEDORA: &str = "fedora";
    pub const MACOS: &str = "macos";
    pub const FREEBSD: &str = "freebsd";
    pub const LINUX: &str = "linux";
    pub const ANDROID: &str = "android";
    pub const NETWORK: &str = "network";
    pub const DOCKER: &str = "docker";
    pub const UNKNOWN: &str = "unknown";

    /// 全部合法取值（供 DTO 归一化与前端契约校验）。
    pub const ALL: &[&str] = &[
        WINDOWS10,
        WINDOWS11,
        WINDOWSSERVER,
        UBUNTU,
        DEBIAN,
        REDHAT,
        CENTOS,
        FEDORA,
        MACOS,
        FREEBSD,
        LINUX,
        ANDROID,
        NETWORK,
        DOCKER,
        UNKNOWN,
    ];

    /// 把外部值归一到契约集合；未知 / 空值返回 `"unknown"`。
    pub fn normalize(value: Option<&str>) -> &str {
        match value {
            Some(v) if ALL.contains(&v) => v,
            _ => UNKNOWN,
        }
    }
}

/// 从 `/etc/os-release` 文本推断操作系统种类。纯函数、无 IO，便于单测。
///
/// 解析 `ID=`、`VERSION_ID=`、`NAME=`（值可带引号），按发行版家族映射到
/// `os_kind` 契约值；无法识别时返回 `None`（unknown）。
pub fn detect_os_kind_from_release(text: &str) -> Option<String> {
    let mut id = String::new();
    let mut version_id = String::new();
    let mut name = String::new();
    for line in text.lines() {
        let Some((key, raw)) = line.trim().split_once('=') else {
            continue;
        };
        let value = raw
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .trim()
            .to_lowercase();
        match key.trim() {
            "ID" if id.is_empty() => id = value,
            "VERSION_ID" if version_id.is_empty() => version_id = value,
            "NAME" if name.is_empty() => name = value,
            _ => {}
        }
    }
    // ID 优先；ID 缺失时回退到 NAME（兼容 "Ubuntu 22.04 LTS" 这类 NAME）。
    for candidate in [id.as_str(), name.as_str()] {
        if candidate.is_empty() {
            continue;
        }
        if let Some(kind) = os_kind_from_id(candidate, &version_id) {
            return Some(kind.to_string());
        }
    }
    None
}

fn os_kind_from_id(s: &str, version_id: &str) -> Option<&'static str> {
    if s.contains("windows") {
        return Some(os_kind_from_windows_version(version_id));
    }
    if s.contains("ubuntu") {
        return Some(os_kind::UBUNTU);
    }
    if s.contains("debian") || s.contains("raspbian") {
        return Some(os_kind::DEBIAN);
    }
    if s.contains("centos") {
        return Some(os_kind::CENTOS);
    }
    if s.contains("fedora") {
        return Some(os_kind::FEDORA);
    }
    if s.contains("redhat")
        || s.contains("rhel")
        || s.contains("rocky")
        || s.contains("alma")
        || s.contains("oracle")
        || s.contains("scientific")
    {
        return Some(os_kind::REDHAT);
    }
    const LINUX_IDS: &[&str] = &[
        "arch",
        "archlinux",
        "manjaro",
        "alpine",
        "suse",
        "opensuse",
        "linuxmint",
        "mint",
        "kali",
        "void",
        "gentoo",
        "nixos",
        "pop",
        "pop!_os",
        "elementary",
        "zorin",
        "deepin",
    ];
    if LINUX_IDS.iter().any(|k| s == *k || s.starts_with(k)) {
        return Some(os_kind::LINUX);
    }
    None
}

/// 依据 Windows 版本号细分 10 / 11 / Server；无法细分时保守归为 windows10。
fn os_kind_from_windows_version(version_id: &str) -> &'static str {
    let v = version_id.to_lowercase();
    if v.contains("server") {
        return os_kind::WINDOWSSERVER;
    }
    if v.contains("11") || v.starts_with("10.0.22") {
        return os_kind::WINDOWS11;
    }
    os_kind::WINDOWS10
}

/// 从「本机」采集到的 Windows 版本信息文本推断 os_kind。纯函数、无 IO，便于单测。
///
/// 入参可以是注册表读取结果（逐行 `Key=Value`，如 `ProductName` / `CurrentBuild` /
/// `DisplayVersion`），也可以是 `cmd /c ver` 的输出
/// （`Microsoft Windows [Version 10.0.22631.3593]`）。解析优先级：
/// 1. 含 `Server`（注册表 ProductName）→ windowsserver；
/// 2. 含 `Windows 11` → windows11；
/// 3. 提取到 build（优先 `CurrentBuild`，其次 `Version 10.0.build.rev`）：
///    build >= 22000 → windows11，否则 windows10；
/// 4. 含 `Windows 10`（无 build）→ windows10；
/// 5. 其余 → None（调用方保持 unknown / 兜底值）。
///
/// 注意：Windows 11 的注册表 `ProductName` 长期仍写作 "Windows 10 Pro"，因此
/// build 判断必须先于第 4 步的 "Windows 10" 文案判断，否则会把 Win11 误判为 Win10。
pub fn detect_local_windows_kind(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    if lower.contains("server") {
        return Some(os_kind::WINDOWSSERVER.into());
    }
    if lower.contains("windows 11") {
        return Some(os_kind::WINDOWS11.into());
    }
    if let Some(build) = extract_windows_build(&lower) {
        return Some(
            if build >= 22000 {
                os_kind::WINDOWS11
            } else {
                os_kind::WINDOWS10
            }
            .into(),
        );
    }
    if lower.contains("windows 10") {
        return Some(os_kind::WINDOWS10.into());
    }
    None
}

/// 提取 Windows build：优先 `CurrentBuild=19045` / `CurrentBuild : 19045`，
/// 其次 `Microsoft Windows [Version 10.0.22631.3593]` 中的第三段数字。
fn extract_windows_build(lower: &str) -> Option<u32> {
    for line in lower.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("currentbuild") {
            let rest = rest.trim_start_matches(['=', ' ', '\t', ':']).trim();
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(build) = digits.parse::<u32>() {
                if build > 0 {
                    return Some(build);
                }
            }
        }
    }
    if let Some(pos) = lower.find("version ") {
        let rest = &lower[pos + "version ".len()..];
        let nums: Vec<u32> = rest
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|s| s.parse::<u32>().ok())
            .take(4)
            .collect();
        // [10, 0, 22631, 3593] → 取第三段（build）。
        if nums.len() >= 3 && nums[2] > 0 {
            return Some(nums[2]);
        }
    }
    None
}

/// 代理密码在 keyring 中的引用前缀：`jokershell:proxy:<profile id>`。
/// `ProxyConfig.password` 存此引用而非明文；建立连接前由运行时取回真实密码填入内存副本。
pub const PROXY_PASSWORD_REF_PREFIX: &str = "jokershell:proxy:";

/// 连接代理（SSH）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyConfig {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProxyKind {
    Socks5,
    Http,
}

/// SSH 跳板机的认证方式。
///
/// 与 `Secret` 一样，敏感字段（密码 / 私钥）禁止 Debug 输出明文。
/// `Ref` 存 keyring 引用键，需 app 层提供 resolver 解析成 `Credential`。
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum JumpAuth {
    /// 让 ssh-agent 依次尝试全部身份。
    #[default]
    Agent,
    /// 明文密码（运行时值；持久化时应优先使用 `Ref`）。
    Password(String),
    /// 内联私钥内容（仅在内存中解析，绝不落盘）。
    PrivateKey {
        content: String,
        passphrase: Option<String>,
    },
    /// 凭证引用（keyring key），由 app 层 resolver 解析成 `Credential`。
    Ref(String),
}

impl std::fmt::Debug for JumpAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Agent => f.write_str("Agent"),
            Self::Password(_) => f.write_str("Password(***)"),
            Self::PrivateKey { .. } => f.write_str("PrivateKey(***)"),
            Self::Ref(k) => f.debug_tuple("Ref").field(k).finish(),
        }
    }
}

/// 单级 SSH 跳板机（堡垒机）配置。
///
/// 多级按顺序串联：client → jump1 → jump2 → … → target。
/// `port` 缺省为 22，`auth` 缺省为 `Agent`，`proxy` 缺省为 None（直连该跳）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpHostConfig {
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub username: String,
    #[serde(default)]
    pub auth: JumpAuth,
    /// 跳板机自身也可经 SOCKS5 / HTTP 代理连接（可选）。
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
}

/// 跳板机默认 SSH 端口（供 serde 与 `Default` 共用）。
pub fn default_ssh_port() -> u16 {
    22
}

impl Default for JumpHostConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: default_ssh_port(),
            username: String::new(),
            auth: JumpAuth::default(),
            proxy: None,
        }
    }
}

/// 可声明的认证方式（SSH）。服务器 advertised methods 会参与最终选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthMethod {
    /// ssh-agent（Windows named pipe / SSH_AUTH_SOCK）。
    Agent,
    /// 公钥（私钥文件/内容，可多个）。
    PublicKey,
    /// 密码。
    Password,
    /// keyboard-interactive（用密码应答提示）。
    KeyboardInteractive,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RdpBackendChoice {
    #[default]
    Auto,
    Modern,
    Legacy,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorDepth {
    Bit8,
    Bit16,
    #[default]
    Bit24,
    Bit32,
}

impl ColorDepth {
    pub fn bits(self) -> u8 {
        match self {
            Self::Bit8 => 8,
            Self::Bit16 => 16,
            Self::Bit24 => 24,
            Self::Bit32 => 32,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub id: ProfileId,
    pub name: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    /// 主凭证引用（认证时最先尝试）。
    pub credential_ref: CredentialRef,
    /// 附加凭证引用（SSH 多密钥场景：按序尝试，主凭证之后、agent 之前）。
    #[serde(default)]
    pub extra_credentials: Vec<CredentialRef>,
    pub group_id: Option<GroupId>,
    pub color: Option<ThemeColor>,
    pub options: ProtocolOptions,
    pub tags: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl ConnectionProfile {
    pub fn new(
        name: impl Into<String>,
        protocol: Protocol,
        host: impl Into<String>,
        port: u16,
    ) -> Self {
        let now = Utc::now();
        // 只分配一次：凭证键必须指向本 profile 自身的 id，否则 keyring 中
        // 的 `jokershell:profile:<id>` 与实际 profile.id 对不上，且每个 profile
        // 会白白消耗两个 ProfileId。
        let id = ProfileId::next();
        Self {
            id,
            name: name.into(),
            protocol,
            host: host.into(),
            port,
            credential_ref: CredentialRef::new(format!("jokershell:profile:{}", id.get())),
            extra_credentials: Vec::new(),
            group_id: None,
            color: None,
            options: ProtocolOptions::default(),
            tags: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    pub fn endpoint(&self) -> String {
        // IPv6 必须加方括号，否则 host:port 无法区分（::1:22 是地址还是 ::1 的 22 端口）。
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// 全部凭证引用（主凭证在前，附加凭证按序在后）。
    pub fn credential_refs(&self) -> Vec<CredentialRef> {
        let mut refs = Vec::with_capacity(self.extra_credentials.len() + 1);
        refs.push(self.credential_ref.clone());
        refs.extend(self.extra_credentials.iter().cloned());
        refs
    }
}

// ─── 自定义分组（复用 tags 机制）──────────────────────────────────────────
//
// 分组以 `group:<分组名>` 形式的 tag 存储，兼容旧数据（旧 profile 没有该 tag，
// `group_of` 返回 None 即可）。分组名可含中文/空格；每个连接至多一个分组 tag，
// 历史脏数据可能残留多个，`group_of` 取第一个，`set_group` 会全部清理。

pub const GROUP_TAG_PREFIX: &str = "group:";

/// `ProtocolOptions.extra` 键：RDP NT hash 连接前自动启用受限管理员。
/// 值为 `"1"` 表示开启；缺失 / 其它值按关闭处理（兼容旧配置）。
pub const AUTO_ENABLE_RESTRICTED_ADMIN_EXTRA: &str = "auto_enable_restricted_admin";

/// `ProtocolOptions.extra` 键：SSH agent 认证允许的身份指纹（逗号分隔）。
/// 缺失 / 空 = 尝试 agent 的全部身份（旧行为）。
pub const AGENT_ALLOWED_FINGERPRINTS_EXTRA: &str = "agent_allowed_fingerprints";

/// `ProtocolOptions.extra` 键：RDP 会话分辨率覆盖（连接级）。
/// 值取 [`RDP_RESOLUTION_VALUES`] 之一；缺失 / 空 = 跟随全局「界面 → 图形」设置。
pub const RDP_RESOLUTION_EXTRA: &str = "rdp_resolution";

/// `ProtocolOptions.extra` 键：RDP 会话帧率上限覆盖（连接级）。
/// 值为 [`RDP_FPS_VALUES`] 之一（字符串形式）；缺失 / 空 = 跟随全局设置。
pub const RDP_FPS_EXTRA: &str = "rdp_fps";

/// RDP 连接级分辨率可取值（`window` = 跟随窗口，依赖 DisplayControl）。
pub const RDP_RESOLUTION_VALUES: &[&str] = &["1280x720", "1600x900", "1920x1080", "window"];

/// RDP 连接级帧率可取值。
pub const RDP_FPS_VALUES: &[u32] = &[30, 60];

/// 读取 RDP 连接级分辨率覆盖；未配置 / 非法值返回 None（= 跟随全局）。
pub fn rdp_resolution_override(profile: &ConnectionProfile) -> Option<String> {
    profile
        .options
        .extra
        .get(RDP_RESOLUTION_EXTRA)
        .map(|v| v.trim().to_string())
        .filter(|v| RDP_RESOLUTION_VALUES.contains(&v.as_str()))
}

/// 读取 RDP 连接级帧率覆盖；未配置 / 非法值返回 None（= 跟随全局）。
pub fn rdp_fps_override(profile: &ConnectionProfile) -> Option<u32> {
    profile
        .options
        .extra
        .get(RDP_FPS_EXTRA)
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|v| RDP_FPS_VALUES.contains(v))
}

/// 读取 agent 允许指纹：按逗号切分、去空白与空段；未配置返回空列表（= 全部）。
pub fn agent_allowed_fingerprints(profile: &ConnectionProfile) -> Vec<String> {
    profile
        .options
        .extra
        .get(AGENT_ALLOWED_FINGERPRINTS_EXTRA)
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// RDP NT hash 连接前是否自动启用受限管理员；旧配置缺失按 false。
pub fn wants_restricted_admin_auto_enable(profile: &ConnectionProfile) -> bool {
    profile
        .options
        .extra
        .get(AUTO_ENABLE_RESTRICTED_ADMIN_EXTRA)
        .is_some_and(|v| v == "1")
}

/// 从 profile 的 tags 中读取自定义分组名；无分组返回 None。
pub fn group_of(profile: &ConnectionProfile) -> Option<String> {
    profile
        .tags
        .iter()
        .find_map(|t| t.strip_prefix(GROUP_TAG_PREFIX))
        .map(|name| name.to_string())
}

/// 设置自定义分组：移除全部旧 `group:` tag，必要时写入一个新 tag。
/// `name` 为 None / 空白字符串时只清除、不写入。调用方应先经 `validate_group_name`
/// 归一化与校验；本函数自身也会再 trim 一次，保证直接调用时同样幂等。
pub fn set_group(profile: &mut ConnectionProfile, name: Option<&str>) {
    profile.tags.retain(|t| !t.starts_with(GROUP_TAG_PREFIX));
    if let Some(name) = name {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            profile.tags.push(format!("{GROUP_TAG_PREFIX}{trimmed}"));
        }
    }
}

/// 校验并归一化分组名：
/// - 去除首尾空白；
/// - 空字符串 → `Ok(None)`（表示清除分组）；
/// - 长度（按字符计，兼容中文）1-40；
/// - 禁止控制字符（含换行、制表、NUL 等）。
///
/// 返回明确的中文错误，便于直接透传给前端。
pub fn validate_group_name(name: &str) -> std::result::Result<Option<String>, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let len = trimmed.chars().count();
    if len > 40 {
        return Err(format!("分组名不能超过 40 个字符（当前 {len} 个）"));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("分组名不能包含控制字符".into());
    }
    Ok(Some(trimmed.to_string()))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub profile_id: ProfileId,
    pub state: SessionState,
    pub tab_id: TabId,
    /// 具体协议后端的不透明句柄（进程内有效）。
    pub backend: Option<BackendHandle>,
    pub started_at: DateTime<Utc>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendHandle(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabKind {
    Terminal,
    FileManager,
    RdpView,
    VncView,
    Settings,
    Note,
    Welcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    pub id: TabId,
    pub kind: TabKind,
    pub title: String,
    pub session_id: Option<SessionId>,
    pub dirty: bool,
}

impl Tab {
    pub fn new(kind: TabKind, title: impl Into<String>) -> Self {
        Self {
            id: TabId::next(),
            kind,
            title: title.into(),
            session_id: None,
            dirty: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictPolicy {
    Overwrite,
    Skip,
    Rename,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransferTask {
    pub id: TransferId,
    pub direction: TransferDirection,
    pub session_id: SessionId,
    pub remote_path: String,
    pub local_path: PathBuf,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub state: TransferState,
    pub conflict_policy: ConflictPolicy,
}

impl TransferTask {
    pub fn new(
        direction: TransferDirection,
        session_id: SessionId,
        remote_path: impl Into<String>,
        local_path: PathBuf,
        bytes_total: u64,
    ) -> Self {
        Self {
            id: TransferId::next(),
            direction,
            session_id,
            remote_path: remote_path.into(),
            local_path,
            bytes_total,
            bytes_done: 0,
            state: TransferState::Queued,
            conflict_policy: ConflictPolicy::Rename,
        }
    }

    pub fn progress(&self) -> f32 {
        if self.bytes_total == 0 {
            return 0.0;
        }
        (self.bytes_done as f32 / self.bytes_total as f32).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub permissions: Option<String>,
    pub modified_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileMeta {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub permissions: Option<String>,
}

/// RDP / VNC 输入事件（UI → Core）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    KeyDown {
        code: u32,
        modifiers: u8,
        /// 扩展键（方向键 / Home/End / 小键盘 Enter / 右 Ctrl 等与主区或
        /// 小键盘同码的键）。RDP 靠 `KeyboardFlags::EXTENDED` 区分。
        /// serde default 兼容旧前端 / 旧测试（缺少该字段时按 false 处理）。
        #[serde(default)]
        extended: bool,
    },
    KeyUp {
        code: u32,
        modifiers: u8,
        /// 同 KeyDown：松开时 EXTENDED 必须同样置位，否则远端收不到完整按键。
        #[serde(default)]
        extended: bool,
    },
    MouseMove {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: u8,
        pressed: bool,
        x: u16,
        y: u16,
    },
    Clipboard(String),
    /// 本地文件路径列表（RDP 剪贴板文件复制，CF_HDROP；远端粘贴时按需读取）。
    ClipboardFiles(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardKind {
    Local,
    Remote,
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForwardRule {
    pub kind: ForwardKind,
    pub listen: String,
    pub target: String,
    pub session_id: SessionId,
    pub auto_reconnect: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Credential {
    pub username: String,
    pub secret: Secret,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Secret {
    Password(String),
    PrivateKey {
        key: String,
        passphrase: Option<String>,
    },
    /// OpenSSH 用户证书认证：私钥 + 随附的 `-cert.pub` 证书文本。
    ///
    /// 服务端只接受证书（不接受裸公钥）时使用（russh `authenticate_openssh_cert`）。
    /// 独立变体而非给 `PrivateKey` 增加字段：对既有数据与构造点完全向后兼容，
    /// serde 无需 `#[serde(default)]` 即可反序列化旧数据（旧变体不受影响）。
    OpenSshCertificate {
        key: String,
        passphrase: Option<String>,
        #[serde(default)]
        certificate: String,
    },
    /// RDP NTLM hash（32 位十六进制 NT hash），用于 pass-the-hash。
    NtHash(String),
    Agent,
}

/// 敏感字段禁止 Debug 输出明文。
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Password(_) => f.write_str("Password(***)"),
            Self::PrivateKey { .. } => f.write_str("PrivateKey(***)"),
            Self::OpenSshCertificate { .. } => f.write_str("OpenSshCertificate(***)"),
            Self::NtHash(_) => f.write_str("NtHash(***)"),
            Self::Agent => f.write_str("Agent"),
        }
    }
}

/// 规范化 RDP NT hash 输入，供“新建连接”和 RDP 客户端共用：
/// - 接受 `$NTLM$:` / `0x` 前缀（大小写不敏感）；
/// - 忽略空格、冒号、连字符、下划线等常见分隔符；
/// - 必须恰好 32 位十六进制（16 字节），返回小写形式。
///
/// 严格校验可避免把弱口令误当 hash 发送（服务端只会返回“认证失败”），
/// 也能让前端在保存前给出明确错误。
pub fn normalize_nt_hash(raw: &str) -> std::result::Result<String, String> {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("$ntlm$:") {
        s = rest.trim().to_string();
    } else if let Some(rest) = s.strip_prefix("0x") {
        s = rest.trim().to_string();
    }
    let cleaned: String = s
        .chars()
        .filter(|c| !matches!(c, ' ' | ':' | '-' | '_'))
        .collect();
    if cleaned.len() != 32 {
        return Err(format!(
            "NT hash 必须为 32 位十六进制（16 字节），当前长度 {}",
            cleaned.len()
        ));
    }
    if !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("NT hash 含有非十六进制字符".to_string());
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_endpoint_and_credential_is_reference() {
        let p = ConnectionProfile::new("dev", Protocol::Ssh, "10.0.0.1", 22);
        assert_eq!(p.endpoint(), "10.0.0.1:22");
        // IPv6 必须加方括号，避免与端口歧义；已带方括号的不重复包裹。
        let v6 = ConnectionProfile::new("v6", Protocol::Ssh, "::1", 22);
        assert_eq!(v6.endpoint(), "[::1]:22");
        let v6b = ConnectionProfile::new("v6", Protocol::Ssh, "[::1]", 22);
        assert_eq!(v6b.endpoint(), "[::1]:22");
        assert!(p.credential_ref.as_str().starts_with("jokershell:profile:"));
        // 凭证键必须指向本 profile 自身的 id（而不是另取的一个 ID）。
        assert_eq!(
            p.credential_ref.as_str(),
            format!("jokershell:profile:{}", p.id.get())
        );
    }

    #[test]
    fn input_event_extended_is_serde_backward_compatible() {
        // 旧前端 / 旧测试发送的 JSON 不含 extended：必须按 false 反序列化。
        let down: InputEvent =
            serde_json::from_str(r#"{"KeyDown":{"code":72,"modifiers":0}}"#).unwrap();
        assert_eq!(
            down,
            InputEvent::KeyDown {
                code: 72,
                modifiers: 0,
                extended: false
            }
        );
        let up: InputEvent =
            serde_json::from_str(r#"{"KeyUp":{"code":72,"modifiers":0}}"#).unwrap();
        assert_eq!(
            up,
            InputEvent::KeyUp {
                code: 72,
                modifiers: 0,
                extended: false
            }
        );

        // 新前端显式传 true 时无损透传到 RDP KeyboardFlags::EXTENDED。
        let ext: InputEvent =
            serde_json::from_str(r#"{"KeyDown":{"code":72,"modifiers":0,"extended":true}}"#)
                .unwrap();
        assert_eq!(
            ext,
            InputEvent::KeyDown {
                code: 72,
                modifiers: 0,
                extended: true
            }
        );
    }

    #[test]
    fn protocol_options_login_cleanup_is_serde_backward_compatible() {
        // 旧数据没有 loginCleanup 字段：必须按 false 读入（沿用全局设置）。
        let mut old = serde_json::to_value(ProtocolOptions::default()).unwrap();
        old.as_object_mut().unwrap().remove("login_cleanup");
        let old: ProtocolOptions = serde_json::from_value(old).expect("旧配置应能加载");
        assert!(!old.login_cleanup);

        let opts = ProtocolOptions {
            login_cleanup: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&opts).unwrap();
        let back: ProtocolOptions = serde_json::from_str(&json).unwrap();
        assert!(back.login_cleanup, "loginCleanup 必须无损 roundtrip");
    }

    #[test]
    fn rdp_session_spec_extra_helpers_roundtrip_and_validate() {
        let mut profile = ConnectionProfile::new("rdp", Protocol::Rdp, "h", 3389);
        // 未配置 = 跟随全局。
        assert_eq!(rdp_resolution_override(&profile), None);
        assert_eq!(rdp_fps_override(&profile), None);
        profile
            .options
            .extra
            .insert(RDP_RESOLUTION_EXTRA.into(), "1920x1080".into());
        profile
            .options
            .extra
            .insert(RDP_FPS_EXTRA.into(), "60".into());
        assert_eq!(
            rdp_resolution_override(&profile).as_deref(),
            Some("1920x1080")
        );
        assert_eq!(rdp_fps_override(&profile), Some(60));

        // 非法值按未配置处理（回退全局），不能把任意字符串带进协商。
        profile
            .options
            .extra
            .insert(RDP_RESOLUTION_EXTRA.into(), "9999x1".into());
        profile
            .options
            .extra
            .insert(RDP_FPS_EXTRA.into(), "144".into());
        assert_eq!(rdp_resolution_override(&profile), None);
        assert_eq!(rdp_fps_override(&profile), None);

        // ProtocolOptions 的 serde roundtrip 必须保留 extra 里的会话规格。
        profile
            .options
            .extra
            .insert(RDP_RESOLUTION_EXTRA.into(), "window".into());
        profile
            .options
            .extra
            .insert(RDP_FPS_EXTRA.into(), "30".into());
        let json = serde_json::to_string(&profile.options).unwrap();
        let back: ProtocolOptions = serde_json::from_str(&json).unwrap();
        assert_eq!(back, profile.options);
        assert_eq!(
            rdp_fps_override(&ConnectionProfile {
                options: back,
                ..profile
            }),
            Some(30)
        );
    }

    #[test]
    fn secret_debug_never_leaks() {
        let s = Secret::Password("hunter2".into());
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("hunter2"));
        assert_eq!(dbg, "Password(***)");

        // 证书变体的私钥/证书文本同样不得出现在 Debug 输出中。
        let c = Secret::OpenSshCertificate {
            key: "PRIVATE-KEY-MATERIAL".into(),
            passphrase: Some("PASS".into()),
            certificate: "CERT-MATERIAL".into(),
        };
        let dbg = format!("{c:?}");
        assert_eq!(dbg, "OpenSshCertificate(***)");
        assert!(!dbg.contains("PRIVATE-KEY-MATERIAL"));
        assert!(!dbg.contains("CERT-MATERIAL"));
        assert!(!dbg.contains("PASS"));
    }

    #[test]
    fn certificate_secret_serde_roundtrip() {
        // 新增证书变体：serde roundtrip 必须无损。
        let cert = Secret::OpenSshCertificate {
            key: "KEY".into(),
            passphrase: Some("PW".into()),
            certificate: "ssh-ed25519-cert-v01@openssh.com AAAA...".into(),
        };
        let json = serde_json::to_string(&cert).expect("证书凭证应可序列化");
        let back: Secret = serde_json::from_str(&json).expect("证书凭证应可反序列化");
        assert_eq!(back, cert);

        // certificate 缺省时按空串处理（serde(default)），不破坏反序列化。
        let no_cert: Secret =
            serde_json::from_str(r#"{"OpenSshCertificate":{"key":"K","passphrase":null}}"#)
                .expect("缺省 certificate 应可反序列化");
        assert_eq!(
            no_cert,
            Secret::OpenSshCertificate {
                key: "K".into(),
                passphrase: None,
                certificate: String::new(),
            }
        );

        // 旧数据（PrivateKey / Password）仍可照常反序列化 —— 向后兼容。
        let old_key: Secret =
            serde_json::from_str(r#"{"PrivateKey":{"key":"K","passphrase":null}}"#).unwrap();
        assert_eq!(
            old_key,
            Secret::PrivateKey {
                key: "K".into(),
                passphrase: None
            }
        );
        let old_pw: Secret = serde_json::from_str(r#"{"Password":"p"}"#).unwrap();
        assert_eq!(old_pw, Secret::Password("p".into()));
    }

    #[test]
    fn jump_host_config_default_and_debug_redaction() {
        let j = JumpHostConfig::default();
        assert!(j.host.is_empty());
        assert!(j.username.is_empty());
        assert_eq!(j.port, 22);
        assert_eq!(j.auth, JumpAuth::Agent);
        assert!(j.proxy.is_none());

        // 敏感字段不得出现在 Debug 输出中。
        let pw = JumpAuth::Password("s3cr3t".into());
        assert_eq!(format!("{pw:?}"), "Password(***)");
        let key = JumpAuth::PrivateKey {
            content: "PRIVATE".into(),
            passphrase: Some("PP".into()),
        };
        let dbg = format!("{key:?}");
        assert!(!dbg.contains("PRIVATE") && !dbg.contains("PP"));
        assert_eq!(dbg, "PrivateKey(***)");
        // Ref 只含 keyring key，可以展示。
        assert!(format!("{:?}", JumpAuth::Ref("jokershell:jump:1".into()))
            .contains("jokershell:jump:1"));
    }

    #[test]
    fn jump_host_config_serde_roundtrip() {
        let j = JumpHostConfig {
            host: "jump.example.com".into(),
            port: 2222,
            username: "alice".into(),
            auth: JumpAuth::PrivateKey {
                content: "-----BEGIN KEY-----".into(),
                passphrase: Some("pp".into()),
            },
            proxy: Some(ProxyConfig {
                kind: ProxyKind::Socks5,
                host: "proxy.local".into(),
                port: 1080,
                username: Some("p".into()),
                password: Some("q".into()),
            }),
        };
        let json = serde_json::to_string(&j).expect("serialize jump host");
        let back: JumpHostConfig = serde_json::from_str(&json).expect("deserialize jump host");
        assert_eq!(back, j);

        // 省略可选字段时应用默认值（port=22, auth=Agent, proxy=None）。
        let minimal = r#"{"host":"j","username":"u"}"#;
        let parsed: JumpHostConfig = serde_json::from_str(minimal).expect("minimal jump host");
        assert_eq!(parsed.host, "j");
        assert_eq!(parsed.username, "u");
        assert_eq!(parsed.port, 22);
        assert_eq!(parsed.auth, JumpAuth::Agent);
        assert!(parsed.proxy.is_none());
    }

    #[test]
    fn protocol_options_jump_hosts_backward_compatible() {
        // 老配置 JSON 不含 jump_hosts：反序列化应得到空 Vec。
        let opts = ProtocolOptions::default();
        assert!(opts.jump_hosts.is_empty());
        let mut value = serde_json::to_value(&opts).expect("serialize options");
        value
            .as_object_mut()
            .expect("options is object")
            .remove("jump_hosts");
        let back: ProtocolOptions = serde_json::from_value(value).expect("deserialize old options");
        assert!(back.jump_hosts.is_empty());

        // 带多级跳板的完整 profile 也能 roundtrip。
        let mut p = ConnectionProfile::new("jump-test", Protocol::Ssh, "target", 22);
        p.options.jump_hosts = vec![
            JumpHostConfig {
                host: "j1".into(),
                port: 22,
                username: "u1".into(),
                auth: JumpAuth::Agent,
                proxy: None,
            },
            JumpHostConfig {
                host: "j2".into(),
                port: 2222,
                username: "u2".into(),
                auth: JumpAuth::Ref("jokershell:jump:2".into()),
                proxy: None,
            },
        ];
        let json = serde_json::to_string(&p).expect("serialize profile");
        let back: ConnectionProfile = serde_json::from_str(&json).expect("deserialize profile");
        assert_eq!(back.options.jump_hosts, p.options.jump_hosts);
    }

    #[test]
    fn nt_hash_normalization_and_validation() {
        // 大写、空白、常见前缀与分隔符都应归一。
        assert_eq!(
            normalize_nt_hash("32ED87BDB5FDC5E9CBA88547376818D4").unwrap(),
            "32ed87bdb5fdc5e9cba88547376818d4"
        );
        assert_eq!(
            normalize_nt_hash("$NTLM$:32ed87bdb5fdc5e9cba88547376818d4").unwrap(),
            "32ed87bdb5fdc5e9cba88547376818d4"
        );
        assert_eq!(
            normalize_nt_hash("0x32ed87bdb5fdc5e9cba88547376818d4").unwrap(),
            "32ed87bdb5fdc5e9cba88547376818d4"
        );
        assert_eq!(
            normalize_nt_hash("32ed 87bd b5fd c5e9 cba8 8547 3768 18d4").unwrap(),
            "32ed87bdb5fdc5e9cba88547376818d4"
        );
        // 长度/字符错误必须明确拒绝，不能静默当成密码。
        assert!(normalize_nt_hash("deadbeef").is_err());
        assert!(normalize_nt_hash("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
    }

    #[test]
    fn group_set_read_clear() {
        let mut p = ConnectionProfile::new("dev", Protocol::Ssh, "10.0.0.1", 22);
        // 新连接无分组；fav/used 语义不受影响。
        assert_eq!(group_of(&p), None);
        p.tags.push("fav".to_string());
        p.tags.push("used".to_string());

        set_group(&mut p, Some("生产环境"));
        assert_eq!(group_of(&p).as_deref(), Some("生产环境"));
        assert!(p.tags.contains(&"fav".to_string()));
        assert!(p.tags.contains(&"used".to_string()));
        assert_eq!(
            p.tags
                .iter()
                .filter(|t| t.starts_with(GROUP_TAG_PREFIX))
                .count(),
            1
        );

        // 清除：None 与空串都只删 group tag。
        set_group(&mut p, None);
        assert_eq!(group_of(&p), None);
        set_group(&mut p, Some("临时"));
        set_group(&mut p, Some("   "));
        assert_eq!(group_of(&p), None);
        assert!(p.tags.contains(&"fav".to_string()));
    }

    #[test]
    fn group_multi_overwrite_keeps_only_one() {
        let mut p = ConnectionProfile::new("dev", Protocol::Ssh, "10.0.0.1", 22);
        // 模拟历史脏数据：残留多个 group tag。
        p.tags.push("group:旧A".to_string());
        p.tags.push("group:旧B".to_string());
        assert_eq!(group_of(&p).as_deref(), Some("旧A"));

        set_group(&mut p, Some("实验室"));
        assert_eq!(group_of(&p).as_deref(), Some("实验室"));
        assert_eq!(
            p.tags
                .iter()
                .filter(|t| t.starts_with(GROUP_TAG_PREFIX))
                .count(),
            1
        );
        assert!(!p.tags.iter().any(|t| t == "group:旧A" || t == "group:旧B"));
    }

    #[test]
    fn group_name_validation() {
        // 首尾空白被去除，中文/空格合法。
        assert_eq!(
            validate_group_name("  生产 环境  ").unwrap().as_deref(),
            Some("生产 环境")
        );
        // 空串（含纯空白）视为清除。
        assert_eq!(validate_group_name("").unwrap(), None);
        assert_eq!(validate_group_name("   ").unwrap(), None);
        // 长度上限按字符计（中文 40 个字符仍合法）。
        let forty = "界".repeat(40);
        assert_eq!(
            validate_group_name(&forty).unwrap().as_deref(),
            Some(forty.as_str())
        );
        let forty_one = "界".repeat(41);
        assert!(validate_group_name(&forty_one).is_err());
        // 控制字符被拒绝。
        assert!(validate_group_name("a\nb").is_err());
        assert!(validate_group_name("a\tb").is_err());
        assert!(validate_group_name("a\0b").is_err());
    }

    #[test]
    fn transfer_progress_clamps() {
        let mut t = TransferTask::new(
            TransferDirection::Upload,
            SessionId(1),
            "/remote",
            PathBuf::from("/local"),
            100,
        );
        assert_eq!(t.progress(), 0.0);
        t.bytes_done = 50;
        assert_eq!(t.progress(), 0.5);
        t.bytes_done = 500;
        assert_eq!(t.progress(), 1.0);
    }

    #[test]
    fn detect_ubuntu_2204() {
        let text = "NAME=\"Ubuntu\"\nVERSION=\"22.04.3 LTS (Jammy Jellyfish)\"\nID=ubuntu\nVERSION_ID=\"22.04\"\n";
        assert_eq!(
            detect_os_kind_from_release(text).as_deref(),
            Some(os_kind::UBUNTU)
        );
    }

    #[test]
    fn detect_debian_12() {
        let text = "PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\nNAME=\"Debian GNU/Linux\"\nID=debian\nVERSION_ID=\"12\"\n";
        assert_eq!(
            detect_os_kind_from_release(text).as_deref(),
            Some(os_kind::DEBIAN)
        );
    }

    #[test]
    fn detect_centos_7() {
        let text = "NAME=\"CentOS Linux\"\nID=\"centos\"\nVERSION_ID=\"7\"\n";
        assert_eq!(
            detect_os_kind_from_release(text).as_deref(),
            Some(os_kind::CENTOS)
        );
    }

    #[test]
    fn detect_rhel_9() {
        let text = "NAME=\"Red Hat Enterprise Linux\"\nID=\"rhel\"\nVERSION_ID=\"9.2\"\n";
        assert_eq!(
            detect_os_kind_from_release(text).as_deref(),
            Some(os_kind::REDHAT)
        );
    }

    #[test]
    fn detect_fedora() {
        let text = "NAME=Fedora\nVERSION=\"39 (Workstation Edition)\"\nID=fedora\nVERSION_ID=39\n";
        assert_eq!(
            detect_os_kind_from_release(text).as_deref(),
            Some(os_kind::FEDORA)
        );
    }

    #[test]
    fn detect_alpine_and_other_linux() {
        let alpine = "NAME=\"Alpine Linux\"\nID=alpine\nVERSION_ID=\"3.19.1\"\n";
        assert_eq!(
            detect_os_kind_from_release(alpine).as_deref(),
            Some(os_kind::LINUX)
        );
        let arch = "NAME=\"Arch Linux\"\nID=arch\n";
        assert_eq!(
            detect_os_kind_from_release(arch).as_deref(),
            Some(os_kind::LINUX)
        );
    }

    #[test]
    fn detect_unknown_and_name_fallback() {
        assert_eq!(detect_os_kind_from_release(""), None);
        assert_eq!(detect_os_kind_from_release("garbage\nno fields here"), None);
        // ID 缺失时回退到 NAME。
        let named = "NAME=\"Ubuntu 22.04 LTS\"\n";
        assert_eq!(
            detect_os_kind_from_release(named).as_deref(),
            Some(os_kind::UBUNTU)
        );
    }

    #[test]
    fn normalize_os_kind_contract() {
        assert_eq!(os_kind::normalize(None), os_kind::UNKNOWN);
        assert_eq!(os_kind::normalize(Some("")), os_kind::UNKNOWN);
        assert_eq!(os_kind::normalize(Some("bogus")), os_kind::UNKNOWN);
        assert_eq!(os_kind::normalize(Some("ubuntu")), os_kind::UBUNTU);
    }

    #[test]
    fn detect_local_windows_10_build_19045() {
        // Win10 22H2：ProductName 仍写 "Windows 10 Pro"，build 19045 < 22000。
        let text = "ProductName=Windows 10 Pro\nCurrentBuild=19045\nDisplayVersion=22H2\n";
        assert_eq!(
            detect_local_windows_kind(text).as_deref(),
            Some(os_kind::WINDOWS10)
        );
        // cmd /c ver 兜底形态。
        assert_eq!(
            detect_local_windows_kind("Microsoft Windows [Version 10.0.19045.4046]\n").as_deref(),
            Some(os_kind::WINDOWS10)
        );
    }

    #[test]
    fn detect_local_windows_11_build_22631() {
        // Win11 23H2：注册表 ProductName 历史上仍是 "Windows 10 Pro"，
        // 必须靠 build 22631 >= 22000 识别，不能被 "Windows 10" 文案带偏。
        let text = "ProductName=Windows 10 Pro\nCurrentBuild=22631\nDisplayVersion=23H2\n";
        assert_eq!(
            detect_local_windows_kind(text).as_deref(),
            Some(os_kind::WINDOWS11)
        );
        assert_eq!(
            detect_local_windows_kind("Microsoft Windows [Version 10.0.22631.3593]\n").as_deref(),
            Some(os_kind::WINDOWS11)
        );
    }

    #[test]
    fn detect_local_windows_server_2019() {
        let text =
            "ProductName=Microsoft Windows Server 2019 Standard\nCurrentBuild=17763\nDisplayVersion=1809\n";
        assert_eq!(
            detect_local_windows_kind(text).as_deref(),
            Some(os_kind::WINDOWSSERVER)
        );
        // PowerShell Caption 形态（带空格分隔的 Key : Value）也应识别。
        assert_eq!(
            detect_local_windows_kind("Microsoft Windows Server 2022 Datacenter").as_deref(),
            Some(os_kind::WINDOWSSERVER)
        );
    }

    #[test]
    fn detect_local_windows_unknown() {
        assert_eq!(detect_local_windows_kind(""), None);
        assert_eq!(detect_local_windows_kind("garbage\nno fields here"), None);
    }
}
