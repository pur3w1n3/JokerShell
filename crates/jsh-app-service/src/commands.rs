//! Tauri 命令层：前端 invoke 的入口。写操作经 EventBus 走 AppRuntime，
//! 读操作直接读 store。

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use jsh_core::{
    AuthMethod, ConnectionProfile, Credential, CredentialRef, FileSystem, ProfileId, Protocol,
    Secret, SessionId, PROXY_PASSWORD_REF_PREFIX,
};
use jsh_protocol::{Command, Event};

use crate::settings::AppSettings;
use crate::state::AppState;
use jsh_store::AppStore;

pub fn proto_name(p: Protocol) -> &'static str {
    match p {
        Protocol::Ssh => "SSH",
        Protocol::Rdp => "RDP",
        Protocol::Vnc => "VNC",
        Protocol::Telnet => "TELNET",
        Protocol::Local => "LOCAL",
        Protocol::Ftp => "FTP",
        Protocol::Smb => "SMB",
    }
}

/// 直发（不经 EventBus 命令队列）的目录列表请求 id 生成器。
/// 与 EventBus 自身的 request_id 共享同一数值空间，前端统一用 `requestId` 关联响应。
pub(crate) fn next_dir_request_id(bus: &jsh_protocol::EventBus) -> u64 {
    // 与命令队列共用同一个 request_id 计数器：前端只有一张
    // requestId → 会话映射表，两套从 1 开始的计数器撞号会串台。
    bus.next_request_id()
}

/// 压缩传输用的唯一后缀：时间戳 + 进程号 + 自增序号。
/// 仅用 pid 会让同一进程内的并发/重试互相覆盖旧归档，并可能把残留文件误判为已完成。
static TRANSFER_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_transfer_suffix() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!(
        "{}_{}_{}",
        std::process::id(),
        ms,
        TRANSFER_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// 压缩传输专用私有临时目录：首次使用时在系统临时目录下创建随机、仅当前用户可访问
/// 的目录（Unix 0700），避免可预测文件名被同机其它用户抢占或借符号链接劫持。
fn transfer_temp_dir() -> Result<&'static Path, String> {
    static DIR: OnceLock<Result<std::path::PathBuf, String>> = OnceLock::new();
    DIR.get_or_init(|| {
        let mut last_err = None;
        for _ in 0..8 {
            let suffix = rand::random::<u128>();
            let dir = std::env::temp_dir().join(format!(
                "jokershell-xfer-{}-{suffix:032x}",
                std::process::id()
            ));
            #[allow(unused_mut)]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => return Ok(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(e);
                    continue;
                }
                Err(e) => return Err(format!("创建传输临时目录失败: {e}")),
            }
        }
        Err(format!(
            "创建传输临时目录失败: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "重名冲突".to_string())
        ))
    })
    .as_ref()
    .map(std::path::PathBuf::as_path)
    .map_err(Clone::clone)
}

/// 在私有传输临时目录内生成随机归档路径（文件名不取远端/本地原名，防路径穿越）。
fn new_transfer_archive_path(prefix: &str) -> Result<std::path::PathBuf, String> {
    let dir = transfer_temp_dir()?;
    Ok(dir.join(format!("{prefix}_{:032x}.tar.gz", rand::random::<u128>())))
}

/// 远端 POSIX 路径拼接：容忍空目录、根目录与尾斜杠，绝不产生 `//name`。
fn join_remote_child(dir: &str, name: &str) -> String {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn sh_quote_posix(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// 压缩下载远端 tar 操作数校验：拒绝空名、`.`/`..` 与控制字符。
/// 以 `-` 开头的名字是合法的 POSIX 文件名；调用方已用 `--` 终止 tar 选项解析，
/// 因此这里不再拒绝。
fn validate_tar_download_base(base: &str) -> Result<(), String> {
    if base.is_empty() || base == "." || base == ".." {
        return Err("无效的远端下载路径".into());
    }
    if base.chars().any(char::is_control) {
        return Err("远端路径不能包含控制字符".into());
    }
    Ok(())
}

/// 目录下载时把远端目录 basename 映射为本地安全子目录名（防 `..`、分隔符、Windows 保留名）。
fn safe_download_root_name(remote_dir: &str) -> Result<String, String> {
    let raw = remote_dir
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("download");
    crate::transfers::safe_local_entry_name(raw)
        .map(str::to_string)
        .map_err(|e| format!("远端目录名无法安全保存到本地: {e}"))
}

/// 连接条目 DTO（前端渲染用）。
#[derive(serde::Serialize, Clone)]
pub struct ProfileDto {
    pub id: String,
    pub name: String,
    pub protocol: String,
    pub address: String,
    pub username: String,
    pub fav: bool,
    pub recent: bool,
    /// 最近一次成功连接时间（Unix ms），用于「最近使用」排序；0 = 从未使用。
    #[serde(rename = "lastUsed")]
    pub last_used: u64,
    pub domain: String,
    /// 认证方式描述（SSH: password/publickey/agent；RDP: password/nthash）。
    #[serde(rename = "authMethod")]
    pub auth_method: String,
    /// SSH 附加私钥数量。
    #[serde(rename = "extraKeys")]
    pub extra_keys: usize,
    /// 是否启用隐私登录。
    pub privacy: bool,
    /// 本连接是否强制开启服务端登录清理（登录即清，优先于全局设置）。
    #[serde(rename = "loginCleanup")]
    pub login_cleanup: bool,
    /// 主机操作系统种类（SSH 自动探测结果；未识别为 "unknown"）。
    #[serde(rename = "osKind")]
    pub os_kind: String,
    /// 自定义分组名（无分组为 null）。字段名即前端读取的 `p.group`。
    pub group: Option<String>,
    /// SSH 是否启用旧算法兼容（SHA1 KEX / CBC / 3DES），供 UI 展示「兼容模式」标记。
    #[serde(rename = "legacyAlgorithms")]
    pub legacy_algorithms: bool,
    /// RDP NT hash 连接前是否自动启用受限管理员（extra 选项，旧配置 false）。
    #[serde(rename = "autoEnableRestrictedAdmin")]
    pub auto_enable_restricted_admin: bool,
    /// SSH agent 身份筛选：允许的指纹列表（extra 选项；空 = 全部身份）。
    #[serde(rename = "agentAllowedFingerprints")]
    pub agent_allowed_fingerprints: Vec<String>,
    /// RDP 连接级分辨率覆盖（extra 选项；None = 跟随全局设置）。
    #[serde(rename = "rdpResolution")]
    pub rdp_resolution: Option<String>,
    /// RDP 连接级帧率上限覆盖（extra 选项；None = 跟随全局设置）。
    #[serde(rename = "rdpFps")]
    pub rdp_fps: Option<u32>,
    /// RDP TLS 证书校验策略（"" / "systemRoots" / "acceptInvalid"）。
    #[serde(rename = "rdpTlsCertPolicy")]
    pub rdp_tls_cert_policy: String,
    /// RDP 最低 TLS 版本（"" / "1.0" / "1.1" / "1.2" / "1.3"）。
    #[serde(rename = "rdpTlsMin")]
    pub rdp_tls_min: String,
    /// RDP 是否允许回退标准 RDP 安全层（旧服务器兼容）。
    #[serde(rename = "rdpAllowStandardSecurity")]
    pub rdp_allow_standard_security: bool,
    /// RDP 是否允许远端剪贴板文件传输（默认关闭）。
    #[serde(rename = "rdpAllowRemoteClipboardFiles")]
    pub rdp_allow_remote_clipboard_files: bool,
    /// SMB 是否启用 WMI 终端（extra["smb_wmi"] == "true"；默认 false，仅显示居中文件页面）。
    #[serde(rename = "smbWmi")]
    pub smb_wmi: bool,
    // ── 以下为编辑表单回显用的选项摘要（绝不含任何秘密）──
    /// VNC 是否启用「用户名 + 密码」认证。
    #[serde(rename = "vncUsernameAuth")]
    pub vnc_username_auth: bool,
    /// SSH 登录后初始化命令。
    #[serde(rename = "initCommands")]
    pub init_commands: Vec<String>,
    /// SSH 客户端标识（隐私）。
    #[serde(rename = "clientBanner")]
    pub client_banner: String,
    /// RDP 色彩深度位数（8/16/24/32）。
    #[serde(rename = "colorDepth")]
    pub color_depth: u8,
    /// FTP 是否启用显式 TLS（FTPS）。
    pub ftps: bool,
    /// FTPS 是否信任非法/自签证书。
    #[serde(rename = "ftpsAcceptInvalidCerts")]
    pub ftps_accept_invalid_certs: bool,
    /// VNC TLS 证书策略（acceptAny / systemRoots / pinned）。
    #[serde(rename = "vncTlsPolicy")]
    pub vnc_tls_policy: String,
    /// VNC 固定证书（pinned）模式使用的 PEM 证书文本（最多 64 KiB）。
    #[serde(rename = "vncTlsPinnedPem")]
    pub vnc_tls_pinned_pem: String,
    /// 代理摘要（不含口令）：编辑时回显；口令留空 = 保留原口令。
    pub proxy: Option<ProfileProxyDto>,
    /// 已保存的跳板机级数：编辑表单不回填秘密，留空时后端保留原链。
    #[serde(rename = "jumpHostCount")]
    pub jump_host_count: usize,
    /// 串口参数回显（仅串口连接；不含任何秘密）。
    #[serde(rename = "serial")]
    pub serial: Option<SerialConfigJson>,
    /// SMB 已选共享名（extra["smb_share"]；空 = 连接时自动选择）。
    #[serde(rename = "smbShare")]
    pub smb_share: String,
}

/// 连接代理的只读摘要（前端回显用，绝不含密码）。
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ProfileProxyDto {
    /// "socks5" | "http"
    pub kind: String,
    pub host: String,
    pub port: u16,
    pub username: String,
}

pub(crate) fn profile_dto(store: &jsh_store::AppStore, p: &ConnectionProfile) -> ProfileDto {
    let credential = store.credential(&p.credential_ref);
    let auth_method = match &credential {
        Ok(c) => match &c.secret {
            Secret::Password(_) => "password".to_string(),
            Secret::PrivateKey { .. } => "publickey".to_string(),
            Secret::OpenSshCertificate { .. } => "publickey".to_string(),
            Secret::NtHash(_) => "nthash".to_string(),
            Secret::Agent => "agent".to_string(),
        },
        Err(_) => "unknown".to_string(),
    };
    let username = credential.map(|c| c.username).unwrap_or_default();
    ProfileDto {
        id: p.id.get().to_string(),
        name: p.name.clone(),
        // 串口 profile 以 Local 承载，展示层映射回 SERIAL（无需改 jsh-core）。
        protocol: if p.options.extra.contains_key("serial_port") {
            "SERIAL".to_string()
        } else {
            proto_name(p.protocol).to_string()
        },
        address: if p.host.is_empty() {
            "127.0.0.1".to_string()
        } else {
            p.endpoint()
        },
        username,
        fav: p.tags.iter().any(|t| t == "fav"),
        recent: p.tags.iter().any(|t| t == "used" || t.starts_with("used:")),
        last_used: p
            .tags
            .iter()
            .filter_map(|t| t.strip_prefix("used:"))
            .filter_map(|v| v.parse::<u64>().ok())
            .max()
            .unwrap_or(0),
        domain: p.options.domain.clone(),
        auth_method,
        extra_keys: p.extra_credentials.len(),
        privacy: p.options.privacy_mode,
        login_cleanup: p.options.login_cleanup,
        os_kind: jsh_core::os_kind::normalize(p.options.os_kind.as_deref()).to_string(),
        group: jsh_core::group_of(p),
        legacy_algorithms: p.options.legacy_algorithms,
        auto_enable_restricted_admin: jsh_core::wants_restricted_admin_auto_enable(p),
        agent_allowed_fingerprints: jsh_core::agent_allowed_fingerprints(p),
        rdp_resolution: jsh_core::rdp_resolution_override(p),
        rdp_fps: jsh_core::rdp_fps_override(p),
        rdp_tls_cert_policy: p
            .options
            .extra
            .get(jsh_rdp::PROFILE_OPTION_TLS_CERT_POLICY)
            .cloned()
            .unwrap_or_default(),
        rdp_tls_min: p
            .options
            .extra
            .get(jsh_rdp::PROFILE_OPTION_TLS_MIN)
            .cloned()
            .unwrap_or_default(),
        rdp_allow_standard_security: p
            .options
            .extra
            .get(jsh_rdp::PROFILE_OPTION_ALLOW_STANDARD_SECURITY)
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
        rdp_allow_remote_clipboard_files: p
            .options
            .extra
            .get(jsh_rdp::PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES)
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
        smb_wmi: p.options.extra.get("smb_wmi").is_some_and(|v| v == "true"),
        vnc_username_auth: p.options.vnc_username_auth,
        init_commands: p.options.init_commands.clone(),
        client_banner: p.options.client_banner.clone().unwrap_or_default(),
        color_depth: p.options.color_depth.bits(),
        ftps: p.options.ftps,
        ftps_accept_invalid_certs: p.options.ftp_accept_invalid_certs,
        vnc_tls_policy: p.options.vnc_tls_policy.clone(),
        vnc_tls_pinned_pem: p
            .options
            .extra
            .get(crate::runtime::VNC_PINNED_PEM_EXTRA)
            .cloned()
            .unwrap_or_default(),
        proxy: p.options.proxy.as_ref().map(|px| ProfileProxyDto {
            kind: match px.kind {
                jsh_core::ProxyKind::Http => "http",
                jsh_core::ProxyKind::Socks5 => "socks5",
            }
            .to_string(),
            host: px.host.clone(),
            port: px.port,
            username: px.username.clone().unwrap_or_default(),
        }),
        jump_host_count: p.options.jump_hosts.len(),
        serial: serial_config_json_from_profile(p),
        smb_share: p
            .options
            .extra
            .get("smb_share")
            .cloned()
            .unwrap_or_default(),
    }
}

/// 从 profile 的 extra 还原串口参数（未保存的字段用默认值；无串口标记返回 None）。
fn serial_config_json_from_profile(p: &ConnectionProfile) -> Option<SerialConfigJson> {
    let port = p.options.extra.get("serial_port")?;
    let num = |key: &str, default: u64| -> u64 {
        p.options
            .extra
            .get(key)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(default)
    };
    let text = |key: &str, default: &str| -> String {
        p.options
            .extra
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    };
    Some(SerialConfigJson {
        name: Some(p.name.clone()),
        port: port.clone(),
        baud_rate: num("serial_baud_rate", 115_200) as u32,
        data_bits: num("serial_data_bits", 8) as u8,
        stop_bits: num("serial_stop_bits", 1) as u8,
        parity: text("serial_parity", "none"),
        flow_control: text("serial_flow_control", "none"),
    })
}

// 刷新连接列表可能需要读取多个系统凭证，在后台执行，避免阻塞终端首屏。
pub fn list_profiles(state: &AppState) -> Vec<ProfileDto> {
    let Some(s) = &state.store else {
        return Vec::new();
    };
    s.profiles().iter().map(|p| profile_dto(s, p)).collect()
}

/// 跳板机候选项（前端「引用已有 SSH 连接」下拉用）：已保存 SSH 连接的摘要。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JumpCandidateDto {
    pub id: String,
    pub name: String,
    pub address: String,
    pub username: String,
}

pub fn list_jump_candidates(state: &AppState) -> Vec<JumpCandidateDto> {
    let Some(s) = &state.store else {
        return Vec::new();
    };
    s.profiles()
        .iter()
        .filter(|p| p.protocol == Protocol::Ssh)
        .map(|p| JumpCandidateDto {
            id: p.id.get().to_string(),
            name: p.name.clone(),
            address: if p.host.is_empty() {
                "127.0.0.1".to_string()
            } else {
                p.endpoint()
            },
            username: s
                .credential(&p.credential_ref)
                .map(|c| c.username)
                .unwrap_or_default(),
        })
        .collect()
}

/// 单级跳板机输入（NewConnection.jumpHosts 的元素）。
///
/// `config` 摊平后与 jsh-core 的 `JumpHostConfig` 字段同形（host/port/username/auth/proxy），
/// 额外携带可选的 `profileRef`（对应 `profile_ref`）：引用已保存的 SSH 连接时，
/// app 层在保存前展开该 profile 的地址与凭证引用，jsh-ssh 仍只看到普通跳板配置。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JumpHostInput {
    #[serde(flatten)]
    pub config: jsh_core::JumpHostConfig,
    #[serde(default)]
    pub profile_ref: Option<String>,
}

/// 展开一级跳板机输入：`profileRef` 引用已保存 SSH 连接时，从存储取地址、用户名、
/// 代理与主凭证引用，覆盖手填字段。返回 `(配置, 是否来自 profileRef)`。
/// 保存连接与「测试连接」共用本函数，避免测试路径忽略表单里刚选中的跳板机链。
fn resolve_jump_host_input(
    current_profile_id: Option<ProfileId>,
    jh: &JumpHostInput,
    store: Option<&AppStore>,
) -> Result<(jsh_core::JumpHostConfig, bool), String> {
    let mut cfg = jh.config.clone();
    let Some(profile_ref) = jh
        .profile_ref
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok((cfg, false));
    };
    let target_id = profile_ref
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| "跳板机引用的 SSH 连接不存在".to_string())?;
    // 防御自引用：新建时 p.id 已分配，编辑时是原 id；命中则拒绝，避免跳板链成环。
    if current_profile_id == Some(target_id) {
        return Err("跳板机不能引用当前连接自身".into());
    }
    let store = store.ok_or_else(|| "未启用持久化存储".to_string())?;
    let target = store
        .profile(target_id)
        .ok_or_else(|| "跳板机引用的 SSH 连接不存在".to_string())?;
    if target.protocol != Protocol::Ssh {
        return Err("跳板机引用的连接不是 SSH 协议".into());
    }
    cfg.host = target.host.clone();
    cfg.port = target.port;
    cfg.username = store
        .credential(&target.credential_ref)
        .map(|c| c.username)
        .unwrap_or_default();
    cfg.auth = jsh_core::JumpAuth::Ref(target.credential_ref.as_str().to_string());
    // 被引用连接自己的代理也随跳板一起复用（密码引用在运行时/测试连接中解析）。
    cfg.proxy = target.options.proxy.clone();
    Ok((cfg, true))
}

/// 把 `ProxyConfig.password` 中的 `jokershell:proxy:*` 引用解析为明文，供一次性测试连接使用。
/// 非引用原样返回；空串视为无密码。保存到 profile 时不会调用本函数。
fn hydrate_proxy_password_for_test(
    store: Option<&AppStore>,
    password: Option<String>,
) -> Option<String> {
    let pw = password?;
    if pw.is_empty() {
        return None;
    }
    if !pw.starts_with(PROXY_PASSWORD_REF_PREFIX) {
        return Some(pw);
    }
    let cred = store?.credential(&CredentialRef::new(pw)).ok()?;
    match cred.secret {
        Secret::Password(p) => Some(p),
        _ => None,
    }
}

/// 新建连接请求（前端表单 / 原生桌面服务 API）。
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct NewConnection {
    pub name: String,
    /// 0 SSH / 1 RDP / 2 VNC / 3 Telnet / 4 FTP(FTPS)
    pub kind: i32,
    pub host: String,
    pub port: String,
    pub username: String,
    pub password: String,
    /// RDP 域名（本地账号留空）。
    pub domain: String,
    /// VNC 启用「用户名 + 密码」认证（VeNCrypt Plain）。
    pub vnc_username_auth: bool,
    /// 0 自动协商 / 1 密码 / 2 私钥（SSH）或 NT hash（RDP） / 3 agent
    pub auth_method: i32,
    /// SSH 私钥列表（内容 + 解密口令；多密钥按序尝试）。
    #[serde(default)]
    pub keys: Vec<PrivateKeyInput>,
    /// 连接代理（SSH；隐私登录）。
    #[serde(default)]
    pub proxy: Option<ProxyInput>,
    /// SSH 连接后初始化命令（逐行）。
    #[serde(default)]
    pub init_commands: Vec<String>,
    /// SSH 客户端标识（隐私）。
    #[serde(default)]
    pub client_banner: String,
    /// 隐私登录：隐藏客户端指纹 + 审计日志中脱敏来源。
    #[serde(default)]
    pub privacy_mode: bool,
    /// SSH：本连接强制开启服务端登录清理（登录即清），优先于全局设置。
    #[serde(default)]
    pub login_cleanup: bool,
    /// RDP 色彩深度位数（8/16/24/32）。
    #[serde(default)]
    pub color_depth: u8,
    /// RDP NT hash：连接前经 SMB/MS-RRP 自动启用受限管理员（直接修改目标注册表）。
    #[serde(default)]
    pub auto_enable_restricted_admin: bool,
    /// FTP：启用显式 TLS（FTPS）。默认 false。
    #[serde(default)]
    pub ftps: bool,
    /// FTPS：用户显式选择信任非法/自签证书。默认 false（严格校验）。
    #[serde(default)]
    pub ftps_accept_invalid_certs: bool,
    /// 自定义分组名（可选；空串/空白视为不分组）。
    #[serde(default)]
    pub group: Option<String>,
    /// SSH 兼容老服务器：追加 SHA1 KEX / CBC / 3DES 等旧算法（默认 false）。
    /// 旧算法不安全，仅在目标服务器不支持现代算法时开启。
    #[serde(default)]
    pub legacy_algorithms: bool,
    /// SSH 跳板机链（按顺序 client → jump_hosts[0] → … → target）。
    /// 内联认证（agent/password/privateKey）与引用凭证（ref，按 credential_ref 查库）均支持；
    /// 元素可通过 profileRef 引用已保存的 SSH 连接，保存时由 app 层展开。
    #[serde(default)]
    pub jump_hosts: Vec<JumpHostInput>,
    /// 显式清除已保存的跳板机链（表单不回填跳板秘密，空列表默认保持不变）。
    #[serde(default)]
    pub clear_jump_hosts: bool,
    /// VNC TLS 证书策略："acceptAny"（默认）/ "systemRoots" / "pinned"。
    #[serde(default)]
    pub vnc_tls_policy: String,
    /// VNC 固定证书模式（pinned）使用的 PEM 证书文本。
    #[serde(default)]
    pub vnc_tls_pinned_pem: String,
    /// SSH agent 身份筛选：允许的指纹（逗号分隔）。空 = 全部身份（旧行为）。
    #[serde(default)]
    pub agent_allowed_fingerprints: String,
    /// RDP 连接级分辨率覆盖："" / 缺失 = 跟随全局；否则 1280x720/1600x900/1920x1080/window。
    #[serde(default)]
    pub rdp_resolution: String,
    /// RDP 连接级帧率覆盖：None / 缺失 = 跟随全局；否则 30/60。
    #[serde(default)]
    pub rdp_fps: Option<u32>,
    /// RDP TLS 证书策略：""（默认 systemRoots）/ "systemRoots" / "acceptInvalid"。
    #[serde(default)]
    pub rdp_tls_cert_policy: String,
    /// RDP 最低 TLS 版本：""（默认 1.2）/ "1.0" / "1.1" / "1.2" / "1.3"。
    #[serde(default)]
    pub rdp_tls_min: String,
    /// RDP 是否允许回退标准 RDP 安全层（旧服务器兼容；默认 false）。
    #[serde(default)]
    pub rdp_allow_standard_security: bool,
    /// RDP 是否允许远端剪贴板文件传输（默认 false）。
    #[serde(default)]
    pub rdp_allow_remote_clipboard_files: bool,
    /// SMB 是否启用 WMI 终端（默认 false）。
    #[serde(default)]
    pub smb_wmi: bool,
    /// 串口参数（kind == 6）：随连接保存，之后从连接列表重连时复用。
    #[serde(default)]
    pub serial: Option<SerialConfigJson>,
    /// SMB 共享名（可选；空 = 连接时自动选择第一个可用共享）。
    #[serde(default)]
    pub smb_share: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyInput {
    /// "socks5" | "http"
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: String,
    #[serde(default)]
    pub username: String,
    /// 留空 = 保留已保存代理密码（DTO 往返可不带该字段）。
    #[serde(default)]
    pub password: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivateKeyInput {
    pub content: String,
    pub passphrase: String,
    /// OpenSSH 用户证书（`-cert.pub` 全文，可选；留空则退化为裸公钥认证）。
    /// UI 表单暂未接线，可由 API/调用方直接传入；见报告说明。
    #[serde(default)]
    pub certificate: String,
}

/// 由前端私钥输入构造凭证：附带证书文本时使用 `OpenSshCertificate` 变体，
/// 否则保持原有 `PrivateKey` 行为（完全兼容旧调用方）。
fn secret_from_key_input(key: &PrivateKeyInput) -> Secret {
    let passphrase = Some(key.passphrase.clone()).filter(|p| !p.is_empty());
    if key.certificate.trim().is_empty() {
        Secret::PrivateKey {
            key: key.content.clone(),
            passphrase,
        }
    } else {
        Secret::OpenSshCertificate {
            key: key.content.clone(),
            passphrase,
            certificate: key.certificate.clone(),
        }
    }
}

pub fn create_profile(state: &AppState, conn: NewConnection) -> Result<ProfileDto, String> {
    create_profile_impl(&state, conn)
}

/// 表单 kind → (协议, 默认端口)。新建与编辑共用，避免两处规则漂移。
fn protocol_and_default_port(kind: i32) -> (Protocol, u16) {
    match kind {
        1 => (Protocol::Rdp, 3389u16),
        2 => (Protocol::Vnc, 5900),
        3 => (Protocol::Telnet, 23),
        4 => (Protocol::Ftp, 21),
        5 => (Protocol::Smb, 445),
        // 串口：jsh-core 的 Protocol 暂无 Serial 变体（不在本次可改范围），
        // 暂用 Local 承载并在 options.extra 打 serial_port 标记；绝不落成 SSH。
        6 => (Protocol::Local, 0u16),
        // 本地终端：UI 编辑内置 Local Shell 连接时使用。
        7 => (Protocol::Local, 0u16),
        _ => (Protocol::Ssh, 22),
    }
}

const PROFILE_NAME_MAX_CHARS: usize = 256;
const PROFILE_HOST_MAX_CHARS: usize = 512;
const PROFILE_FIELD_MAX_CHARS: usize = 256;

/// 连接配置文本字段校验：拒绝控制字符（换行/CR/NUL 等）并限制长度。
fn validate_profile_field(
    label: &str,
    value: &str,
    max_chars: usize,
    allow_empty: bool,
) -> Result<(), String> {
    if !allow_empty && value.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    let len = value.chars().count();
    if len > max_chars {
        return Err(format!(
            "{label}不能超过 {max_chars} 个字符（当前 {len} 个）"
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{label}不能包含控制字符（换行、制表、NUL 等）"));
    }
    Ok(())
}

/// 把 NewConnection 的**配置字段**写到 profile 上（代理密码引用也在其中）。
///
/// 既可用于刚 `ConnectionProfile::new` 出来的空 profile，也可用于从 store 取出的既有
/// profile：本函数绝不触碰 `p.id` / `p.created_at` / `p.credential_ref`，因此编辑时
/// 元数据与主凭证引用保持不变。主凭证与附加私钥由 `write_conn_credentials` 单独处理，
/// 编辑时密码留空即可跳过，保留原凭证。
fn apply_conn_fields(
    p: &mut ConnectionProfile,
    conn: &NewConnection,
    s: &AppStore,
) -> Result<Vec<(CredentialRef, Credential)>, String> {
    let mut pending_credentials: Vec<(CredentialRef, Credential)> = Vec::new();
    let name = conn.name.trim().to_string();
    if name.is_empty() {
        return Err("名称不能为空".into());
    }
    validate_profile_field("名称", &name, PROFILE_NAME_MAX_CHARS, false)?;
    validate_profile_field("用户名", conn.username.trim(), PROFILE_FIELD_MAX_CHARS, true)?;
    let domain = conn.domain.trim().to_string();
    validate_profile_field("域名", &domain, PROFILE_FIELD_MAX_CHARS, true)?;
    // 分组名校验：空表示不分组；非法值直接返回明确错误给前端。
    let group = match conn.group.as_deref() {
        Some(raw) => jsh_core::validate_group_name(raw)?,
        None => None,
    };
    let (proto, default_port) = protocol_and_default_port(conn.kind);
    let port_num = conn.port.trim().parse::<u16>().unwrap_or(default_port);

    p.name = name;
    p.protocol = proto;
    p.host = conn.host.trim().to_string();
    p.port = port_num;
    if conn.kind == 6 {
        // 串口的"主机"字段就是端口名（COM3 / dev/ttyUSB0）。
        // 新表单把端口放在 serial.port；旧表单/调用方仍可能放在 host / port。
        let serial_port = conn
            .serial
            .as_ref()
            .map(|s| s.port.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if conn.host.trim().is_empty() {
                    conn.port.trim().to_string()
                } else {
                    conn.host.trim().to_string()
                }
            });
        p.host = serial_port.clone();
        p.port = 0;
        let extra = &mut p.options.extra;
        extra.insert("serial_port".to_string(), serial_port);
        // 通信参数随连接保存：从连接列表重连时无需重新填写（凭证式秘密不在此列）。
        if let Some(serial) = &conn.serial {
            extra.insert("serial_baud_rate".into(), serial.baud_rate.to_string());
            extra.insert("serial_data_bits".into(), serial.data_bits.to_string());
            extra.insert("serial_stop_bits".into(), serial.stop_bits.to_string());
            extra.insert("serial_parity".into(), serial.parity.clone());
            extra.insert("serial_flow_control".into(), serial.flow_control.clone());
        }
    } else {
        // 从串口切到其它协议：清除串口标记，否则 connect 仍会走串口分支。
        for key in [
            "serial_port",
            "serial_baud_rate",
            "serial_data_bits",
            "serial_stop_bits",
            "serial_parity",
            "serial_flow_control",
        ] {
            p.options.extra.remove(key);
        }
    }
    validate_profile_field("主机地址", p.host.trim(), PROFILE_HOST_MAX_CHARS, true)?;
    jsh_core::set_group(p, group.as_deref());
    p.options.domain = domain;
    // SMB 共享名是独立的选项（不再借用 domain 字段，否则会把共享名当成 NTLM 域）。
    if proto == Protocol::Smb {
        let share = conn.smb_share.trim();
        validate_profile_field("SMB 共享名", share, PROFILE_FIELD_MAX_CHARS, true)?;
        if share.is_empty() {
            p.options.extra.remove("smb_share");
        } else {
            p.options
                .extra
                .insert("smb_share".to_string(), share.to_string());
        }
    }
    p.options.vnc_username_auth = conn.vnc_username_auth;
    p.options.init_commands = conn
        .init_commands
        .iter()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect();
    p.options.client_banner =
        (!conn.client_banner.trim().is_empty()).then(|| conn.client_banner.trim().to_string());
    p.options.privacy_mode = conn.privacy_mode;
    p.options.login_cleanup = conn.login_cleanup;
    // 不再写入任何产品名 banner；留空时 SSH 后端每次连接随机选取常见客户端标识。
    p.options.color_depth = match conn.color_depth {
        8 => jsh_core::ColorDepth::Bit8,
        16 => jsh_core::ColorDepth::Bit16,
        32 => jsh_core::ColorDepth::Bit32,
        _ => jsh_core::ColorDepth::Bit24,
    };
    // RDP NT hash 的“连接前自动启用受限管理员”：复用 extra（无 schema 变更）。
    // 非 RDP / 非 NT hash / 未勾选时清除，避免编辑切换认证方式后残留旧开关。
    if proto == Protocol::Rdp && conn.auth_method == 2 && conn.auto_enable_restricted_admin {
        p.options.extra.insert(
            jsh_core::AUTO_ENABLE_RESTRICTED_ADMIN_EXTRA.to_string(),
            "1".to_string(),
        );
    } else {
        p.options
            .extra
            .remove(jsh_core::AUTO_ENABLE_RESTRICTED_ADMIN_EXTRA);
    }
    if proto == Protocol::Ftp {
        p.options.ftps = conn.ftps;
        // 证书策略默认严格；仅显式勾选且确为 FTPS 时才放宽。
        p.options.ftp_accept_invalid_certs = conn.ftps && conn.ftps_accept_invalid_certs;
    }
    match &conn.proxy {
        Some(px) if !px.host.trim().is_empty() => {
            // 代理密码不落库：写入系统 keyring，profile 里只留引用。
            // 与 FTP/FTPS 主凭证、SSH 主凭证的路径完全独立，互不影响。
            // 表单留空 = 沿用旧口令引用（与主凭证“留空保留”语义一致），
            // 否则编辑代理配置时会把 keyring 里的口令弄丢。
            let old_proxy_password = p
                .options
                .proxy
                .as_ref()
                .and_then(|old| old.password.clone());
            let proxy_password_ref = if px.password.is_empty() {
                old_proxy_password
            } else {
                let r = CredentialRef::new(format!("{PROXY_PASSWORD_REF_PREFIX}{}", p.id.get()));
                pending_credentials.push((
                    r.clone(),
                    Credential {
                        username: px.username.clone(),
                        secret: Secret::Password(px.password.clone()),
                    },
                ));
                Some(r.as_str().to_string())
            };
            p.options.proxy = Some(jsh_core::ProxyConfig {
                kind: if px.kind == "http" {
                    jsh_core::ProxyKind::Http
                } else {
                    jsh_core::ProxyKind::Socks5
                },
                host: px.host.trim().to_string(),
                port: px
                    .port
                    .trim()
                    .parse::<u16>()
                    .unwrap_or(if px.kind == "http" { 8080 } else { 1080 }),
                username: (!px.username.is_empty()).then(|| px.username.clone()),
                password: proxy_password_ref,
            });
        }
        // 表单关闭代理（proxy: null 或空主机）：必须真正清除，
        // 否则旧代理仍然生效，而它的口令可能已被下面的清理删除。
        _ => p.options.proxy = None,
    }
    // SSH 旧算法兼容开关：仅作用于 SSH 会话的算法协商（jsh-ssh build_preferred），
    // 其他协议忽略该值。默认 false，避免无谓降级到 SHA1/CBC/3DES。
    p.options.legacy_algorithms = proto == Protocol::Ssh && conn.legacy_algorithms;
    // SSH 跳板机链：仅 SSH 生效，内联凭证直接随配置存储，ref 由运行时 resolver 查凭证后端。
    // profileRef 引用已保存的 SSH 连接时在此展开为普通 JumpHostConfig + JumpAuth::Ref：
    // host/port/username 取自被引 profile，auth 用其 credential_ref（keyring key），
    // 这样 jsh-ssh crate 完全无需感知 profile 引用概念，运行时 jump_resolver 自动查库。
    if proto == Protocol::Ssh && conn.clear_jump_hosts {
        p.options.jump_hosts = Vec::new();
    } else if proto == Protocol::Ssh && !conn.jump_hosts.is_empty() {
        // 空列表且未显式清除 = 编辑表单没有回填跳板秘密：保留已保存的链。
        let mut jump_hosts = Vec::with_capacity(conn.jump_hosts.len());
        for (idx, jh) in conn.jump_hosts.iter().enumerate() {
            let (mut cfg, resolved_by_profile_ref) =
                resolve_jump_host_input(Some(p.id), jh, Some(s))?;
            // 内联跳板秘密绝不落盘：改写为指向凭证后端的引用，由运行时 resolver 解析。
            if !resolved_by_profile_ref {
                match std::mem::take(&mut cfg.auth) {
                    jsh_core::JumpAuth::Password(pw) if !pw.is_empty() => {
                        let r = CredentialRef::new(format!(
                            "jokershell:profile:{}:jump:{}",
                            p.id.get(),
                            idx
                        ));
                        pending_credentials.push((
                            r.clone(),
                            Credential {
                                username: cfg.username.trim().to_string(),
                                secret: Secret::Password(pw),
                            },
                        ));
                        cfg.auth = jsh_core::JumpAuth::Ref(r.as_str().to_string());
                    }
                    jsh_core::JumpAuth::PrivateKey {
                        content,
                        passphrase,
                    } if !content.trim().is_empty() => {
                        let r = CredentialRef::new(format!(
                            "jokershell:profile:{}:jump:{}",
                            p.id.get(),
                            idx
                        ));
                        pending_credentials.push((
                            r.clone(),
                            Credential {
                                username: cfg.username.trim().to_string(),
                                secret: Secret::PrivateKey {
                                    key: content,
                                    passphrase,
                                },
                            },
                        ));
                        cfg.auth = jsh_core::JumpAuth::Ref(r.as_str().to_string());
                    }
                    other => cfg.auth = other,
                }
            }
            // 跳板机代理密码同样只保存引用（jokershell:proxy:<id>:jump:<idx>）。
            if let Some(px) = cfg.proxy.as_mut() {
                if let Some(pw) = px.password.clone() {
                    if !pw.is_empty() && !pw.starts_with(PROXY_PASSWORD_REF_PREFIX) {
                        let r = CredentialRef::new(format!(
                            "{PROXY_PASSWORD_REF_PREFIX}{}:jump:{}",
                            p.id.get(),
                            idx
                        ));
                        pending_credentials.push((
                            r.clone(),
                            Credential {
                                username: px.username.clone().unwrap_or_default(),
                                secret: Secret::Password(pw),
                            },
                        ));
                        px.password = Some(r.as_str().to_string());
                    }
                }
            }
            jump_hosts.push(cfg);
        }
        p.options.jump_hosts = jump_hosts;
    }
    // VNC TLS 证书策略：默认 acceptAny（兼容自签），systemRoots 走系统根，pinned 需 PEM。
    let vnc_policy = conn.vnc_tls_policy.trim().to_string();
    p.options.vnc_tls_policy = vnc_policy.clone();
    let vnc_policy_norm = vnc_policy
        .to_ascii_lowercase()
        .replace(['_', '-', ' '], "");
    if proto == Protocol::Vnc && matches!(vnc_policy_norm.as_str(), "pinned" | "pin") {
        let pem = conn.vnc_tls_pinned_pem.trim();
        if pem.len() > 64 * 1024 {
            return Err("VNC 固定证书 PEM 过大（上限 64 KiB）".into());
        }
        crate::runtime::build_vnc_tls_policy(&vnc_policy, pem)?;
        p.options
            .extra
            .insert(crate::runtime::VNC_PINNED_PEM_EXTRA.to_string(), pem.to_string());
    } else {
        p.options
            .extra
            .remove(crate::runtime::VNC_PINNED_PEM_EXTRA);
    }
    // SSH agent 身份筛选：只保存有效指纹（逗号分隔）；非 SSH / 空 = 清除，保持旧行为。
    if proto == Protocol::Ssh {
        let allowed: Vec<&str> = conn
            .agent_allowed_fingerprints
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if allowed.is_empty() {
            p.options
                .extra
                .remove(jsh_core::AGENT_ALLOWED_FINGERPRINTS_EXTRA);
        } else {
            p.options.extra.insert(
                jsh_core::AGENT_ALLOWED_FINGERPRINTS_EXTRA.to_string(),
                allowed.join(","),
            );
        }
    } else {
        p.options
            .extra
            .remove(jsh_core::AGENT_ALLOWED_FINGERPRINTS_EXTRA);
    }
    // RDP 连接级会话规格（分辨率 / 帧率）：空值 = 跟随全局设置。
    // 非 RDP 一律清除，避免编辑时切换协议后残留旧覆盖。
    if proto == Protocol::Rdp {
        let resolution = conn.rdp_resolution.trim();
        if jsh_core::RDP_RESOLUTION_VALUES.contains(&resolution) {
            p.options.extra.insert(
                jsh_core::RDP_RESOLUTION_EXTRA.to_string(),
                resolution.to_string(),
            );
        } else {
            p.options.extra.remove(jsh_core::RDP_RESOLUTION_EXTRA);
        }
        match conn
            .rdp_fps
            .filter(|v| jsh_core::RDP_FPS_VALUES.contains(v))
        {
            Some(fps) => {
                p.options
                    .extra
                    .insert(jsh_core::RDP_FPS_EXTRA.to_string(), fps.to_string());
            }
            None => {
                p.options.extra.remove(jsh_core::RDP_FPS_EXTRA);
            }
        }
        // RDP TLS 策略 / 最低版本 / 安全层回退 / 剪贴板文件（extra 选项）。
        let tls_policy = conn.rdp_tls_cert_policy.trim();
        if tls_policy.is_empty() {
            p.options
                .extra
                .remove(jsh_rdp::PROFILE_OPTION_TLS_CERT_POLICY);
        } else {
            let parsed = jsh_rdp::RdpTlsCertPolicy::parse(tls_policy).ok_or_else(|| {
                format!("无效的 RDP TLS 证书策略: {tls_policy}（可选 systemRoots / acceptInvalid）")
            })?;
            p.options.extra.insert(
                jsh_rdp::PROFILE_OPTION_TLS_CERT_POLICY.to_string(),
                parsed.as_str().to_string(),
            );
        }
        let tls_min = conn.rdp_tls_min.trim();
        if tls_min.is_empty() {
            p.options.extra.remove(jsh_rdp::PROFILE_OPTION_TLS_MIN);
        } else {
            let parsed = jsh_rdp::RdpTlsMinVersion::parse(tls_min).ok_or_else(|| {
                format!("无效的 RDP 最低 TLS 版本: {tls_min}（可选 1.0 / 1.1 / 1.2 / 1.3）")
            })?;
            p.options.extra.insert(
                jsh_rdp::PROFILE_OPTION_TLS_MIN.to_string(),
                parsed.as_str().to_string(),
            );
        }
        if conn.rdp_allow_standard_security {
            p.options.extra.insert(
                jsh_rdp::PROFILE_OPTION_ALLOW_STANDARD_SECURITY.to_string(),
                "1".to_string(),
            );
        } else {
            p.options
                .extra
                .remove(jsh_rdp::PROFILE_OPTION_ALLOW_STANDARD_SECURITY);
        }
        if conn.rdp_allow_remote_clipboard_files {
            p.options.extra.insert(
                jsh_rdp::PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES.to_string(),
                "1".to_string(),
            );
        } else {
            p.options
                .extra
                .remove(jsh_rdp::PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES);
        }
    } else {
        p.options.extra.remove(jsh_core::RDP_RESOLUTION_EXTRA);
        p.options.extra.remove(jsh_core::RDP_FPS_EXTRA);
        p.options
            .extra
            .remove(jsh_rdp::PROFILE_OPTION_TLS_CERT_POLICY);
        p.options.extra.remove(jsh_rdp::PROFILE_OPTION_TLS_MIN);
        p.options
            .extra
            .remove(jsh_rdp::PROFILE_OPTION_ALLOW_STANDARD_SECURITY);
        p.options
            .extra
            .remove(jsh_rdp::PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES);
    }
    if proto == Protocol::Smb && conn.smb_wmi {
        p.options
            .extra
            .insert("smb_wmi".to_string(), "true".to_string());
    } else {
        p.options.extra.remove("smb_wmi");
    }
    p.options.auth_preference = if proto == Protocol::Ssh {
        match conn.auth_method {
            1 => vec![AuthMethod::Password, AuthMethod::KeyboardInteractive],
            2 => vec![AuthMethod::PublicKey, AuthMethod::Agent],
            3 => vec![AuthMethod::Agent, AuthMethod::PublicKey],
            _ => Vec::new(), // 自动：按服务器 advertised methods 协商
        }
    } else {
        Vec::new()
    };

    Ok(pending_credentials)
}

type PendingCredentialWrites = Vec<(CredentialRef, Credential)>;
type PreparedConnCredentials = (PendingCredentialWrites, Vec<CredentialRef>);

/// 纯计算：主凭证与附加私钥要写入的（引用, 凭证）列表，不产生任何存储副作用。
/// 所有格式校验（如 NT hash）都在这里完成，调用方据此保证失败时旧凭证不被破坏。
fn prepare_conn_credentials(
    p: &ConnectionProfile,
    conn: &NewConnection,
) -> Result<PreparedConnCredentials, String> {
    let proto = p.protocol;
    // 主凭证按协议归一化：非 SSH 协议绝不能落入 SSH 的私钥/agent 语义。
    let primary_secret = match proto {
        Protocol::Rdp if conn.auth_method == 2 => {
            // RDP NT hash：严格校验后只存加密凭证后端，不落 SQLite/日志。
            if conn.username.trim().is_empty() {
                return Err("RDP NT hash 登录需要用户名".into());
            }
            let hash = jsh_core::normalize_nt_hash(&conn.password)?;
            Secret::NtHash(hash)
        }
        Protocol::Rdp => {
            if conn.auth_method > 1 {
                return Err("RDP 仅支持密码（1/自动）或 NT hash（2）认证".into());
            }
            Secret::Password(conn.password.clone())
        }
        Protocol::Ftp | Protocol::Vnc | Protocol::Telnet | Protocol::Local => {
            Secret::Password(conn.password.clone())
        }
        Protocol::Smb => {
            if conn.auth_method == 2 {
                let h = jsh_core::normalize_nt_hash(&conn.password)?;
                Secret::NtHash(h)
            } else {
                Secret::Password(conn.password.clone())
            }
        }
        Protocol::Ssh => match conn.auth_method {
            2 if !conn.keys.is_empty() => secret_from_key_input(&conn.keys[0]),
            3 => Secret::Agent,
            1 => Secret::Password(conn.password.clone()),
            // 自动：有私钥用私钥，否则密码，再否则 agent
            _ => {
                if !conn.keys.is_empty() {
                    secret_from_key_input(&conn.keys[0])
                } else if !conn.password.is_empty() {
                    Secret::Password(conn.password.clone())
                } else {
                    Secret::Agent
                }
            }
        },
    };

    let main_ref = CredentialRef::new(format!("jokershell:profile:{}", p.id.get()));
    let mut writes = vec![(
        main_ref,
        Credential {
            username: conn.username.trim().to_string(),
            secret: primary_secret,
        },
    )];

    // 附加私钥：第 0 把已作为主凭证，其余逐把分配独立 keyring 引用（带序号），
    // 否则多把 key 会互相覆盖，多密钥协商失效。
    let mut extra_refs = Vec::new();
    for (i, key) in conn.keys.iter().enumerate().skip(1) {
        let r = CredentialRef::new(format!("jokershell:profile:{}:key:{}", p.id.get(), i));
        writes.push((
            r.clone(),
            Credential {
                username: conn.username.trim().to_string(),
                secret: secret_from_key_input(key),
            },
        ));
        extra_refs.push(r);
    }

    Ok((writes, extra_refs))
}

fn snapshot_credentials(
    s: &AppStore,
    refs: &[CredentialRef],
) -> Vec<(CredentialRef, Option<Credential>)> {
    refs.iter()
        .map(|r| (r.clone(), s.credential(r).ok()))
        .collect()
}

fn restore_credentials(s: &AppStore, snapshots: &[(CredentialRef, Option<Credential>)]) {
    for (r, old) in snapshots {
        match old {
            Some(c) => {
                let _ = s.put_credential(r, c);
            }
            None => {
                let _ = s.delete_credential(r);
            }
        }
    }
}

/// 提交一组凭证写入；任一写入或后续 `upsert_profile` 失败时恢复旧值。
/// `commit` 闭包负责落 profile，确保“凭证 + profile”要么都成功要么回滚。
fn commit_credentials_and_profile<T>(
    s: &AppStore,
    writes: &[(CredentialRef, Credential)],
    commit: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let refs: Vec<CredentialRef> = writes.iter().map(|(r, _)| r.clone()).collect();
    let snapshots = snapshot_credentials(s, &refs);
    for (r, c) in writes {
        if let Err(e) = s.put_credential(r, c) {
            restore_credentials(s, &snapshots);
            return Err(e.to_string());
        }
    }
    match commit() {
        Ok(v) => Ok(v),
        Err(e) => {
            restore_credentials(s, &snapshots);
            Err(e)
        }
    }
}

/// 本连接独占的跳板机凭证引用（内联转存后的 `…:jump:N` 与跳板代理密码）。
/// 不含 `profileRef` 展开得到的其它 profile 主凭证引用，避免误删被引用连接的凭证。
fn own_jump_credential_refs(p: &ConnectionProfile) -> Vec<CredentialRef> {
    let jump_prefix = format!("jokershell:profile:{}:jump:", p.id.get());
    let proxy_prefix = format!("{}{}:jump:", PROXY_PASSWORD_REF_PREFIX, p.id.get());
    let mut out = Vec::new();
    for jh in &p.options.jump_hosts {
        if let jsh_core::JumpAuth::Ref(k) = &jh.auth {
            if k.starts_with(&jump_prefix) {
                out.push(CredentialRef::new(k.clone()));
            }
        }
        if let Some(px) = &jh.proxy {
            if let Some(pw) = px.password.as_deref() {
                if pw.starts_with(&proxy_prefix) {
                    out.push(CredentialRef::new(pw.to_string()));
                }
            }
        }
    }
    out
}

/// profile 是否引用了某个凭证引用（主凭证、附加凭证、代理密码、跳板机 auth/proxy）。
/// 跳板机 `JumpAuth::Ref` 会共享被引用连接的凭证（profileRef 展开），代理密码引用也可能
/// 随 proxy 配置被复制到其它 profile 的跳板机上，因此删除/更新前必须全库扫描。
fn profile_references_credential(p: &ConnectionProfile, cred: &str) -> bool {
    if p.credential_ref.as_str() == cred {
        return true;
    }
    if p.extra_credentials.iter().any(|r| r.as_str() == cred) {
        return true;
    }
    if let Some(px) = &p.options.proxy {
        if px.password.as_deref() == Some(cred) {
            return true;
        }
    }
    for jh in &p.options.jump_hosts {
        if let jsh_core::JumpAuth::Ref(k) = &jh.auth {
            if k == cred {
                return true;
            }
        }
        if let Some(px) = &jh.proxy {
            if px.password.as_deref() == Some(cred) {
                return true;
            }
        }
    }
    false
}

/// 仅删除没有任何现存 profile 引用的凭证，避免删掉被跳板机/代理共享引用的秘密。
fn delete_credential_if_unreferenced(
    s: &AppStore,
    remaining_profiles: &[ConnectionProfile],
    cred: &CredentialRef,
) {
    if !remaining_profiles
        .iter()
        .any(|p| profile_references_credential(p, cred.as_str()))
    {
        let _ = s.delete_credential(cred);
    }
}

/// 完整构造：配置字段 + 凭证（新建连接路径）。
fn build_profile_fields(
    p: &mut ConnectionProfile,
    conn: &NewConnection,
    s: &AppStore,
) -> Result<Vec<(CredentialRef, Credential)>, String> {
    let mut writes = apply_conn_fields(p, conn, s)?;
    let (cred_writes, extra_refs) = prepare_conn_credentials(p, conn)?;
    writes.extend(cred_writes);
    p.credential_ref = CredentialRef::new(format!("jokershell:profile:{}", p.id.get()));
    p.extra_credentials = extra_refs;
    Ok(writes)
}

/// 无 UI 可调用的实现：Tauri 命令与 `--selftest` 共用，避免测试只能靠 EventBus 间接验证。
pub fn create_profile_impl(app: &AppState, conn: NewConnection) -> Result<ProfileDto, String> {
    let Some(s) = &app.store else {
        return Err("未启用持久化存储".into());
    };
    let (proto, default_port) = protocol_and_default_port(conn.kind);
    let port_num = conn.port.trim().parse::<u16>().unwrap_or(default_port);
    let new_id = s.allocate_profile_id().map_err(|e| e.to_string())?;
    let mut p = ConnectionProfile::new(conn.name.trim(), proto, conn.host.trim(), port_num);
    p.id = new_id;
    p.credential_ref = CredentialRef::new(format!("jokershell:profile:{}", p.id.get()));
    let writes = build_profile_fields(&mut p, &conn, s)?;
    commit_credentials_and_profile(s, &writes, || {
        s.upsert_profile(&p).map_err(|e| e.to_string())
    })?;
    Ok(profile_dto(s, &p))
}

/// 编辑连接：前端点击连接卡片进入编辑模式后保存走这里。
pub fn update_profile(
    state: &AppState,
    id: String,
    conn: NewConnection,
) -> Result<ProfileDto, String> {
    update_profile_impl(&state, &id, conn)
}

/// 无 UI 可调用的编辑实现（与 `--selftest` / 单测共用）。
///
/// 关键语义：
/// - 只更新表单字段，`p.id` / `p.created_at` / `p.credential_ref` 保持原值；
/// - `password` 为空且 `keys` 为空 → **跳过凭证写入**，原凭证（含用户名）原样保留，
///   前端无需回填密码（凭证从不回传前端，这是安全设计）；
/// - 否则覆盖旧凭证，并清理旧的附加私钥凭证，避免凭证后端累积垃圾条目。
pub fn update_profile_impl(
    app: &AppState,
    id: &str,
    conn: NewConnection,
) -> Result<ProfileDto, String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let Some(s) = &app.store else {
        return Err("未启用持久化存储".into());
    };
    // 先校验 id 对应原 profile；在完整副本上做所有字段/凭证校验，失败时原数据与
    // 既有凭证保持不动（旧实现先删凭证再校验/落库，失败会破坏原连接）。
    let original = s.profile(pid).ok_or_else(|| format!("连接不存在: {id}"))?;
    let mut p = original.clone();

    // 任意字段校验失败前不得写入任何凭证：apply_conn_fields 只收集待写入凭证。
    let mut writes = apply_conn_fields(&mut p, &conn, s)?;

    let explicit_agent = p.protocol == Protocol::Ssh && conn.auth_method == 3;
    let keep_credentials = !explicit_agent && conn.password.is_empty() && conn.keys.is_empty();
    if keep_credentials && p.protocol == Protocol::Ssh {
        // 保留旧凭证时认证偏好必须与已存秘密类型兼容：切换认证方式但密码留空，
        // 会出现「私钥凭证 + 密码优先」的计划，私钥永远不会被尝试。
        // 自动模式（空计划）保持原样（会依次尝试所有方式）。
        if let Ok(c) = s.credential(&original.credential_ref) {
            let plan = &mut p.options.auth_preference;
            match &c.secret {
                Secret::PrivateKey { .. } | Secret::OpenSshCertificate { .. } => {
                    if !plan.is_empty() && !plan.contains(&AuthMethod::PublicKey) {
                        *plan = vec![AuthMethod::PublicKey, AuthMethod::Agent];
                    }
                }
                Secret::Agent => {
                    if !plan.is_empty() && !plan.contains(&AuthMethod::Agent) {
                        *plan = vec![AuthMethod::Agent, AuthMethod::PublicKey];
                    }
                }
                Secret::Password(_)
                    if !plan.is_empty()
                        && !plan.contains(&AuthMethod::Password)
                        && !plan.contains(&AuthMethod::KeyboardInteractive) =>
                {
                    *plan = vec![AuthMethod::Password, AuthMethod::KeyboardInteractive];
                }
                _ => {}
            }
        }
    }
    if !keep_credentials {
        let (cred_writes, extra_refs) = prepare_conn_credentials(&p, &conn)?;
        writes.extend(cred_writes);
        p.credential_ref = CredentialRef::new(format!("jokershell:profile:{}", p.id.get()));
        p.extra_credentials = extra_refs;
    }
    p.updated_at = chrono::Utc::now();

    let old_extra_refs = original.extra_credentials.clone();
    let old_proxy_pw_ref = original
        .options
        .proxy
        .as_ref()
        .and_then(|px| px.password.as_deref())
        .filter(|pw| pw.starts_with(PROXY_PASSWORD_REF_PREFIX))
        .map(CredentialRef::new);
    let old_jump_refs = own_jump_credential_refs(&original);
    let new_jump_refs = own_jump_credential_refs(&p);

    // 先写凭证，再落 profile；任一步失败都回滚到旧凭证并保持旧 profile 不变。
    commit_credentials_and_profile(s, &writes, || {
        s.upsert_profile(&p).map_err(|e| e.to_string())
    })?;

    // 落库成功后再清理不再被引用的旧凭证，避免失败时丢秘密。
    // 必须全库扫描：其它 profile 可能通过 JumpAuth::Ref 或复制的代理密码引用共享同一凭证。
    let remaining_profiles = s.profiles();
    if let Some(r) = &old_proxy_pw_ref {
        delete_credential_if_unreferenced(s, &remaining_profiles, r);
    }
    for r in &old_extra_refs {
        if !p.extra_credentials.contains(r) {
            delete_credential_if_unreferenced(s, &remaining_profiles, r);
        }
    }
    for r in &old_jump_refs {
        if !new_jump_refs.contains(r) {
            delete_credential_if_unreferenced(s, &remaining_profiles, r);
        }
    }
    Ok(profile_dto(s, &p))
}

pub fn delete_profile(state: &AppState, id: String) -> Result<(), String> {
    delete_profile_impl(&state, &id)
}

/// 无 UI 可调用的删除实现（MCP 服务端复用）。
pub fn delete_profile_impl(state: &AppState, id: &str) -> Result<(), String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let Some(s) = &state.store else {
        return Err("未启用持久化存储".into());
    };
    if let Some(p) = s.profile(pid) {
        // 先收集候选凭证引用，成功删除 profile 后再按全库引用情况清理，避免误删仍被
        // 其它 profile（跳板机 JumpAuth::Ref / 复制到跳板机上的代理密码）使用的秘密。
        let mut candidates: Vec<CredentialRef> = Vec::new();
        candidates.push(p.credential_ref.clone());
        candidates.extend(p.extra_credentials.iter().cloned());
        // 本连接内联转存的跳板机凭证/跳板代理密码同样需要清理。
        candidates.extend(own_jump_credential_refs(&p));
        // 代理密码引用同样是 keyring 条目，删除连接时一并清理，避免孤秘密。
        if let Some(pw) = p
            .options
            .proxy
            .as_ref()
            .and_then(|px| px.password.as_deref())
        {
            if pw.starts_with(PROXY_PASSWORD_REF_PREFIX) {
                candidates.push(CredentialRef::new(pw));
            }
        }
        s.delete_profile(pid).map_err(|e| e.to_string())?;
        let remaining_profiles = s.profiles();
        for r in &candidates {
            delete_credential_if_unreferenced(s, &remaining_profiles, r);
        }
    }
    Ok(())
}

/// 复制连接（连接列表右键菜单）：克隆 profile 与凭证。
///
/// - 新 id 由 `ConnectionProfile::new` 的同一 ID 生成器分配，不会与现有连接冲突；
/// - 名称加「副本」，协议/主机/端口/选项/收藏等标签原样保留，但「最近使用」记录不带过去；
/// - `group` 为 None 时沿用原分组，Some("") 表示不分组，Some(name) 表示指定分组；
/// - 凭证只在后端保险库内复制：主凭证、附加私钥、代理密码各自分配指向新 profile id
///   的新引用，前端永远不接触明文，删除原连接也不会连带删除副本的凭证。
pub fn duplicate_profile(
    state: &AppState,
    id: String,
    group: Option<String>,
) -> Result<ProfileDto, String> {
    duplicate_profile_impl(&state, &id, group.as_deref())
}

/// 无 UI 可调用的复制实现（Tauri 命令与单测共用）。
pub fn duplicate_profile_impl(
    app: &AppState,
    id: &str,
    group: Option<&str>,
) -> Result<ProfileDto, String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let Some(s) = &app.store else {
        return Err("未启用持久化存储".into());
    };
    let src = s.profile(pid).ok_or_else(|| format!("连接不存在: {id}"))?;

    // 分组先校验：非法值在写入任何凭证之前拒绝，避免留下半个副本。
    let target_group = match group {
        Some(raw) => jsh_core::validate_group_name(raw)?,
        None => jsh_core::group_of(&src),
    };

    let mut p = src.clone();
    p.id = s.allocate_profile_id().map_err(|e| e.to_string())?;
    p.name = format!("{} 副本", src.name);
    p.created_at = chrono::Utc::now();
    p.updated_at = p.created_at;
    // 副本是新连接：不继承「最近使用」，否则会凭空出现在最近分组里。
    p.tags.retain(|t| t != "used" && !t.starts_with("used:"));
    jsh_core::set_group(&mut p, target_group.as_deref());

    // 主凭证引用必须先指向新 id，下面复制的密文才会挂到副本名下。
    p.credential_ref = CredentialRef::new(format!("jokershell:profile:{}", p.id.get()));
    p.extra_credentials.clear();

    // 逐个复制凭证；任一步失败就把已写入的条目删掉，保持“要么完整副本、要么没有”。
    let mut created: Vec<CredentialRef> = Vec::new();
    let copy_credential = |from: &CredentialRef,
                           to: CredentialRef,
                           created: &mut Vec<CredentialRef>|
     -> Result<(), String> {
        match s.credential(from) {
            Ok(cred) => {
                s.put_credential(&to, &cred).map_err(|e| e.to_string())?;
                created.push(to);
                Ok(())
            }
            Err(e) => Err(format!("读取原连接凭证失败: {e}")),
        }
    };

    let result = (|| -> Result<(), String> {
        copy_credential(&src.credential_ref, p.credential_ref.clone(), &mut created)?;
        for (i, old_ref) in src.extra_credentials.iter().enumerate() {
            // 与 write_conn_credentials 的命名一致：第 0 把私钥是主凭证，附加从 :key:1 开始。
            let new_ref =
                CredentialRef::new(format!("jokershell:profile:{}:key:{}", p.id.get(), i + 1));
            copy_credential(old_ref, new_ref.clone(), &mut created)?;
            p.extra_credentials.push(new_ref);
        }
        if let Some(proxy) = p.options.proxy.as_mut() {
            if let Some(old) = proxy
                .password
                .clone()
                .filter(|pw| pw.starts_with(PROXY_PASSWORD_REF_PREFIX))
            {
                let new_ref =
                    CredentialRef::new(format!("{PROXY_PASSWORD_REF_PREFIX}{}", p.id.get()));
                copy_credential(&CredentialRef::new(&old), new_ref.clone(), &mut created)?;
                proxy.password = Some(new_ref.as_str().to_string());
            }
        }
        // 复制本连接内联转存的跳板机凭证，并把引用重写到副本自己的 id。
        let old_jump_prefix = format!("jokershell:profile:{}:jump:", src.id.get());
        let old_jump_proxy_prefix = format!("{PROXY_PASSWORD_REF_PREFIX}{}:jump:", src.id.get());
        for (idx, jh) in p.options.jump_hosts.iter_mut().enumerate() {
            if let jsh_core::JumpAuth::Ref(k) = &jh.auth {
                if k.starts_with(&old_jump_prefix) {
                    let new_ref = CredentialRef::new(format!(
                        "jokershell:profile:{}:jump:{}",
                        p.id.get(),
                        idx
                    ));
                    copy_credential(
                        &CredentialRef::new(k.clone()),
                        new_ref.clone(),
                        &mut created,
                    )?;
                    jh.auth = jsh_core::JumpAuth::Ref(new_ref.as_str().to_string());
                }
            }
            if let Some(proxy) = jh.proxy.as_mut() {
                if let Some(old) = proxy
                    .password
                    .clone()
                    .filter(|pw| pw.starts_with(&old_jump_proxy_prefix))
                {
                    let new_ref = CredentialRef::new(format!(
                        "{PROXY_PASSWORD_REF_PREFIX}{}:jump:{}",
                        p.id.get(),
                        idx
                    ));
                    copy_credential(&CredentialRef::new(old), new_ref.clone(), &mut created)?;
                    proxy.password = Some(new_ref.as_str().to_string());
                }
            }
        }
        Ok(())
    })();

    if let Err(e) = result {
        for r in &created {
            let _ = s.delete_credential(r);
        }
        return Err(e);
    }

    s.upsert_profile(&p).map_err(|e| e.to_string())?;
    Ok(profile_dto(s, &p))
}

pub fn toggle_fav(state: &AppState, id: String) -> Result<bool, String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let Some(s) = &state.store else {
        return Err("未启用持久化存储".into());
    };
    let mut p = s.profile(pid).ok_or("连接不存在")?;
    let now_fav = if let Some(pos) = p.tags.iter().position(|t| t == "fav") {
        p.tags.remove(pos);
        false
    } else {
        p.tags.push("fav".to_string());
        true
    };
    s.upsert_profile(&p).map_err(|e| e.to_string())?;
    Ok(now_fav)
}

/// 设置（或清除）单个连接的自定义分组，并落库，返回更新后的 DTO。
/// `group` 为 None / 空串 / 纯空白表示清除分组；非法分组名返回明确错误。
/// 记录连接成功使用时间：复用 profile tags，不改数据库 schema。
/// `used` 保留给旧版本/旧数据，`used:<unix_ms>` 供「最近使用」排序。
pub fn mark_profile_used(state: &AppState, id: String) -> Result<u64, String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let Some(s) = &state.store else {
        return Err("未启用持久化存储".into());
    };
    let mut p = s.profile(pid).ok_or("连接不存在")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    p.tags.retain(|t| t != "used" && !t.starts_with("used:"));
    p.tags.push("used".to_string());
    p.tags.push(format!("used:{now}"));
    s.upsert_profile(&p).map_err(|e| e.to_string())?;
    Ok(now)
}

pub fn set_profile_group(
    state: &AppState,
    id: String,
    group: Option<String>,
) -> Result<ProfileDto, String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let Some(s) = &state.store else {
        return Err("未启用持久化存储".into());
    };
    let mut p = s.profile(pid).ok_or("连接不存在")?;
    let normalized = match group.as_deref() {
        Some(raw) => jsh_core::validate_group_name(raw)?,
        None => None,
    };
    jsh_core::set_group(&mut p, normalized.as_deref());
    s.upsert_profile(&p).map_err(|e| e.to_string())?;
    Ok(profile_dto(s, &p))
}

/// 列出所有自定义分组名（去重、排序）。内置分组由前端处理，这里只返回 `group:` tag。
pub fn list_groups(state: &AppState) -> Vec<String> {
    let Some(s) = &state.store else {
        return Vec::new();
    };
    let groups: std::collections::BTreeSet<String> =
        s.profiles().iter().filter_map(jsh_core::group_of).collect();
    groups.into_iter().collect()
}

/// 发起连接：FTP 直接建立独立会话；其余协议投递 OpenSession，
/// 成败由 session:ready / app:error 事件告知前端。
pub async fn connect(state: &AppState, id: String) -> Result<(), String> {
    start_connection(&state, &id, true).await
}

/// 无 UI 可调用的连接实现（兼容旧调用方；MCP 应使用 [`connect_mcp_impl`] 获取独立 sid）。
pub async fn connect_impl(state: &AppState, id: &str) -> Result<(), String> {
    connect_mcp_impl(state, id).await.map(|_| ())
}

/// MCP 专用连接：创建独立无头会话，不改变 GUI 操作员活动会话，并在会话注册后立即返回 sid。
pub async fn connect_mcp_impl(state: &AppState, id: &str) -> Result<String, String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let profile = state
        .store
        .as_ref()
        .and_then(|s| s.profile(pid))
        .ok_or_else(|| format!("连接不存在: {id}"))?;
    match profile.protocol {
        Protocol::Ftp => {
            let sid = crate::ftp::connect_ftp_with_headless(state, &profile, true).await?;
            state.runtime.set_mcp_active_session(Some(sid));
            return Ok(sid.get().to_string());
        }
        Protocol::Smb => {
            let sid = crate::smb::connect_smb_with_headless(state, &profile, true).await?;
            state.runtime.set_mcp_active_session(Some(sid));
            return Ok(sid.get().to_string());
        }
        _ => {}
    }
    if profile.options.extra.contains_key("serial_port") {
        let config: jsh_serial::SerialConfig = serial_config_json_from_profile(&profile)
            .ok_or("串口连接缺少端口信息，请重新编辑连接")?
            .into();
        let sid = state
            .runtime
            .connect_serial_with_headless(&config, Some(&profile.name), true)
            .await
            .map_err(|e| e.to_string())?;
        state.runtime.set_mcp_active_session(Some(sid));
        return Ok(sid.get().to_string());
    }
    let tab_id = jsh_core::TabId::next();
    state.runtime.mark_headless_tab(tab_id);
    let (sid_tx, sid_rx) = tokio::sync::oneshot::channel();
    let runtime = state.runtime.clone();
    tokio::spawn(async move {
        if let Err(e) = runtime
            .open_headless_session_notify(pid, tab_id, Some(sid_tx))
            .await
        {
            tracing::warn!("MCP headless OpenSession 失败 profile={pid:?}: {e}");
        }
    });
    let sid = sid_rx
        .await
        .map_err(|_| format!("无法创建 MCP 会话: {id}"))?;
    state.runtime.set_mcp_active_session(Some(sid));
    Ok(sid.get().to_string())
}

/// 以附加启动命令发起连接（进入容器 / 附加 tmux 会话等）：仅 SSH 支持。
/// 命令只在内存 profile 副本的登录初始化命令中追加，不写回数据库。
pub async fn connect_with_command(
    state: &AppState,
    id: String,
    command: String,
) -> Result<(), String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let command = command.trim().to_string();
    if command.is_empty() {
        return Err("启动命令不能为空".into());
    }
    let profile = state
        .store
        .as_ref()
        .and_then(|s| s.profile(pid))
        .ok_or_else(|| format!("连接不存在: {id}"))?;
    if profile.protocol != Protocol::Ssh {
        return Err("仅 SSH 连接支持进入容器或附加隐藏 Shell".into());
    }
    state
        .runtime
        .open_session_with_command(pid, jsh_core::TabId::next(), command)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// 以独立容器浮窗的方式连接 SSH：登录后进入指定容器，并把容器上下文登记到
/// 会话上，让文件面板走容器内文件通道而不是宿主 SFTP。
pub async fn connect_with_container(
    state: &AppState,
    id: String,
    command: String,
    container: crate::host_targets::HostContainer,
) -> Result<(), String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let command = command.trim().to_string();
    if command.is_empty() {
        return Err("启动命令不能为空".into());
    }
    let profile = state
        .store
        .as_ref()
        .and_then(|s| s.profile(pid))
        .ok_or_else(|| format!("连接不存在: {id}"))?;
    if profile.protocol != Protocol::Ssh {
        return Err("仅 SSH 连接支持进入容器".into());
    }
    state
        .runtime
        .open_session_with_container(pid, jsh_core::TabId::next(), command, container)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn start_connection(state: &AppState, id: &str, gui: bool) -> Result<(), String> {
    let pid = id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let profile = state
        .store
        .as_ref()
        .and_then(|s| s.profile(pid))
        .ok_or_else(|| format!("连接不存在: {id}"))?;
    tracing::info!(
        "connect: id={id} protocol={:?} name={}",
        profile.protocol,
        profile.name
    );
    // GUI 的 SSH 失败由发起连接的 Promise 接收，避免其它标签的错误关闭等待中的标签。
    // 成功仍由 SessionReady 发布。MCP 保留投递命令后立即返回的语义。
    if gui && profile.protocol == Protocol::Ssh {
        return state
            .runtime
            .open_session(pid, jsh_core::TabId::next())
            .await
            .map(|_| ())
            .map_err(|e| e.to_string());
    }
    if profile.protocol == Protocol::Ftp {
        let new_sid = crate::ftp::connect_ftp_with_headless(state, &profile, !gui).await?;
        if gui {
            set_active_session_synced(state, Some(new_sid)).await;
        } else {
            state.runtime.set_mcp_active_session(Some(new_sid));
        }
        return Ok(());
    }
    if profile.protocol == Protocol::Smb {
        let new_sid = crate::smb::connect_smb_with_headless(state, &profile, !gui).await?;
        if gui {
            set_active_session_synced(state, Some(new_sid)).await;
        } else {
            state.runtime.set_mcp_active_session(Some(new_sid));
        }
        return Ok(());
    }
    // 串口连接必须回到串口，不能落进 OpenSession（Local → 本地 shell）。
    if profile.options.extra.contains_key("serial_port") {
        let config: jsh_serial::SerialConfig = serial_config_json_from_profile(&profile)
            .ok_or("串口连接缺少端口信息，请重新编辑连接")?
            .into();
        state
            .runtime
            .connect_serial_with_headless(&config, Some(&profile.name), !gui)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    let tab_id = jsh_core::TabId::next();
    if !gui {
        state.runtime.mark_headless_tab(tab_id);
    }
    state
        .bus
        .try_send_command(Command::OpenSession {
            profile_id: pid,
            tab_id,
        })
        .ok_or("命令队列已满".to_string())
        .map(|_| ())
}

/// 同时更新两个活动会话来源：`AppState.active_sid`（AI/MCP 读取）与
/// `AppRuntime.active`（运行时内部状态），避免两边漂移。
async fn set_active_session_synced(state: &AppState, sid: Option<SessionId>) {
    {
        let mut guard = state
            .active_sid
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = sid;
    }
    state.runtime.set_active_session(sid).await;
}

/// 前端切换标签：同步「当前活动会话」（AI / MCP 省略 sid 时的默认目标）。
pub async fn set_active_session(state: &AppState, sid: Option<String>) -> Result<(), String> {
    let sid = match sid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(
            raw.parse::<u64>()
                .map(jsh_core::SessionId)
                .map_err(|_| format!("无效会话: {raw}"))?,
        ),
        None => None,
    };
    // 前端列表可能短暂滞后：不存在的会话直接忽略，别把「当前会话」指向幽灵。
    if let Some(s) = sid {
        if !state.runtime.sessions_snapshot().iter().any(|x| x.id == s) {
            return Ok(());
        }
    }
    set_active_session_synced(state, sid).await;
    Ok(())
}

pub async fn close_session(state: &AppState, sid: String) -> Result<(), String> {
    close_session_impl(&state, &sid).await
}

/// 无 UI 可调用的关闭实现（MCP 服务端复用）。
pub async fn close_session_impl(state: &AppState, sid: &str) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    // 关闭会话先中止该会话的全部传输（FTP/SMB 的传输不经过 AppRuntime::close_session）。
    for id in state.runtime.transfers().cancel_session(sid) {
        state.runtime.cancel_queue(id);
    }
    if state.ftp_sessions.contains_key(&sid) {
        let res = crate::ftp::close_ftp(state, sid).await;
        if res.is_ok() {
            state.runtime.clear_active_if_match(sid).await;
        }
        return res;
    }
    if state.smb_sessions.contains_key(&sid) {
        let res = crate::smb::close_smb(state, sid).await;
        if res.is_ok() {
            state.runtime.clear_active_if_match(sid).await;
        }
        return res;
    }
    // 会话将关闭：立即清掉当前活动会话，避免 AI/MCP 在关闭完成前继续指向待关闭会话。
    state.runtime.clear_active_if_match(sid).await;
    // SSH 服务端自动清理：若可能触发（全局开启或连接级登录即清）且会话为 SSH，
    // 放到后台任务中执行（最多等待 2s）后可靠投递 CloseSession，避免清理阻塞关闭
    // 或桌面端 3s 超时取消导致会话关不掉。清理失败/超时也必须继续发送关闭命令。
    let login_cleanup = state
        .runtime
        .session_profile(sid)
        .map(|p| p.options.login_cleanup)
        .unwrap_or(false);
    let cleanup_active = AppSettings::load(state.store.as_deref())
        .cleanup
        .server_cleanup_active(login_cleanup);
    let is_ssh = state
        .runtime
        .sessions_snapshot()
        .into_iter()
        .find(|s| s.id == sid)
        .and_then(|s| {
            state
                .store
                .as_ref()
                .and_then(|st| st.profile(s.profile_id))
        })
        .is_some_and(|p| p.protocol == Protocol::Ssh);
    if cleanup_active && is_ssh {
        let state_bg = state.clone();
        let bus = state.bus.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                crate::server_mod::auto_cleanup_on_close(&state_bg, sid),
            )
            .await;
            send_close_session_reliably(&bus, sid).await;
        });
        return Ok(());
    }
    if state
        .bus
        .try_send_command(Command::CloseSession { session_id: sid })
        .is_some()
    {
        return Ok(());
    }
    // 队列暂时满：后台等待容量并投递，保证关闭命令最终送达。
    let bus = state.bus.clone();
    tokio::spawn(async move {
        send_close_session_reliably(&bus, sid).await;
    });
    Ok(())
}

/// 可靠投递关闭命令（队列满时等待容量；若总线/运行时关闭则用尽重试后放弃）。
async fn send_close_session_reliably(bus: &jsh_protocol::EventBus, sid: SessionId) {
    let _ = bus.send_command(Command::CloseSession { session_id: sid }).await;
}

/// 原地重连：复用同一 sid 重开会话，前端标签 / 终端缓冲 / 分屏引用都不失效。
/// profile_id / tab_id 只在旧会话已不存在时使用（首次失败后的重试）。
/// 成功返回 sid；失败返回错误文本，调用方可保留标签并再次重试。
pub async fn reconnect_session(
    state: &AppState,
    sid: String,
    profile_id: String,
    tab_id: String,
) -> Result<String, String> {
    reconnect_session_impl(&state, &sid, &profile_id, &tab_id).await
}

/// 无 UI 可调用的原地重连实现（MCP 服务端复用）。
pub async fn reconnect_session_impl(
    state: &AppState,
    sid: &str,
    profile_id: &str,
    tab_id: &str,
) -> Result<String, String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    let profile_id = profile_id
        .parse::<u64>()
        .map(ProfileId)
        .map_err(|_| format!("无效连接 id: {profile_id}"))?;
    let tab_id = tab_id
        .parse::<u64>()
        .map(jsh_core::TabId)
        .map_err(|_| format!("无效标签 id: {tab_id}"))?;
    state
        .runtime
        .reconnect_in_place(sid, profile_id, tab_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(sid.get().to_string())
}

pub async fn terminal_input(state: &AppState, sid: String, data: String) -> Result<(), String> {
    terminal_input_impl(&state, &sid, &data).await
}

/// 无 UI 可调用的终端输入实现（MCP 服务端复用）。
pub async fn terminal_input_impl(state: &AppState, sid: &str, data: &str) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    // 审计日志：累积输入，回车时记录为一条命令。
    state.audit.log_input(sid, data.as_bytes());
    // 直连 PTY：不经过 EventBus 队列，消除终端输入延迟。
    state.runtime.write_pty_direct(sid, data.as_bytes()).await;
    Ok(())
}

pub fn resize_terminal(state: &AppState, sid: String, cols: u16, rows: u16) {
    resize_terminal_impl(&state, &sid, cols, rows);
}

/// 无 UI 可调用的终端尺寸调整实现（MCP 服务端复用）。
pub fn resize_terminal_impl(state: &AppState, sid: &str, cols: u16, rows: u16) {
    if let Ok(sid) = sid.parse::<u64>().map(jsh_core::SessionId) {
        let _ = state.bus.try_send_command(Command::ResizePty {
            session_id: sid,
            cols,
            rows,
        });
    }
}

/// 列目录；返回本次请求的 request_id，前端据此关联后续的 `file:entries` 事件。
pub async fn list_dir(state: &AppState, sid: String, path: String) -> Result<u64, String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    if state.smb_sessions.contains_key(&sid) {
        let request_id = next_dir_request_id(&state.bus);
        let dto = crate::smb::smb_list_dir_inner(&state, sid.get().to_string(), path).await?;
        state.bus.publish(Event::DirListing {
            request_id,
            session_id: Some(sid),
            entries: dto
                .entries
                .into_iter()
                .map(|e| jsh_core::FileEntry {
                    name: e.name,
                    path: e.path,
                    is_dir: e.is_dir,
                    size: e.size,
                    permissions: None,
                    modified_at: None,
                })
                .collect(),
        });
        return Ok(request_id);
    }
    // send_command 返回的就是 runtime 发布 DirListing 时使用的 request_id。
    Ok(state
        .bus
        .send_command(Command::ListDir {
            session_id: sid,
            path,
        })
        .await)
}

// ─── 会话录像 / SSH Agent 转发 ──────────────────────────────────────────
// 均为显式 opt-in、默认关闭；开关持久化在 store 原始键中，重启后仍生效。

/// 开启/关闭会话录像。录像文件写入用户数据目录 sessions/，含敏感输出，默认关闭。
pub fn set_session_recording(state: &AppState, enabled: bool) -> Result<(), String> {
    if let Some(s) = &state.store {
        s.set_raw(
            crate::runtime::SESSION_RECORDING_KEY,
            if enabled { "1" } else { "0" },
        )
        .map_err(|e| e.to_string())?;
    }
    state.runtime.set_recording_enabled(enabled);
    Ok(())
}

pub fn get_session_recording_enabled(state: &AppState) -> bool {
    state.runtime.recording_enabled()
}

/// 监控面板采集开关：前端仅在监控面板可见时置 true；关闭后不再向远端轮询 /proc。
pub fn set_metrics_watch(sid: String, active: bool) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    crate::metrics::set_session_watch(sid, active);
    Ok(())
}

/// 返回某会话的录像状态（JSON 字符串：enabled/active/path/bytes）。
pub fn get_session_recording(state: &AppState, sid: String) -> Result<String, String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    serde_json::to_string(&state.runtime.recording_status(sid)).map_err(|e| e.to_string())
}

/// 设置一次性 SSH OTP（keyboard-interactive 多因素第二个提示用）。
/// 存放在 jsh-ssh 进程内内存槽中，KI 认证分支读取后立即消费清除，避免修改全局环境变量。
pub fn set_ssh_otp(otp: String) -> Result<(), String> {
    if otp.is_empty() {
        jsh_ssh::set_pending_otp(None);
    } else {
        jsh_ssh::set_pending_otp(Some(&otp));
    }
    Ok(())
}

/// 只读查看当前待消费的 SSH OTP（供自检测试断言）。
pub fn peek_ssh_otp() -> Option<String> {
    jsh_ssh::peek_pending_otp()
}

/// 开启/关闭 SSH agent forwarding（需本机存在 ssh-agent；默认关闭）。
pub fn set_agent_forwarding(state: &AppState, enabled: bool) -> Result<(), String> {
    if let Some(s) = &state.store {
        s.set_raw(
            crate::runtime::AGENT_FORWARDING_KEY,
            if enabled { "1" } else { "0" },
        )
        .map_err(|e| e.to_string())?;
    }
    state.runtime.set_agent_forwarding(enabled);
    Ok(())
}

pub fn get_agent_forwarding(state: &AppState) -> bool {
    state.runtime.agent_forwarding()
}

/// 本机 ssh-agent 中的一个身份（只含公钥信息，不含私钥）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentIdentityDto {
    pub fingerprint: String,
    pub comment: String,
    pub algorithm: String,
    /// 是否为 OpenSSH 证书身份。
    pub certificate: bool,
}

/// 列出本机 ssh-agent 的身份，供新建/编辑连接时的多选筛选。
/// agent 不可用时返回明确错误（前端展示原因，不影响其它认证方式）。
pub async fn list_agent_identities() -> Result<Vec<AgentIdentityDto>, String> {
    jsh_ssh::list_agent_identities()
        .await
        .map(|items| {
            items
                .into_iter()
                .map(|i| AgentIdentityDto {
                    fingerprint: i.fingerprint,
                    comment: i.comment,
                    algorithm: i.algorithm,
                    certificate: i.certificate,
                })
                .collect()
        })
        .map_err(|e| e.to_string())
}

pub fn probe_sftp(state: &AppState, sid: String) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    state
        .bus
        .try_send_command(Command::ProbeSudo { session_id: sid })
        .ok_or("命令队列已满".to_string())
        .map(|_| ())
}

/// 图形会话输入（VNC：code 为 X11 keysym；RDP：code 为 XT 扫描码）。
pub async fn send_input(
    state: &AppState,
    sid: String,
    event: jsh_core::InputEvent,
    _target: String,
) -> Result<(), String> {
    // 超大剪贴板会经 CLIPRDR 静态通道整块传输，可能长时间占满会话循环。
    const MAX_CLIPBOARD_TEXT: usize = 4 * 1024 * 1024;
    if let jsh_core::InputEvent::Clipboard(ref text) = event {
        if text.len() > MAX_CLIPBOARD_TEXT {
            return Err(format!(
                "剪贴板文本过大（{} 字节，上限 {}），未同步",
                text.len(),
                MAX_CLIPBOARD_TEXT
            ));
        }
    }
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    state
        .runtime
        .send_input_direct(sid, event)
        .await
        .map_err(|e| e.to_string())
}

/// 拆分窗口携带的会话展示信息（base64 JSON 放进新窗口 URL）。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetachedSessionInfo {
    pub sid: u32,
    #[serde(default)]
    pub profile_id: String,
    #[serde(default)]
    pub proto: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub addr: String,
    #[serde(default)]
    pub os_kind: Option<String>,
    /// 拆窗时保留标签 id，便于拆分窗口失败重试/事件投影对齐。
    #[serde(default)]
    pub tab_id: Option<u64>,
    /// SMB 是否启用 WMI 终端：拆窗后不能退化成纯文件会话。
    #[serde(default)]
    pub smb_wmi: Option<bool>,
}

/// 请求重发完整画面（拆分窗口/重新挂载后立即恢复显示）。
pub async fn request_full_frame(state: &AppState, sid: String) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    state
        .runtime
        .request_full_frame(sid)
        .await
        .map_err(|e| e.to_string())
}

/// 注销二进制帧订阅（组件卸载 / 拆分窗口关闭时调用）。
pub fn gfx_unsubscribe(state: &AppState, sid: String, sub: u64) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    state.gfx_hub.unsubscribe(sid, sub);
    Ok(())
}

/// 图形会话规格（前端据此在「跟随窗口」模式下发起 DisplayControl resize）。
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GfxSpecDto {
    pub width: u16,
    pub height: u16,
    pub fps: u32,
}

/// 前端上报图形画布区域尺寸（CSS 像素）。
/// 仅「跟随窗口」分辨率会因此改变会话规格；返回 Some 表示规格变了、需要下发 resize。
/// `sid` 可选：传入时按该会话 profile 的连接级覆盖计算有效规格（RDP 连接级分辨率/帧率）。
pub fn set_gfx_viewport(
    state: &AppState,
    width: u16,
    height: u16,
    sid: Option<String>,
) -> Option<GfxSpecDto> {
    let sid = match sid.as_deref() {
        Some(raw) => Some(
            raw.parse::<u64>()
                .map(jsh_core::SessionId)
                .map_err(|_| ())
                .ok()?,
        ),
        None => None,
    };
    let spec = match sid {
        Some(sid) => state
            .runtime
            .set_gfx_viewport_for_session(sid, width, height),
        None => state.runtime.set_gfx_viewport(width, height),
    };
    spec.map(|s| GfxSpecDto {
        width: s.width,
        height: s.height,
        fps: s.fps,
    })
}

/// 某个会话的有效图形规格（连接级分辨率/帧率覆盖优先，否则全局设置）。
/// 前端画布据此设置帧率上限；「跟随窗口」时配合 `set_gfx_viewport` 使用。
pub fn gfx_session_spec(state: &AppState, sid: String) -> Result<GfxSpecDto, String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    let s = state.runtime.gfx_spec_for_session(sid);
    Ok(GfxSpecDto {
        width: s.width,
        height: s.height,
        fps: s.fps,
    })
}

/// 动态调整 RDP 桌面分辨率（DisplayControl DVC；服务器不支持时静默保持原尺寸）。
pub async fn resize_session_display(
    state: &AppState,
    sid: String,
    width: u16,
    height: u16,
) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    state
        .runtime
        .resize_display(sid, width, height)
        .await
        .map_err(|e| e.to_string())
}

/// 读取会话终端网格文本（拆分窗口移动标签时用于恢复历史画面）。
pub async fn terminal_text(state: &AppState, sid: String) -> Result<String, String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    Ok(state.runtime.terminal_text(Some(sid)).await)
}

pub fn ai_prompt(
    state: &AppState,
    text: String,
    sid: Option<String>,
    images: Option<Vec<jsh_protocol::AiImageAttachment>>,
) -> Result<(), String> {
    // 优先使用调用方显式传入的会话（后台标签的 AI 请求也必须归属自己），
    // 缺省才回退到当前活动会话。
    let context = match sid.as_deref() {
        Some(raw) => Some(
            raw.parse::<u64>()
                .map(jsh_core::SessionId)
                .map_err(|_| format!("无效会话: {raw}"))?,
        ),
        None => *state.active_sid.lock().unwrap(),
    };
    state
        .bus
        .try_send_command(Command::AiPrompt {
            text,
            context,
            images: images.unwrap_or_default(),
        })
        .ok_or("命令队列已满".to_string())
        .map(|_| ())
}

/// 前端对 AI 工具调用确认卡片的答复（允许/拒绝）。
///
/// 事件先到前端、后到后端登记等待者是可能的（微秒级竞态），
/// 因此短暂重试，避免用户点击「允许」却得到“没有等待中的确认”。
pub async fn ai_confirm_tool(
    state: &AppState,
    request_id: u64,
    call_id: String,
    allow: bool,
) -> Result<(), String> {
    for _ in 0..20 {
        if state
            .runtime
            .resolve_ai_tool_confirmation(request_id, &call_id, allow)
        {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    Err("没有等待中的工具确认（可能已取消或已答复）".into())
}

/// 取消 AI 自动工具调用（含在途工具与待确认）；`sid` 为空时取消全部。
pub fn ai_cancel(state: &AppState, sid: Option<String>) -> Result<usize, String> {
    let sid = match sid.as_deref() {
        Some(raw) => Some(
            raw.parse::<u64>()
                .map(jsh_core::SessionId)
                .map_err(|_| format!("无效会话: {raw}"))?,
        ),
        None => None,
    };
    Ok(state.runtime.cancel_ai_runs(sid))
}

// ─── 设置 ───────────────────────────────────────────────────────────────

pub fn get_settings(state: &AppState) -> AppSettings {
    AppSettings::load(state.store.as_deref())
}

/// 比较两个 MCP 配置是否指向同一个“连接方式”。只改名称/开关不需要重连；
/// 改了 command/args/env 则必须重启子进程，否则新设置永远不生效。
/// scope 也纳入比较：注册表在 connect 时快照 scope，变更后必须重连才能生效。
fn mcp_connection_config_same(
    a: &crate::settings::McpServerConfig,
    b: &crate::settings::McpServerConfig,
) -> bool {
    a.command == b.command && a.args == b.args && a.env == b.env && a.scope == b.scope
}

/// 无 tokio 上下文时也可运行的后台任务启动器（原生桌面/同步 API 兼容）。
fn spawn_background_task<F>(task: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(task);
    } else {
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(task);
            }
        });
    }
}

/// 内置 MCP HTTP 监听配置校验（与 mcp_http::reconcile 内部规则一致，便于保存前明确报错）。
fn validate_mcp_http_config(http: &crate::settings::McpHttpSettings) -> Result<(), String> {
    if !http.enabled {
        return Ok(());
    }
    let host = http.host.trim();
    if host.is_empty() {
        return Err("MCP HTTP 监听地址不能为空（默认 127.0.0.1）".into());
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("MCP HTTP 监听地址不能包含空白或控制字符".into());
    }
    if http.port < 1024 {
        return Err("MCP HTTP 监听端口必须在 1024–65535 之间".into());
    }
    Ok(())
}

/// 记录 MCP HTTP reconcile 失败：发布错误事件让 UI 提示（manager 内部也会记录 last_error）。
fn publish_mcp_http_error(state: &AppState, error: &str) {
    state.bus.publish(Event::Error {
        request_id: 0,
        error: jsh_core::DomainError::user(format!("内置 MCP HTTP 服务应用失败: {error}")),
    });
}

pub fn save_settings(state: &AppState, mut settings: AppSettings) -> Result<(), String> {
    // 1. 持久化 2. AI 供应商热更新 3. MCP 差量启停
    // 旧配置必须在覆盖前读出，用于识别“同 id 但启动命令/参数变了”的连接。
    settings.mcp_http.host = settings.mcp_http.host.trim().to_string();
    validate_mcp_http_config(&settings.mcp_http)?;
    let old_servers = AppSettings::load(state.store.as_deref())
        .without_locked_placeholders()
        .mcp_servers;
    settings.save(state.store.as_deref())?;
    state.audit.configure(&settings.logging);
    state.audit.configure_cleanup(&settings.cleanup);
    // 锁定时 secrets 仍是占位符：交给运行时/外部进程前必须剥离，避免把占位符当真实密钥。
    let sanitized = settings.clone().without_locked_placeholders();
    state.runtime.reload_ai(&sanitized.ai);
    state.runtime.reload_graphics(&sanitized.graphics);
    // 通知前端重新读取并应用可能由 MCP `update_settings` 等非 UI 路径修改的设置。
    state.bus.publish(Event::SettingsChanged);
    let runtime = state.runtime.clone();
    let servers = sanitized.mcp_servers.clone();
    let mcp_secrets_locked = settings.has_locked_secret_placeholders();
    let state_for_http = Arc::new((*state).clone());
    let settings_for_http = sanitized.clone();
    let task = async move {
        // 同步刷新内置 MCP HTTP 服务（地址/端口/权限/标签范围实时生效）
        if let Err(e) = state_for_http
            .mcp_http
            .reconcile(state_for_http.clone(), &settings_for_http)
            .await
        {
            publish_mcp_http_error(&state_for_http, &e);
        }
        // 关闭不再启用/已移除的连接
        let ids: Vec<String> = servers.iter().map(|s| s.id.clone()).collect();
        for (id, _) in runtime.mcp.status().await {
            if !ids.contains(&id) {
                let _ = runtime.mcp.disconnect(&id).await;
            }
        }
        for cfg in &servers {
            if !cfg.enabled {
                let _ = runtime.mcp.disconnect(&cfg.id).await;
            }
        }
        // 锁定时 MCP env 可能是被剥离后的空值：不要带着空密钥启动新连接，
        // 等解锁后的刷新流程再按真实配置重连。
        if mcp_secrets_locked {
            return;
        }
        // 同 id 但启动命令/参数/环境变化的连接必须先断开，mcp_autostart 才能用新配置重建。
        for cfg in &servers {
            let changed = old_servers
                .iter()
                .find(|old| old.id == cfg.id)
                .map(|old| !mcp_connection_config_same(old, cfg))
                .unwrap_or(false);
            if changed {
                let _ = runtime.mcp.disconnect(&cfg.id).await;
            }
        }
        runtime.mcp_autostart(&servers).await;
    };
    spawn_background_task(task);
    Ok(())
}

// ─── known_hosts 导入 ────────────────────────────────────────────────────

/// known_hosts 文件导入上限：与仓储层共享同一常量（16 MiB），
/// 避免导入通过后仓储写入又因限额不一致失败。
const KNOWN_HOSTS_IMPORT_MAX_BYTES: u64 = jsh_store::MAX_KNOWN_HOSTS_BYTES;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostsConflictDto {
    pub host: String,
    pub algorithm: Option<String>,
    pub incoming: String,
    pub existing: Vec<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostsImportDto {
    pub imported: usize,
    pub skipped: usize,
    pub conflicts: usize,
    pub invalid: usize,
    /// 识别到的 `@revoked` 撤销条目数（已生效并写入撤销表）。
    pub revoked: usize,
    pub conflict_details: Vec<KnownHostsConflictDto>,
}

impl From<jsh_store::KnownHostsImportReport> for KnownHostsImportDto {
    fn from(r: jsh_store::KnownHostsImportReport) -> Self {
        Self {
            imported: r.imported,
            skipped: r.skipped,
            conflicts: r.conflicts,
            invalid: r.invalid,
            revoked: r.revoked,
            conflict_details: r
                .conflict_details
                .into_iter()
                .map(|c| KnownHostsConflictDto {
                    host: c.host,
                    algorithm: c.algorithm,
                    incoming: c.incoming,
                    existing: c.existing,
                })
                .collect(),
        }
    }
}

/// 从文件（path）或文本（text）导入 OpenSSH known_hosts，合并进已知主机仓储。
/// 默认只追加新条目；`appendConflicts=true`（用户确认后）才追加冲突指纹。
pub fn import_known_hosts(
    state: &AppState,
    path: Option<String>,
    text: Option<String>,
    append_conflicts: Option<bool>,
) -> Result<KnownHostsImportDto, String> {
    import_known_hosts_impl(&state, path, text, append_conflicts.unwrap_or(false))
}

pub fn import_known_hosts_impl(
    state: &AppState,
    path: Option<String>,
    text: Option<String>,
    append_conflicts: bool,
) -> Result<KnownHostsImportDto, String> {
    let content = match text.filter(|t| !t.trim().is_empty()) {
        Some(t) => t,
        None => {
            let path = path
                .filter(|p| !p.trim().is_empty())
                .ok_or_else(|| "请选择 known_hosts 文件或粘贴文本".to_string())?;
            let meta =
                std::fs::metadata(&path).map_err(|e| format!("读取 known_hosts 文件失败: {e}"))?;
            if meta.len() > KNOWN_HOSTS_IMPORT_MAX_BYTES {
                return Err(format!(
                    "known_hosts 文件 {} 字节超过上限 {KNOWN_HOSTS_IMPORT_MAX_BYTES}",
                    meta.len()
                ));
            }
            std::fs::read_to_string(&path)
                .map_err(|e| format!("读取 known_hosts 文件失败（需 UTF-8 文本）: {e}"))?
        }
    };
    let report = state
        .known_hosts
        .import_openssh(&content, append_conflicts)
        .map_err(|e| e.to_string())?;
    Ok(report.into())
}

/// AI 连接测试：用当前设置构造 provider，发送一条最小 "ping" 请求验证连通。
/// 支持新的多协议 provider 配置，也兼容旧的 base_url/api_key/model 字段。
pub async fn test_ai(settings: AppSettings) -> Result<String, String> {
    if settings.has_locked_secret_placeholders() {
        return Err("凭证保险库已锁定，无法读取 AI API 密钥；请先解锁凭证保险库".into());
    }
    // 旧字段路径保持原有语义（未启用/端点为空直接报错，不走环境变量兜底）。
    if settings.ai.provider.is_none() && (!settings.ai.enabled || settings.ai.base_url.is_empty()) {
        return Err("AI 未启用或端点为空".into());
    }
    let provider =
        crate::runtime::ai_provider_from_settings(&settings.ai).map_err(|e| e.to_string())?;
    let label = match &settings.ai.provider {
        Some(jsh_ai::AiProviderConfig::OpenAI(c)) => format!("{} · {}", c.base_url, c.model),
        Some(jsh_ai::AiProviderConfig::Anthropic(c)) => format!("{} · {}", c.base_url, c.model),
        Some(jsh_ai::AiProviderConfig::Ollama(c)) => format!("{} · {}", c.base_url, c.model),
        Some(jsh_ai::AiProviderConfig::Echo) => "echo".into(),
        None => format!("{} · {}", settings.ai.base_url, settings.ai.model),
    };
    let msgs = [jsh_ai::ChatMessage::User("ping".into())];
    let events = provider
        .chat_stream(&jsh_ai::ChatRequest::text(msgs.to_vec()))
        .await
        .map_err(|e| format!("连接失败: {e}"))?;
    let mut received = 0usize;
    for ev in events {
        match ev {
            jsh_ai::StreamEvent::Thinking(_) => received += 1,
            jsh_ai::StreamEvent::Token(_) => received += 1,
            jsh_ai::StreamEvent::Done => break,
            jsh_ai::StreamEvent::ToolCall(_) => received += 1,
            jsh_ai::StreamEvent::Error(e) => return Err(format!("流式错误: {e}")),
        }
    }
    Ok(format!(
        "连接成功：{} · {}（收到 {received} 个 token）",
        provider.name(),
        label
    ))
}

const AI_MODELS_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// 限量读取 AI 端点响应体，避免恶意/异常端点返回超大内容耗尽内存。
async fn read_ai_models_body(
    resp: reqwest::Response,
    context: &str,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length() {
        if len > AI_MODELS_MAX_RESPONSE_BYTES as u64 {
            return Err(format!(
                "{context}响应过大（{len} 字节，上限 {AI_MODELS_MAX_RESPONSE_BYTES} 字节）"
            ));
        }
    }
    use futures_util::StreamExt as _;
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("读取{context}响应失败: {e}"))?;
        if body.len().saturating_add(chunk.len()) > AI_MODELS_MAX_RESPONSE_BYTES {
            return Err(format!(
                "{context}响应超过上限 {AI_MODELS_MAX_RESPONSE_BYTES} 字节"
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn ai_error_body_snippet(body: &[u8]) -> String {
    String::from_utf8_lossy(body).chars().take(180).collect()
}

/// 从当前配置的 AI 端点拉取可用模型列表（OpenAI 兼容 `/models`、Anthropic `/v1/models`、Ollama `/api/tags`）。
pub async fn list_ai_models(settings: AppSettings) -> Result<Vec<String>, String> {
    if settings.has_locked_secret_placeholders() {
        return Err("凭证保险库已锁定，无法读取 AI API 密钥；请先解锁凭证保险库".into());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        // 不跟随重定向：避免被端点重定向到内网/本机其它服务（SSRF 跳转）。
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;

    let clean_key = |raw: &str| -> String {
        let t = raw.trim();
        t.strip_prefix("Bearer ")
            .or_else(|| t.strip_prefix("bearer "))
            .unwrap_or(t)
            .trim()
            .to_string()
    };

    match settings.ai.provider.as_ref() {
        Some(jsh_ai::AiProviderConfig::Echo) => Ok(vec!["echo".to_string()]),
        Some(jsh_ai::AiProviderConfig::Ollama(c)) => {
            let base = c.base_url.trim().trim_end_matches('/');
            if base.is_empty() {
                return Err("请先填写 Ollama 端点地址".into());
            }
            let url = format!("{base}/api/tags");
            let resp = client
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("请求 Ollama 模型列表失败: {e}"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = read_ai_models_body(resp, "Ollama 模型列表")
                    .await
                    .unwrap_or_default();
                return Err(format!(
                    "Ollama 返回错误 {status}: {}",
                    ai_error_body_snippet(&body)
                ));
            }
            let body = read_ai_models_body(resp, "Ollama 模型列表").await?;
            let json: serde_json::Value = serde_json::from_slice(&body)
                .map_err(|e| format!("解析 Ollama 模型列表失败: {e}"))?;
            let mut models: Vec<String> = json
                .get("models")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            models.sort();
            models.dedup();
            Ok(models)
        }
        Some(jsh_ai::AiProviderConfig::Anthropic(c)) => {
            let base = c.base_url.trim().trim_end_matches('/');
            if base.is_empty() {
                return Err("请先填写 Anthropic 端点地址".into());
            }
            let url = if base.ends_with("/v1") {
                format!("{base}/models")
            } else {
                format!("{base}/v1/models")
            };
            let mut req = client.get(&url).header("anthropic-version", "2023-06-01");
            let key = clean_key(&c.api_key);
            if !key.is_empty() {
                req = req.header("x-api-key", key);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("请求 Anthropic 模型列表失败: {e}"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = read_ai_models_body(resp, "Anthropic 模型列表")
                    .await
                    .unwrap_or_default();
                return Err(format!(
                    "Anthropic 返回错误 {status}: {}",
                    ai_error_body_snippet(&body)
                ));
            }
            let body = read_ai_models_body(resp, "Anthropic 模型列表").await?;
            let json: serde_json::Value =
                serde_json::from_slice(&body).map_err(|e| format!("解析模型列表失败: {e}"))?;
            let mut models: Vec<String> = json
                .get("data")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("id").and_then(|n| n.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            models.sort();
            models.dedup();
            Ok(models)
        }
        other => {
            let (base_raw, key_raw) = match other {
                Some(jsh_ai::AiProviderConfig::OpenAI(c)) => {
                    (c.base_url.as_str(), c.api_key.as_str())
                }
                _ => (settings.ai.base_url.as_str(), settings.ai.api_key.as_str()),
            };
            let base = base_raw.trim().trim_end_matches('/');
            if base.is_empty() {
                return Err("请先填写 OpenAI 兼容端点 Base URL".into());
            }
            let url = format!("{base}/models");
            let mut req = client.get(&url);
            let key = clean_key(key_raw);
            if !key.is_empty() {
                req = req.bearer_auth(key);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("请求模型列表失败: {e}"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = read_ai_models_body(resp, "模型列表")
                    .await
                    .unwrap_or_default();
                return Err(format!(
                    "端点返回错误 {status}: {}",
                    ai_error_body_snippet(&body)
                ));
            }
            let body = read_ai_models_body(resp, "模型列表").await?;
            let json: serde_json::Value =
                serde_json::from_slice(&body).map_err(|e| format!("解析模型列表失败: {e}"))?;
            let mut models: Vec<String> = json
                .get("data")
                .and_then(|v| v.as_array())
                .or_else(|| json.get("models").and_then(|v| v.as_array()))
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            m.get("id")
                                .or_else(|| m.get("name"))
                                .and_then(|n| n.as_str())
                                .map(String::from)
                        })
                        .collect()
                })
                .unwrap_or_default();
            models.sort();
            models.dedup();
            Ok(models)
        }
    }
}

/// MCP 服务端对外信息（设置页「本机服务端」用）：真实 exe 路径、版本、传输方式、
/// 工具清单与当前授权策略。stdio 传输没有 token 鉴权，这里如实返回。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerInfoDto {
    pub exe_path: String,
    pub version: String,
    pub transport: String,
    /// 当前进程是否正以 --mcp-server 运行。
    pub running_as_server: bool,
    /// stdio 传输是否做 token 鉴权（恒为 false；诚实展示，不伪造安全 UI）。
    pub stdio_auth: bool,
    pub auth_note: String,
    pub tools: Vec<McpServerToolDto>,
    pub grants: jsh_mcp::PolicySummary,
    /// 支持的授权参数说明（前端生成配置模板时使用）。
    pub allow_flags: Vec<String>,
    pub audit_log_path: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerToolDto {
    pub name: String,
    pub description: String,
    pub risk: String,
}

pub fn mcp_server_info(state: &AppState) -> McpServerInfoDto {
    let args: Vec<String> = std::env::args().collect();
    let grants =
        crate::mcp_grants::McpGrants::parse(&args, std::env::var("JSH_MCP_ALLOW").ok().as_deref())
            .map(|g| g.summary())
            .unwrap_or_default();
    McpServerInfoDto {
        exe_path: std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        transport: "stdio".into(),
        running_as_server: args.iter().any(|a| a == "--mcp-server"),
        stdio_auth: false,
        auth_note: "stdio 传输不校验 token：能启动本进程的本机用户已拥有进程权限。\
                     访问控制由启动参数授权（默认只读）与每工具风险级别决定。"
            .into(),
        tools: jsh_mcp::server::tool_catalog()
            .into_iter()
            .map(|t| McpServerToolDto {
                name: t.name,
                description: t.description,
                risk: t.risk.as_str().to_string(),
            })
            .collect(),
        grants,
        allow_flags: vec![
            "--mcp-allow read".into(),
            "--mcp-allow write".into(),
            "--mcp-allow dangerous".into(),
            "--mcp-allow local-fs".into(),
            "--mcp-allow tool:<工具名>".into(),
        ],
        audit_log_path: state
            .data_dir
            .join("logs")
            .join("mcp-audit.log")
            .display()
            .to_string(),
    }
}

/// 读取内置 MCP HTTP 服务实时状态（不含明文 Token）。
pub fn mcp_http_status(state: &AppState) -> crate::mcp_http::McpHttpStatus {
    let settings = AppSettings::load(state.store.as_deref());
    state.mcp_http.status(&state, &settings)
}

/// 实时应用内置 MCP HTTP 服务配置（开关/监听地址/端口/权限级别/授权范围/本机工作目录），立即生效并落盘。
#[allow(clippy::too_many_arguments)] // Tauri command 参数即前端 invoke 的扁平 JSON 字段
pub async fn mcp_http_apply(
    state: &AppState,
    enabled: bool,
    host: String,
    port: u16,
    grant_level: String,
    allow_local_fs: bool,
    allowed_tags: Vec<String>,
    allowed_hosts: Vec<String>,
    local_root: String,
) -> Result<crate::mcp_http::McpHttpApplyResult, String> {
    let previous = AppSettings::load(state.store.as_deref());
    let mut settings = previous.clone();
    // 启用时非法工作目录必须拒绝；关闭服务时忽略非法草稿并沿用已保存值，
    // 不因草稿非法而阻止停止监听（与下方 host/port 处理一致）。
    match crate::mcp_caps::validate_mcp_local_root(&local_root, Some(&state.data_dir)) {
        Ok(root) => settings.mcp_local_root = root,
        Err(e) if enabled => return Err(e),
        Err(_) => {}
    }
    settings.mcp_http.enabled = enabled;
    settings.mcp_http.grant_level = match grant_level.trim().to_ascii_lowercase().as_str() {
        "write" => "write".into(),
        "dangerous" => "dangerous".into(),
        _ => "read".into(),
    };
    settings.mcp_http.allow_local_fs = allow_local_fs;
    settings.mcp_allowed_tags = allowed_tags;
    settings.mcp_allowed_hosts = allowed_hosts;

    // 关闭服务时允许草稿 host/port 暂时非法：跳过严格校验并保留上次已保存的合法
    // host/port，避免把非法草稿持久化导致下次启动失败。
    let candidate_host = host.trim().to_string();
    let candidate = crate::settings::McpHttpSettings {
        enabled: true,
        host: candidate_host,
        port,
        ..settings.mcp_http.clone()
    };
    if enabled {
        validate_mcp_http_config(&candidate)?;
        settings.mcp_http.host = candidate.host;
        settings.mcp_http.port = candidate.port;
    } else {
        settings.mcp_http.enabled = false;
        if validate_mcp_http_config(&candidate).is_ok() {
            settings.mcp_http.host = candidate.host;
            settings.mcp_http.port = candidate.port;
        } else {
            let old = crate::settings::McpHttpSettings {
                enabled: true,
                ..previous.mcp_http.clone()
            };
            if validate_mcp_http_config(&old).is_ok() {
                settings.mcp_http.host = previous.mcp_http.host.trim().to_string();
                settings.mcp_http.port = previous.mcp_http.port;
            } else {
                settings.mcp_http.host = "127.0.0.1".into();
                settings.mcp_http.port = 18923;
            }
        }
    }

    let state_arc = Arc::new((*state).clone());
    let result = state.mcp_http.reconcile(state_arc, &settings).await?;
    settings.save(state.store.as_deref())?;
    Ok(result)
}

/// 轮换内置 MCP HTTP Auth Token（立即生效，返回新 Token 供界面仅此一次展示）。
pub async fn mcp_http_rotate_token(
    state: &AppState,
) -> Result<crate::mcp_http::McpHttpApplyResult, String> {
    let settings = AppSettings::load(state.store.as_deref());
    let (status, token) = state.mcp_http.rotate_token(&state, &settings).await?;
    Ok(crate::mcp_http::McpHttpApplyResult {
        status,
        newly_generated_token: Some(token),
    })
}

/// 通过校验凭证保险库主口令查看历史 MCP Auth Token（keyring 后端无主口令直接读取）。
pub fn mcp_http_reveal_token(
    state: &AppState,
    passphrase: Option<String>,
) -> Result<String, String> {
    state.mcp_http.reveal_token(&state, passphrase.as_deref())
}

/// 读取 MCP 审计文件末尾若干行（GUI 内查看；MCP 模式本身写入同一文件）。
pub fn mcp_audit_tail(state: &AppState, limit: Option<usize>) -> Vec<String> {
    let limit = limit.unwrap_or(100).clamp(1, 500);
    let path = state.data_dir.join("logs").join("mcp-audit.log");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut lines: Vec<String> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    if lines.len() > limit {
        lines.drain(..lines.len() - limit);
    }
    lines
}

// ─── 会话操作（复制会话 / 新建标签页）────────────────────────────────────

/// 取本地终端 profile；不存在时自动补建。
///
/// 只复用「纯本地终端」：串口连接同样是 Protocol::Local（extra.serial_port），
/// 不能把“本地终端”按钮变成打开串口。用户删除过内置 Local Shell 时自动补建，
/// 而不是让按钮静默失败。与 main.rs 首启初始化保持同一套字段。
fn ensure_local_profile(s: &AppStore) -> Result<ConnectionProfile, String> {
    if let Some(p) = s.profiles().into_iter().find(|p| {
        p.protocol == jsh_core::Protocol::Local && !p.options.extra.contains_key("serial_port")
    }) {
        return Ok(p);
    }
    let mut p = ConnectionProfile::new("Local Shell", Protocol::Local, "localhost", 0);
    p.id = s.allocate_profile_id().map_err(|e| e.to_string())?;
    p.credential_ref = CredentialRef::new("jokershell:local");
    s.put_credential(
        &p.credential_ref,
        &Credential {
            username: "local".into(),
            secret: Secret::Password(String::new()),
        },
    )
    .map_err(|e| format!("创建本地终端凭证失败: {e}"))?;
    s.upsert_profile(&p)
        .map_err(|e| format!("创建本地终端配置失败: {e}"))?;
    Ok(p)
}

/// 新建本地 shell 标签页（复用 Local Shell profile）。
pub fn new_local_session(state: &AppState) -> Result<(), String> {
    let Some(s) = &state.store else {
        return Err("未启用持久化存储".into());
    };
    let local = ensure_local_profile(s)?;
    tracing::info!(
        "new_local_session: profile={:?} name={} host={}",
        local.id,
        local.name,
        local.host
    );
    state
        .bus
        .try_send_command(Command::OpenSession {
            profile_id: local.id,
            tab_id: jsh_core::TabId::next(),
        })
        .ok_or("命令队列已满".to_string())
        .map(|_| ())
}

// ─── 本地路径基础校验 + 用户确认 ─────────────────────────────────────────

/// 本地路径基础校验：拒绝空路径与 NUL 字节。
/// 刻意不限制到某个固定根目录，否则用户将无法浏览「此电脑」下的其他盘符。
pub(crate) fn validate_local_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("路径不能为空".into());
    }
    reject_nul_path(path)
}

fn reject_nul_path(path: &str) -> Result<(), String> {
    if path.as_bytes().contains(&0) {
        return Err("路径包含非法 NUL 字节".into());
    }
    Ok(())
}

// ─── 本地目录浏览（Local Shell 文件面板）────────────────────────────────

/// 列出本地目录（供本地终端会话的文件面板使用）。
/// 本机用户主目录（Home 按钮与空路径的默认目录）。
fn local_home() -> String {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".into())
}

/// 前端解析「Home（空路径）」下的操作目标时使用。
pub fn local_home_dir() -> String {
    local_home()
}

pub fn read_local_dir(path: String) -> Result<Vec<serde_json::Value>, String> {
    // 空路径沿用「用户主目录」默认值，不做非空校验；但始终拒绝 NUL 字节。
    reject_nul_path(&path)?;
    let dir = if path.is_empty() { local_home() } else { path };
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("读取目录失败: {e}"))?;
    let mut items: Vec<serde_json::Value> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = entry.metadata().ok();
        items.push(serde_json::json!({
            "name": name,
            "isDir": meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            "path": entry.path().to_string_lossy().to_string(),
        }));
    }
    items.sort_by(|a, b| {
        let ad = a["isDir"].as_bool().unwrap_or(false);
        let bd = b["isDir"].as_bool().unwrap_or(false);
        match bd.cmp(&ad) {
            std::cmp::Ordering::Equal => a["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["name"].as_str().unwrap_or("").to_lowercase()),
            other => other,
        }
    });
    Ok(items)
}

/// 列出“此电脑”根目录：Windows 下列出所有可用盘符（C:\\ D:\\ ...）；
/// 其他平台返回文件系统根 “/”。返回的条目可直接作为 read_local_dir 的 path。
pub fn list_local_drives() -> Result<Vec<serde_json::Value>, String> {
    let mut items: Vec<serde_json::Value> = Vec::new();
    #[cfg(windows)]
    {
        for b in b'A'..=b'Z' {
            let drive = format!("{}:\\", b as char);
            let p = std::path::Path::new(&drive);
            // 对可移动介质，exists() 在无介质时返回 false；用元数据探测更稳妥。
            let available = p.exists() || std::fs::metadata(p).is_ok();
            if available {
                items.push(serde_json::json!({
                    "name": drive.clone(),
                    "isDir": true,
                    "size": 0,
                    "path": drive,
                }));
            }
        }
    }
    #[cfg(not(windows))]
    {
        items.push(serde_json::json!({
            "name": "/",
            "isDir": true,
            "size": 0,
            "path": "/",
        }));
    }
    Ok(items)
}

/// 打开审计日志目录（transfers.log / commands.log 所在目录）。
pub fn open_log_dir(state: &AppState) -> Result<(), String> {
    let dir = state.audit.dir().to_path_buf();
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(windows)]
    let result = std::process::Command::new("explorer").arg(&dir).spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(&dir).spawn();
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let result = std::process::Command::new("xdg-open").arg(&dir).spawn();
    result
        .map(|_| ())
        .map_err(|e| format!("打开日志目录失败: {e}"))
}

/// 不做 std::process::exit 硬终止，退出后 main 仍会执行布局持久化。
/// 快捷「测试连接」入参（支持全部协议：SSH / RDP / VNC / Telnet / FTP / SMB / 串口 / 本地）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestConnectionInput {
    pub kind: u8,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// 认证方式：password / key / agent / ntHash / none（缺省按协议自动推断）。
    #[serde(default)]
    pub auth_method: Option<String>,
    #[serde(default)]
    pub key_path: Option<String>,
    #[serde(default)]
    pub key_content: Option<String>,
    #[serde(default)]
    pub passphrase: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub smb_share: Option<String>,
    #[serde(default)]
    pub vnc_username_auth: bool,
    #[serde(default)]
    pub vnc_tls_policy: Option<String>,
    /// VNC 固定证书模式（pinned）的 PEM 证书覆盖值。
    #[serde(default)]
    pub vnc_tls_pinned_pem: Option<String>,
    /// RDP TLS 证书策略（表单当前值；缺省沿用已保存 profile / 默认）。
    #[serde(default)]
    pub rdp_tls_cert_policy: Option<String>,
    /// RDP 最低 TLS 版本。
    #[serde(default)]
    pub rdp_tls_min: Option<String>,
    /// RDP 是否允许回退标准 RDP 安全层。
    #[serde(default)]
    pub rdp_allow_standard_security: Option<bool>,
    /// RDP 是否允许远端剪贴板文件传输。
    #[serde(default)]
    pub rdp_allow_remote_clipboard_files: Option<bool>,
    #[serde(default)]
    pub legacy_algorithms: bool,
    /// SSH 代理（表单当前值；密码为空时编辑已有连接沿用已保存代理密码）。
    #[serde(default)]
    pub proxy: Option<ProxyInput>,
    /// true 表示表单明确关闭了代理，不沿用已保存代理。
    #[serde(default)]
    pub disable_proxy: bool,
    /// SSH 跳板机链（表单当前值；非空时优先于已保存链，用于测试尚未保存的配置）。
    #[serde(default)]
    pub jump_hosts: Vec<JumpHostInput>,
    /// 编辑时勾选「清除已保存跳板机链」后，测试连接也不得复用旧链。
    #[serde(default)]
    pub clear_jump_hosts: bool,
    #[serde(default)]
    pub ftps: bool,
    #[serde(default)]
    pub ftps_accept_invalid_certs: bool,
    #[serde(default)]
    pub serial_port: String,
    /// SSH：测试成功后清理本次登录在目标机留下的登录记录（登录即清）。
    #[serde(default)]
    pub login_cleanup: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestConnectionResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub message: String,
    /// 按步骤记录的握手与凭据认证日志，供 UI 直接展示排障细节。
    pub logs: Vec<String>,
}

/// 测试连接必须复用运行时同一份 known_hosts 校验器：首次见主机按 TOFU 记录，
/// 已记录主机的密钥变更会被拒绝，而不是像内存校验器那样每次无条件信任。
fn test_connection_host_key_verifier(
    state: &AppState,
) -> Arc<dyn jsh_core::traits::HostKeyVerifier> {
    state.known_hosts.clone()
}

/// 真实测试连接可达性、协议握手与凭据认证（不写入配置、不打开工作区标签），返回逐步诊断日志。
pub async fn test_connection(
    state: &AppState,
    input: TestConnectionInput,
) -> Result<TestConnectionResult, String> {
    let started = std::time::Instant::now();
    let mut logs: Vec<String> = Vec::new();
    macro_rules! push_log {
        ($logs:expr, $msg:expr $(,)?) => {{
            let ms = started.elapsed().as_millis();
            $logs.push(format!("[+{ms:>4}ms] {}", $msg));
        }};
    }

    // 编辑已有连接时加载已保存的 profile（含跳板机/代理配置）与凭证（未重输密码时自动复用）。
    let saved_profile: Option<jsh_core::ConnectionProfile> = input
        .profile_id
        .as_deref()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(jsh_core::ProfileId)
        .and_then(|pid| state.store.as_ref()?.profile(pid));
    let saved_cred: Option<jsh_core::Credential> = saved_profile
        .as_ref()
        .and_then(|prof| state.store.as_ref()?.credential(&prof.credential_ref).ok());

    // 7 = 本地终端
    if input.kind == 7 {
        push_log!(&mut logs, "检查本机 Shell 运行环境…");
        push_log!(&mut logs, "本地终端环境就绪");
        return Ok(TestConnectionResult {
            ok: true,
            latency_ms: started.elapsed().as_millis() as u64,
            message: "本地终端可用".to_string(),
            logs,
        });
    }

    // 6 = 串口
    if input.kind == 6 {
        let target = input.serial_port.trim();
        if target.is_empty() {
            push_log!(&mut logs, "未指定串口设备");
            return Ok(TestConnectionResult {
                ok: false,
                latency_ms: 0,
                message: "请先选择串口设备".to_string(),
                logs,
            });
        }
        push_log!(&mut logs, format!("枚举系统串口并查找 {target}…"));
        let ports = jsh_serial::list_ports().unwrap_or_default();
        let found = ports.iter().any(|p| p.eq_ignore_ascii_case(target));
        push_log!(
            &mut logs,
            if found {
                format!("检测到串口设备 {target}（共发现 {} 个串口）", ports.len())
            } else {
                format!("未找到串口 {target}（当前可用：{}）", ports.join(", "))
            },
        );
        return Ok(TestConnectionResult {
            ok: found,
            latency_ms: started.elapsed().as_millis() as u64,
            message: if found {
                format!("串口 {target} 已就绪")
            } else {
                format!("未检测到串口 {target}")
            },
            logs,
        });
    }

    let host = input.host.trim();
    if host.is_empty() {
        push_log!(&mut logs, "主机地址为空，终止测试");
        return Ok(TestConnectionResult {
            ok: false,
            latency_ms: 0,
            message: "主机地址不能为空".to_string(),
            logs,
        });
    }
    let default_port = match input.kind {
        0 => 22,
        1 => 3389,
        2 => 5900,
        3 => 23,
        4 => 21,
        5 => 445,
        _ => 22,
    };
    let port = if input.port == 0 {
        default_port
    } else {
        input.port
    };
    let proto_label = match input.kind {
        0 => "SSH",
        1 => "RDP",
        2 => "VNC",
        3 => "Telnet",
        4 => {
            if input.ftps {
                "FTPS"
            } else {
                "FTP"
            }
        }
        5 => "SMB",
        _ => "TCP",
    };

    // 直接进入目标协议的单次真实建连与凭据认证（不做多余的裸 TCP 预探，
    // 避免触发严格限流/单会话设备锁死，并兼容经跳板机/代理才能到达的目标）。
    push_log!(&mut logs, format!("开始测试 {proto_label} → {host}:{port}"));

    let auth_timeout = std::time::Duration::from_secs(15);
    let effective_user = if !input.username.trim().is_empty() {
        input.username.trim().to_string()
    } else {
        saved_cred
            .as_ref()
            .map(|c| c.username.clone())
            .unwrap_or_default()
    };

    match input.kind {
        // ── 0: SSH 真实握手 + 凭据认证 ──
        0 => {
            let method = input
                .auth_method
                .as_deref()
                .unwrap_or("password")
                .to_ascii_lowercase();
            let secret = if method == "agent" {
                push_log!(
                    &mut logs,
                    format!("认证方式：SSH Agent（用户：{effective_user}）"),
                );
                jsh_core::Secret::Agent
            } else if method == "key" || method == "privatekey" {
                let inline_key = input.key_content.as_deref().unwrap_or("").trim();
                let kp = input.key_path.as_deref().unwrap_or("").trim();
                if !inline_key.is_empty() {
                    push_log!(
                        &mut logs,
                        format!("认证方式：私钥认证（用户：{effective_user}）"),
                    );
                    jsh_core::Secret::PrivateKey {
                        key: inline_key.to_string(),
                        passphrase: input
                            .passphrase
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                    }
                } else if !kp.is_empty() {
                    push_log!(
                        &mut logs,
                        format!("认证方式：私钥文件 {kp}（用户：{effective_user}）"),
                    );
                    let key_text = match std::fs::read_to_string(kp) {
                        Ok(k) => k,
                        Err(e) => {
                            push_log!(&mut logs, format!("读取私钥文件失败：{e}"));
                            return Ok(TestConnectionResult {
                                ok: false,
                                latency_ms: started.elapsed().as_millis() as u64,
                                message: format!("读取私钥失败：{e}"),
                                logs,
                            });
                        }
                    };
                    jsh_core::Secret::PrivateKey {
                        key: key_text,
                        passphrase: input
                            .passphrase
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                    }
                } else if let Some(sc) = saved_cred.as_ref() {
                    push_log!(
                        &mut logs,
                        format!("认证方式：复用已保存私钥凭证（用户：{effective_user}）"),
                    );
                    sc.secret.clone()
                } else {
                    push_log!(&mut logs, "未提供私钥路径，无法完成 SSH 私钥认证");
                    return Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: "请先选择私钥文件".to_string(),
                        logs,
                    });
                }
            } else if !input.password.is_empty() {
                push_log!(
                    &mut logs,
                    format!("认证方式：密码认证（用户：{effective_user}）"),
                );
                jsh_core::Secret::Password(input.password.clone())
            } else if let Some(sc) = saved_cred.as_ref() {
                push_log!(
                    &mut logs,
                    format!("认证方式：复用已保存凭证（用户：{effective_user}）"),
                );
                sc.secret.clone()
            } else {
                push_log!(&mut logs, "未填写密码/凭证，无法验证 SSH 凭据");
                return Ok(TestConnectionResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    message: "请填写认证密码或切换认证方式后再测试".to_string(),
                    logs,
                });
            };

            if effective_user.is_empty() {
                push_log!(&mut logs, "用户名为空，终止 SSH 认证");
                return Ok(TestConnectionResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    message: "SSH 用户名不能为空".to_string(),
                    logs,
                });
            }

            let mut profile =
                jsh_core::ConnectionProfile::new("test-ssh", jsh_core::Protocol::Ssh, host, port);
            profile.options.legacy_algorithms = input.legacy_algorithms;
            let editing_pid = input
                .profile_id
                .as_deref()
                .and_then(|raw| raw.trim().parse::<u64>().ok())
                .map(ProfileId);
            // 跳板机链：表单提供了新链时优先展开（与保存共用解析逻辑，含 profileRef），
            // 否则编辑已有连接且未勾选清除时复用已保存链；新连接不再静默直连目标。
            if input.clear_jump_hosts {
                push_log!(&mut logs, "已按表单清除跳板机链，将直连目标");
            } else if !input.jump_hosts.is_empty() {
                let mut jumps = Vec::with_capacity(input.jump_hosts.len());
                for jh in &input.jump_hosts {
                    match resolve_jump_host_input(editing_pid, jh, state.store.as_deref()) {
                        Ok((cfg, _)) => jumps.push(cfg),
                        Err(msg) => {
                            push_log!(&mut logs, format!("跳板机配置无效：{msg}"));
                            return Ok(TestConnectionResult {
                                ok: false,
                                latency_ms: started.elapsed().as_millis() as u64,
                                message: format!("跳板机配置无效：{msg}"),
                                logs,
                            });
                        }
                    }
                }
                profile.options.jump_hosts = jumps;
                push_log!(
                    &mut logs,
                    format!(
                        "使用表单跳板机链（{} 跳）：{}",
                        profile.options.jump_hosts.len(),
                        profile
                            .options
                            .jump_hosts
                            .iter()
                            .map(|j| format!("{}:{}", j.host, j.port))
                            .collect::<Vec<_>>()
                            .join(" → ")
                    ),
                );
            } else if let Some(sp) = saved_profile.as_ref() {
                if !sp.options.jump_hosts.is_empty() {
                    profile.options.jump_hosts = sp.options.jump_hosts.clone();
                    push_log!(
                        &mut logs,
                        format!(
                            "复用已保存跳板机链（{} 跳）",
                            profile.options.jump_hosts.len()
                        ),
                    );
                }
            }
            // 代理：表单显式关闭时绝不复用旧代理；表单有值时用当前值（空密码沿用旧密码）；
            // 旧调用方未提供表单字段时，编辑已有连接沿用已保存代理。
            let saved_proxy_password = saved_profile
                .as_ref()
                .and_then(|sp| sp.options.proxy.as_ref())
                .and_then(|px| px.password.clone());
            if input.disable_proxy {
                profile.options.proxy = None;
            } else if let Some(px) = input.proxy.as_ref().filter(|px| !px.host.trim().is_empty()) {
                let password = if px.password.is_empty() {
                    saved_proxy_password
                } else {
                    Some(px.password.clone())
                };
                let proxy = jsh_core::ProxyConfig {
                    kind: if px.kind.eq_ignore_ascii_case("http") {
                        jsh_core::ProxyKind::Http
                    } else {
                        jsh_core::ProxyKind::Socks5
                    },
                    host: px.host.trim().to_string(),
                    port: px.port.trim().parse::<u16>().unwrap_or(
                        if px.kind.eq_ignore_ascii_case("http") {
                            8080
                        } else {
                            1080
                        },
                    ),
                    username: (!px.username.trim().is_empty()).then(|| px.username.clone()),
                    password: hydrate_proxy_password_for_test(state.store.as_deref(), password),
                };
                push_log!(
                    &mut logs,
                    format!("使用代理：{:?} {}:{}", proxy.kind, proxy.host, proxy.port),
                );
                profile.options.proxy = Some(proxy);
            } else if let Some(proxy) = saved_profile
                .as_ref()
                .and_then(|sp| sp.options.proxy.clone())
            {
                let mut proxy = proxy;
                proxy.password =
                    hydrate_proxy_password_for_test(state.store.as_deref(), proxy.password.take());
                push_log!(
                    &mut logs,
                    format!(
                        "复用已保存代理：{:?} {}:{}",
                        proxy.kind, proxy.host, proxy.port
                    ),
                );
                profile.options.proxy = Some(proxy);
            }
            // 跳板机自身的代理密码引用同样解析为明文（只作用于本次内存 profile）。
            for jh in &mut profile.options.jump_hosts {
                if let Some(px) = jh.proxy.as_mut() {
                    px.password =
                        hydrate_proxy_password_for_test(state.store.as_deref(), px.password.take());
                }
            }
            let cred = jsh_core::Credential {
                username: effective_user.clone(),
                secret,
            };
            push_log!(
                &mut logs,
                "正在建立连接并执行 SSH 协议握手、密钥交换与凭据认证…"
            );
            let verifier = test_connection_host_key_verifier(state);
            let jump_resolver = |key: &str| -> Option<jsh_core::Credential> {
                state
                    .store
                    .as_ref()?
                    .credential(&jsh_core::CredentialRef(key.to_string()))
                    .ok()
            };
            match tokio::time::timeout(
                auth_timeout,
                jsh_ssh::SshSession::connect_multi_with_jump_resolver(
                    &profile,
                    std::slice::from_ref(&cred),
                    80,
                    24,
                    verifier,
                    false,
                    &jump_resolver,
                ),
            )
            .await
            {
                Ok(Ok(session)) => {
                    let report = format!(
                        "{}{}",
                        session.auth_report.method,
                        if session.auth_report.detail.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", session.auth_report.detail)
                        }
                    );
                    push_log!(&mut logs, format!("SSH 认证通过：{report}"));
                    if input.login_cleanup {
                        push_log!(&mut logs, "登录即清：正在清理本次测试登录记录…");
                        match session
                            .exec_and_wait(&jsh_ssh::server_mod::cleanup_capability_command())
                            .await
                        {
                            Ok((_code, out))
                                if jsh_ssh::server_mod::has_posix_cleanup_capability(&out) =>
                            {
                                let elevated = jsh_ssh::server_mod::parse_cleanup_capability(&out);
                                let cmd = jsh_ssh::server_mod::auto_cleanup_command(elevated);
                                match session.exec_and_wait(&cmd).await {
                                    Ok((code, out)) => {
                                        match jsh_ssh::server_mod::parse_auto_cleanup(code, &out) {
                                            Ok(detail) => push_log!(
                                                &mut logs,
                                                format!("登录即清完成：{detail}")
                                            ),
                                            Err(e) => push_log!(
                                                &mut logs,
                                                format!("登录即清未完全生效：{e}")
                                            ),
                                        }
                                    }
                                    Err(e) => {
                                        push_log!(&mut logs, format!("登录即清执行失败：{e}"))
                                    }
                                }
                            }
                            Ok(_) => {
                                push_log!(&mut logs, "登录即清：目标不是可用的 POSIX shell，已跳过")
                            }
                            Err(e) => {
                                push_log!(&mut logs, format!("登录即清探测失败：{e}"))
                            }
                        }
                    }
                    let _ = session.close().await;
                    push_log!(&mut logs, "测试会话已优雅关闭");
                    let ms = started.elapsed().as_millis() as u64;
                    Ok(TestConnectionResult {
                        ok: true,
                        latency_ms: ms,
                        message: format!("SSH 认证成功（{report}，{ms} ms）"),
                        logs,
                    })
                }
                Ok(Err(e)) => {
                    push_log!(&mut logs, format!("SSH 握手/认证失败：{e}"));
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: format!("SSH 认证失败：{e}"),
                        logs,
                    })
                }
                Err(_) => {
                    push_log!(&mut logs, "SSH 认证超时（12 秒）");
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: "SSH 认证超时（12 秒）".to_string(),
                        logs,
                    })
                }
            }
        }

        // ── 1: RDP 真实 X.224 + TLS + CredSSP/NLA 认证 ──
        1 => {
            if effective_user.is_empty() {
                push_log!(&mut logs, "RDP 用户名为空，终止认证");
                return Ok(TestConnectionResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    message: "RDP 用户名不能为空".to_string(),
                    logs,
                });
            }
            let method = input
                .auth_method
                .as_deref()
                .unwrap_or("password")
                .to_ascii_lowercase();
            let secret = if method == "nthash" && !input.password.is_empty() {
                push_log!(
                    &mut logs,
                    format!("认证方式：NT Hash (Pass-the-Hash)，用户：{effective_user}"),
                );
                jsh_rdp::client::RdpSecret::NtHash(input.password.clone())
            } else if !input.password.is_empty() {
                push_log!(
                    &mut logs,
                    format!("认证方式：密码 (CredSSP/NLA)，用户：{effective_user}"),
                );
                jsh_rdp::client::RdpSecret::Password(input.password.clone())
            } else if let Some(sc) = saved_cred.as_ref() {
                push_log!(
                    &mut logs,
                    format!("认证方式：复用已保存 RDP 凭证（用户：{effective_user}）"),
                );
                match &sc.secret {
                    jsh_core::Secret::NtHash(h) => jsh_rdp::client::RdpSecret::NtHash(h.clone()),
                    jsh_core::Secret::Password(p) => {
                        jsh_rdp::client::RdpSecret::Password(p.clone())
                    }
                    _ => {
                        push_log!(&mut logs, "已保存凭证不是 RDP 支持的密码或 NT Hash");
                        return Ok(TestConnectionResult {
                            ok: false,
                            latency_ms: started.elapsed().as_millis() as u64,
                            message: "RDP 需要密码或 NT Hash 凭证".to_string(),
                            logs,
                        });
                    }
                }
            } else {
                push_log!(&mut logs, "未填写 RDP 密码或 NT Hash");
                return Ok(TestConnectionResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    message: "请填写 RDP 密码或 NT Hash 后再测试".to_string(),
                    logs,
                });
            };

            push_log!(
                &mut logs,
                "正在执行 RDP X.224 协商、TLS 升级与 CredSSP/NLA 认证…",
            );
            let (in_tx, in_rx) = tokio::sync::mpsc::channel(8);
            let (ev_tx, mut ev_rx) = tokio::sync::mpsc::channel(16);
            let params = jsh_rdp::client::RdpClientParams {
                host: host.to_string(),
                port,
                username: effective_user.clone(),
                secret,
                domain: input
                    .domain
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                width: 1024,
                height: 768,
                color_depth_bits: 32,
                decode_policy: jsh_rdp::gfx::DecodePolicy::from_setting("software"),
                share: None,
                input_rx: in_rx,
                event_tx: ev_tx,
            };
            // 连接参数来自已保存 profile（若有）+ 本次表单显式覆盖值，与运行时同一套 RdpConnectOptions。
            let mut rdp_options = match &saved_profile {
                Some(p) => jsh_rdp::RdpConnectOptions::from_profile(p),
                None => jsh_rdp::RdpConnectOptions::default(),
            };
            if let Some(v) = input
                .rdp_tls_cert_policy
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Some(pol) = jsh_rdp::RdpTlsCertPolicy::parse(v) {
                    rdp_options.tls_cert_policy = pol;
                } else {
                    push_log!(&mut logs, format!("忽略无效的 RDP TLS 证书策略：{v}"));
                }
            }
            if let Some(v) = input
                .rdp_tls_min
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Some(min) = jsh_rdp::RdpTlsMinVersion::parse(v) {
                    rdp_options.min_tls_version = min;
                } else {
                    push_log!(&mut logs, format!("忽略无效的 RDP 最低 TLS 版本：{v}"));
                }
            }
            if let Some(v) = input.rdp_allow_standard_security {
                rdp_options.allow_standard_security_fallback = v;
            }
            if let Some(v) = input.rdp_allow_remote_clipboard_files {
                rdp_options.clipboard.allow_remote_files = v;
            }
            let rdp_cancel = jsh_rdp::RdpCancelToken::new();
            rdp_options.cancel_token = Some(rdp_cancel.clone());
            let handle = tokio::spawn(async move {
                jsh_rdp::client::run_client_with_options(params, rdp_options).await
            });
            let res = tokio::time::timeout(auth_timeout, async {
                while let Some(ev) = ev_rx.recv().await {
                    match ev {
                        jsh_rdp::client::RdpEvent::Frame {
                            fb_width,
                            fb_height,
                            ..
                        } => {
                            return Ok((fb_width, fb_height));
                        }
                        jsh_rdp::client::RdpEvent::Terminated(reason) => {
                            return Err(format!("服务端终止会话：{reason}"));
                        }
                        _ => {}
                    }
                }
                match handle.await {
                    Ok(Ok(())) => Err("RDP 会话提前关闭".to_string()),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(e) => Err(format!("RDP 任务异常：{e}")),
                }
            })
            .await;
            // 无论成功/超时都触发取消，避免测试连接残留会话线程。
            rdp_cancel.cancel();
            drop(in_tx);

            match res {
                Ok(Ok((w, h))) => {
                    push_log!(
                        &mut logs,
                        format!("RDP CredSSP/NLA 认证通过，桌面就绪 {w}×{h}"),
                    );
                    push_log!(&mut logs, "测试连接已关闭");
                    let ms = started.elapsed().as_millis() as u64;
                    Ok(TestConnectionResult {
                        ok: true,
                        latency_ms: ms,
                        message: format!("RDP 认证成功（{w}×{h}，{ms} ms）"),
                        logs,
                    })
                }
                Ok(Err(e)) => {
                    push_log!(&mut logs, format!("RDP 认证失败：{e}"));
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: format!("RDP 认证失败：{e}"),
                        logs,
                    })
                }
                Err(_) => {
                    push_log!(&mut logs, "RDP 认证超时（12 秒）");
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: "RDP 认证超时（12 秒）".to_string(),
                        logs,
                    })
                }
            }
        }

        // ── 2: VNC 真实 RFB 握手 + 凭据认证 ──
        2 => {
            let password = if !input.password.is_empty() {
                Some(input.password.clone())
            } else if let Some(jsh_core::Credential {
                secret: jsh_core::Secret::Password(p),
                ..
            }) = saved_cred.as_ref()
            {
                Some(p.clone())
            } else {
                None
            };
            let vnc_creds = jsh_vnc::VncCredentials {
                username: if input.vnc_username_auth && !effective_user.is_empty() {
                    Some(effective_user.clone())
                } else {
                    None
                },
                password,
            };
            // 空串（旧版本未保存该字段）沿用历史默认 AcceptAny；显式 systemRoots 才严格校验；
            // pinned 使用本次输入或已保存 profile 的 PEM 证书。
            let pinned_pem = input
                .vnc_tls_pinned_pem
                .as_deref()
                .or_else(|| {
                    saved_profile.as_ref().and_then(|sp| {
                        sp.options
                            .extra
                            .get(crate::runtime::VNC_PINNED_PEM_EXTRA)
                            .map(String::as_str)
                    })
                })
                .unwrap_or("");
            let tls_policy = match crate::runtime::build_vnc_tls_policy(
                input.vnc_tls_policy.as_deref().unwrap_or(""),
                pinned_pem,
            ) {
                Ok(p) => p,
                Err(e) => {
                    push_log!(&mut logs, format!("VNC TLS 配置无效：{e}"));
                    return Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: format!("VNC TLS 配置无效：{e}"),
                        logs,
                    });
                }
            };
            push_log!(&mut logs, "正在执行 VNC RFB 版本协商与安全认证…");
            match tokio::time::timeout(auth_timeout, async {
                jsh_vnc::VncClient::connect_with_policy(host, port, &vnc_creds, tls_policy.clone())
                    .await
                    .map_err(|e| crate::runtime::vnc_connect_error_hint(e, &tls_policy))
            })
            .await
            {
                Ok(Ok(client)) => {
                    let (w, h) = client.size();
                    push_log!(&mut logs, format!("VNC 认证通过，远端桌面尺寸 {w}×{h}"));
                    drop(client);
                    let ms = started.elapsed().as_millis() as u64;
                    Ok(TestConnectionResult {
                        ok: true,
                        latency_ms: ms,
                        message: format!("VNC 认证成功（{w}×{h}，{ms} ms）"),
                        logs,
                    })
                }
                Ok(Err(e)) => {
                    push_log!(&mut logs, format!("VNC 认证失败：{e}"));
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: format!("VNC 认证失败：{e}"),
                        logs,
                    })
                }
                Err(_) => {
                    push_log!(&mut logs, "VNC 认证超时（12 秒）");
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: "VNC 认证超时（12 秒）".to_string(),
                        logs,
                    })
                }
            }
        }

        // ── 3: Telnet 真实 NVT 协商与首屏响应检测 ──
        3 => {
            push_log!(&mut logs, "正在执行 Telnet NVT 选项协商…");
            match tokio::time::timeout(
                auth_timeout,
                jsh_telnet::TelnetSession::connect(host, port, (80, 24)),
            )
            .await
            {
                Ok(Ok(mut session)) => {
                    push_log!(&mut logs, "Telnet NVT 协商完成，读取首屏响应…");
                    if let Ok(Ok(chunk)) = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        session.read_chunk(),
                    )
                    .await
                    {
                        let first = String::from_utf8_lossy(&chunk)
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("")
                            .trim()
                            .chars()
                            .take(64)
                            .collect::<String>();
                        if !first.is_empty() {
                            push_log!(&mut logs, format!("收到远端欢迎/提示符：{first}"));
                        }
                    }
                    let ms = started.elapsed().as_millis() as u64;
                    Ok(TestConnectionResult {
                        ok: true,
                        latency_ms: ms,
                        message: format!("Telnet 握手成功（{ms} ms）"),
                        logs,
                    })
                }
                Ok(Err(e)) => {
                    push_log!(&mut logs, format!("Telnet 握手失败：{e}"));
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: format!("Telnet 连接失败：{e}"),
                        logs,
                    })
                }
                Err(_) => {
                    push_log!(&mut logs, "Telnet 协商超时（12 秒）");
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: "Telnet 连接超时（12 秒）".to_string(),
                        logs,
                    })
                }
            }
        }

        // ── 4: FTP / FTPS 真实登录验证 + PWD 检查 ──
        4 => {
            let ftp_user = if effective_user.is_empty() {
                "anonymous".to_string()
            } else {
                effective_user.clone()
            };
            let ftp_pass = if !input.password.is_empty() {
                input.password.clone()
            } else if let Some(jsh_core::Credential {
                secret: jsh_core::Secret::Password(p),
                ..
            }) = saved_cred.as_ref()
            {
                p.clone()
            } else if ftp_user == "anonymous" {
                "anonymous@jokershell".to_string()
            } else {
                String::new()
            };
            push_log!(
                &mut logs,
                format!(
                    "正在执行 {} 登录验证（用户：{ftp_user}{}）…",
                    proto_label,
                    if input.ftps { "，AUTH TLS" } else { "" }
                ),
            );
            let mut cfg = jsh_ftp::FtpConfig::new(host, port, ftp_user, ftp_pass);
            cfg.ftps = input.ftps;
            cfg.tls_accept_invalid_certs = input.ftps && input.ftps_accept_invalid_certs;
            cfg.timeout_secs = 8;
            match tokio::time::timeout(auth_timeout, jsh_ftp::FtpSession::open(cfg)).await {
                Ok(Ok(mut session)) => {
                    let cwd = session.pwd().await.unwrap_or_else(|_| "/".to_string());
                    push_log!(
                        &mut logs,
                        format!("{proto_label} 登录认证通过，当前目录：{cwd}"),
                    );
                    let _ = session.close().await;
                    push_log!(&mut logs, "已发送 QUIT 关闭测试连接");
                    let ms = started.elapsed().as_millis() as u64;
                    Ok(TestConnectionResult {
                        ok: true,
                        latency_ms: ms,
                        message: format!("{proto_label} 认证成功（目录 {cwd}，{ms} ms）"),
                        logs,
                    })
                }
                Ok(Err(e)) => {
                    push_log!(&mut logs, format!("{proto_label} 登录认证失败：{e}"));
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: format!("{proto_label} 认证失败：{e}"),
                        logs,
                    })
                }
                Err(_) => {
                    push_log!(&mut logs, format!("{proto_label} 登录认证超时（12 秒）"));
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: format!("{proto_label} 认证超时（12 秒）"),
                        logs,
                    })
                }
            }
        }

        // ── 5: SMB2/3 真实 NTLM / Pass-the-Hash 认证 + 共享挂载校验 ──
        5 => {
            if effective_user.is_empty() {
                push_log!(&mut logs, "SMB 用户名为空，终止认证");
                return Ok(TestConnectionResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    message: "SMB 用户名不能为空".to_string(),
                    logs,
                });
            }
            let method = input
                .auth_method
                .as_deref()
                .unwrap_or("password")
                .to_ascii_lowercase();
            let secret = if method == "nthash" && !input.password.is_empty() {
                push_log!(
                    &mut logs,
                    format!("认证方式：NT Hash (Pass-the-Hash)，用户：{effective_user}"),
                );
                jsh_smb::SmbSecret::NtHash(input.password.clone())
            } else if !input.password.is_empty() {
                push_log!(
                    &mut logs,
                    format!("认证方式：NTLM 密码，用户：{effective_user}"),
                );
                jsh_smb::SmbSecret::Password(input.password.clone())
            } else if let Some(sc) = saved_cred.as_ref() {
                push_log!(
                    &mut logs,
                    format!("认证方式：复用已保存 SMB 凭证（用户：{effective_user}）"),
                );
                match &sc.secret {
                    jsh_core::Secret::NtHash(h) => jsh_smb::SmbSecret::NtHash(h.clone()),
                    jsh_core::Secret::Password(p) => jsh_smb::SmbSecret::Password(p.clone()),
                    _ => {
                        push_log!(&mut logs, "已保存凭证不是 SMB 支持的密码或 NT Hash");
                        return Ok(TestConnectionResult {
                            ok: false,
                            latency_ms: started.elapsed().as_millis() as u64,
                            message: "SMB 需要密码或 NT Hash 凭证".to_string(),
                            logs,
                        });
                    }
                }
            } else {
                push_log!(&mut logs, "未填写 SMB 密码或 NT Hash");
                return Ok(TestConnectionResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    message: "请填写 SMB 密码或 NT Hash 后再测试".to_string(),
                    logs,
                });
            };

            let share = input
                .smb_share
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("C$")
                .to_string();
            let target = jsh_smb::SmbTarget {
                host: host.to_string(),
                port,
                domain: input
                    .domain
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string(),
                username: effective_user.clone(),
                secret,
            };
            push_log!(
                &mut logs,
                format!("正在执行 SMB2/3 协商与认证，测试共享 \\\\{host}\\{share}…"),
            );
            match tokio::time::timeout(auth_timeout, async {
                let mut sess = jsh_smb::SmbSession::connect(&target).await?;
                sess.connect_share(&share).await?;
                Ok::<(), jsh_smb::SmbError>(())
            })
            .await
            {
                Ok(Ok(())) => {
                    push_log!(&mut logs, format!("SMB 认证通过，共享 {share} 可正常访问"));
                    let ms = started.elapsed().as_millis() as u64;
                    Ok(TestConnectionResult {
                        ok: true,
                        latency_ms: ms,
                        message: format!("SMB 认证成功（共享 {share}，{ms} ms）"),
                        logs,
                    })
                }
                Ok(Err(e)) => {
                    push_log!(&mut logs, format!("SMB 认证或共享访问失败：{e}"));
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: format!("SMB 认证失败：{e}"),
                        logs,
                    })
                }
                Err(_) => {
                    push_log!(&mut logs, "SMB 认证超时（12 秒）");
                    Ok(TestConnectionResult {
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        message: "SMB 认证超时（12 秒）".to_string(),
                        logs,
                    })
                }
            }
        }

        _ => Ok(TestConnectionResult {
            ok: true,
            latency_ms: started.elapsed().as_millis() as u64,
            message: format!("端口 {host}:{port} 可达"),
            logs,
        }),
    }
}

// ─── 内置文本编辑器（本地 / 远程）────────────────────────────────────────

/// 内置编辑器读取结果。binary=true 时 content 为空，UI 提示不可编辑。
#[derive(serde::Serialize)]
pub struct FileContentDto {
    pub content: String,
    pub binary: bool,
    pub size: u64,
}

const MAX_EDIT_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn decode_file_content(bytes: &[u8]) -> FileContentDto {
    // NUL 字节是二进制文件的可靠标志；其余按 UTF-8 宽松解码（坏字节替换）。
    let binary = bytes.iter().take(8192).any(|&b| b == 0);
    let content = if binary {
        String::new()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    FileContentDto {
        content,
        binary,
        size: bytes.len() as u64,
    }
}

pub(crate) fn check_edit_size(size: u64) -> Result<(), String> {
    if size > MAX_EDIT_BYTES {
        Err(format!(
            "文件过大（{} MB），内置编辑器仅支持 4 MB 以下的文本文件",
            size / 1048576
        ))
    } else {
        Ok(())
    }
}

pub fn read_local_file(path: String) -> Result<FileContentDto, String> {
    validate_local_path(&path)?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("读取文件信息失败: {e}"))?;
    check_edit_size(meta.len())?;
    let bytes = std::fs::read(&path).map_err(|e| format!("读取文件失败: {e}"))?;
    Ok(decode_file_content(&bytes))
}

/// 本地路径元信息（不读内容）：供 FTP 下载前判断是否需要提示续传。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPathInfoDto {
    pub exists: bool,
    pub is_dir: bool,
    pub size: u64,
}

pub fn local_path_info(path: String) -> Result<LocalPathInfoDto, String> {
    validate_local_path(&path)?;
    match std::fs::metadata(&path) {
        Ok(meta) => Ok(LocalPathInfoDto {
            exists: true,
            is_dir: meta.is_dir(),
            size: meta.len(),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(LocalPathInfoDto {
            exists: false,
            is_dir: false,
            size: 0,
        }),
        Err(e) => Err(format!("读取路径信息失败: {e}")),
    }
}

/// 覆盖写入本地文件：属于高危写操作，必须先经用户确认。
pub async fn write_local_file(path: String, content: String) -> Result<(), String> {
    validate_local_path(&path)?;
    std::fs::write(&path, content.as_bytes()).map_err(|e| format!("保存失败: {e}"))
}

// ─── 本机会话文件面板：新建目录 / 重命名 / 删除 ─────────────────────────

/// 本机删除结果（字段与 SFTP 的删除报告对齐，前端可统一提示）。
#[derive(serde::Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalRemoveReport {
    pub files: u64,
    pub directories: u64,
}

/// 重解析点 / 符号链接判定：删除时只删条目本身，绝不递归进目标。
fn is_link_like(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 文件系统根 / 卷根（`C:\`、`/`）：删除必须拒绝。
fn is_fs_root(path: &std::path::Path) -> bool {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    resolved.parent().is_none() || resolved.file_name().is_none()
}

/// 递归删除本地路径，返回删除计数。目录递归；符号链接 / junction 只删自身。
fn remove_local_path(path: &std::path::Path) -> Result<LocalRemoveReport, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("路径不存在或不可访问（{}）: {e}", path.display()))?;
    let mut report = LocalRemoveReport {
        files: 0,
        directories: 0,
    };
    if meta.is_dir() && !is_link_like(&meta) {
        let entries = std::fs::read_dir(path)
            .map_err(|e| format!("读取目录失败（{}）: {e}", path.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("读取目录项失败（{}）: {e}", path.display()))?;
            let child = remove_local_path(&entry.path())?;
            report.files += child.files;
            report.directories += child.directories;
        }
        std::fs::remove_dir(path)
            .map_err(|e| format!("删除目录失败（{}）: {e}", path.display()))?;
        report.directories += 1;
        return Ok(report);
    }
    // 文件、符号链接、Windows junction：只删条目本身。
    if std::fs::remove_file(path).is_err() {
        // junction / 目录链接在 Windows 上是目录：remove_dir 只移除链接本身。
        std::fs::remove_dir(path).map_err(|e| format!("删除失败（{}）: {e}", path.display()))?;
    }
    report.files += 1;
    Ok(report)
}

/// 本机会话：新建目录。
pub fn local_mkdir(path: String) -> Result<(), String> {
    validate_local_path(&path)?;
    std::fs::create_dir(&path).map_err(|e| format!("新建目录失败: {e}"))
}

/// 本机会话：重命名 / 移动。目标已存在时拒绝（Windows 与 Unix 语义一致，绝不静默覆盖）。
/// Windows 大小写不敏感文件系统上的仅大小写变更（`foo.txt` → `FOO.TXT`）指向同一文件，
/// 必须允许重命名。
pub fn local_rename(from: String, to: String) -> Result<(), String> {
    validate_local_path(&from)?;
    validate_local_path(&to)?;
    if from == to {
        return Ok(());
    }
    if std::fs::symlink_metadata(&to).is_ok() {
        let from_path = std::path::Path::new(&from);
        let to_path = std::path::Path::new(&to);
        let same_identity = same_file_identity(from_path, to_path);
        #[cfg(windows)]
        {
            // 目标存在时仅允许两种情况：同一文件（大小写仅变更），或路径仅大小写不同。
            let case_only = same_identity || from.to_lowercase() == to.to_lowercase();
            if case_only {
                // Windows 上直接 rename 通常可更新大小写；若失败则借同目录临时名两步完成。
                if std::fs::rename(&from, &to).is_ok() {
                    return Ok(());
                }
                let parent = from_path.parent().unwrap_or_else(|| std::path::Path::new("."));
                let tmp = parent.join(format!(
                    ".jsh_rename_{}_{:x}",
                    std::process::id(),
                    rand::random::<u64>()
                ));
                std::fs::rename(&from, &tmp)
                    .map_err(|e| format!("重命名失败: {e}"))?;
                if let Err(e) = std::fs::rename(&tmp, &to) {
                    let _ = std::fs::rename(&tmp, &from);
                    return Err(format!("重命名失败: {e}"));
                }
                return Ok(());
            }
        }
        #[cfg(not(windows))]
        let _ = same_identity;
        return Err(format!("目标已存在: {to}"));
    }
    std::fs::rename(&from, &to).map_err(|e| format!("重命名失败: {e}"))
}

/// 本机会话：删除文件或目录（目录递归；链接 / junction 只删自身）。
/// 大目录放到阻塞线程池，避免卡住 Tauri 主线程。
pub async fn local_remove(path: String) -> Result<LocalRemoveReport, String> {
    validate_local_path(&path)?;
    if is_fs_root(std::path::Path::new(&path)) {
        return Err("拒绝删除文件系统根目录".into());
    }
    tokio::task::spawn_blocking(move || remove_local_path(std::path::Path::new(&path)))
        .await
        .map_err(|e| format!("删除任务失败: {e}"))?
}

pub async fn read_remote_file(
    state: &AppState,
    sid: String,
    path: String,
) -> Result<FileContentDto, String> {
    read_remote_file_impl(&state, &sid, &path).await
}

/// 无 UI 可调用的远端读文件实现（MCP 服务端复用）。
pub async fn read_remote_file_impl(
    state: &AppState,
    sid: &str,
    path: &str,
) -> Result<FileContentDto, String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if state.smb_sessions.contains_key(&sid) {
        return crate::smb::smb_read_file_inner(state, sid.get().to_string(), path.to_string())
            .await;
    }
    if let Some(cfs) = state.runtime.container_fs(sid) {
        let meta = cfs.stat(path).await.map_err(|e| e.to_string())?;
        if meta.is_dir {
            return Err("目标是目录，无法作为文件打开".into());
        }
        check_edit_size(meta.size)?;
        let bytes = cfs.read_file(path).await.map_err(|e| e.to_string())?;
        return Ok(decode_file_content(&bytes));
    }
    let fs = state
        .runtime
        .ensure_sftp(sid)
        .await
        .ok_or("当前会话不支持 SFTP，无法在编辑器中打开")?;
    let meta = fs.stat(path).await.map_err(|e| e.to_string())?;
    check_edit_size(meta.size)?;
    let mut bytes = Vec::with_capacity(meta.size as usize);
    let mut offset = 0u64;
    loop {
        let chunk = fs
            .read(path, offset, 64 * 1024)
            .await
            .map_err(|e| e.to_string())?;
        if chunk.is_empty() {
            break;
        }
        bytes.extend_from_slice(&chunk);
        offset += chunk.len() as u64;
        if offset >= meta.size {
            break;
        }
    }
    Ok(decode_file_content(&bytes))
}

pub async fn write_remote_file(
    state: &AppState,
    sid: String,
    path: String,
    content: String,
) -> Result<(), String> {
    write_remote_file_impl(&state, &sid, &path, &content).await
}

/// 无 UI 可调用的远端写文件实现（MCP 服务端复用）。
pub async fn write_remote_file_impl(
    state: &AppState,
    sid: &str,
    path: &str,
    content: &str,
) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if state.smb_sessions.contains_key(&sid) {
        return crate::smb::smb_write_file_inner(
            state,
            sid.get().to_string(),
            path.to_string(),
            content.to_string(),
        )
        .await;
    }
    if let Some(cfs) = state.runtime.container_fs(sid) {
        return cfs
            .write_file(path, content.as_bytes())
            .await
            .map_err(|e| e.to_string());
    }
    let fs = state
        .runtime
        .ensure_sftp(sid)
        .await
        .ok_or("当前会话不支持 SFTP，无法保存")?;
    // offset=0 时 SFTP write 带 TRUNCATE，整文件覆盖。
    fs.write(path, 0, content.as_bytes())
        .await
        .map_err(|e| e.to_string())
}

// ─── 文件传输 ───────────────────────────────────────────────────────────

pub async fn start_upload(
    state: &AppState,
    sid: String,
    remote_dir: String,
    local_path: String,
) -> Result<String, String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    let file_name = std::path::Path::new(&local_path)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("无效的本地文件路径")?
        .to_string();
    let remote = join_remote_child(&remote_dir, &file_name);
    if state.runtime.container_fs(sid).is_some() {
        let local = std::path::PathBuf::from(&local_path);
        let total = tokio::fs::metadata(&local)
            .await
            .map_err(|e| format!("读取本地文件信息失败: {e}"))?
            .len();
        let local_display = local.to_string_lossy().to_string();
        state.audit.log_transfer(sid, "UPLOAD", &local_display, &remote);
        let registry = state.runtime.transfers();
        let id = registry.begin_new(
            crate::transfers::TransferOp::ContainerUpload {
                sid,
                local: local.clone(),
                remote: remote.clone(),
            },
            sid,
            "container",
            jsh_core::TransferDirection::Upload,
            file_name,
            local_display,
            remote.clone(),
            total,
            false,
        );
        let st = (*state).clone();
        tokio::spawn(async move {
            let _ = container_upload_transfer(&st, id, sid, &local, &remote).await;
        });
        return Ok(id.get().to_string());
    }
    let (id, _rx) = enqueue_transfer(
        &state,
        sid,
        jsh_core::TransferDirection::Upload,
        remote,
        std::path::PathBuf::from(local_path),
    )
    .await?;
    Ok(id.get().to_string())
}

pub async fn start_download(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_path: String,
) -> Result<String, String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    if let Some(cfs) = state.runtime.container_fs(sid) {
        let meta = cfs.stat(&remote_path).await.map_err(|e| e.to_string())?;
        if meta.is_dir {
            return Err("该路径是目录，请使用“下载目录”".into());
        }
        let name = remote_path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("download")
            .to_string();
        let local = std::path::PathBuf::from(&local_path);
        let local_display = local.to_string_lossy().to_string();
        state
            .audit
            .log_transfer(sid, "DOWNLOAD", &local_display, &remote_path);
        let registry = state.runtime.transfers();
        let id = registry.begin_new(
            crate::transfers::TransferOp::ContainerDownload {
                sid,
                remote: remote_path.clone(),
                local: local.clone(),
            },
            sid,
            "container",
            jsh_core::TransferDirection::Download,
            name,
            local_display,
            remote_path.clone(),
            meta.size,
            false,
        );
        let st = (*state).clone();
        tokio::spawn(async move {
            let _ = container_download_transfer(&st, id, sid, &remote_path, &local).await;
        });
        return Ok(id.get().to_string());
    }
    let (id, _rx) = enqueue_transfer(
        &state,
        sid,
        jsh_core::TransferDirection::Download,
        remote_path,
        std::path::PathBuf::from(local_path),
    )
    .await?;
    Ok(id.get().to_string())
}

/// 提交一个传输任务并返回 (任务 id, 事件订阅)。
///
/// 订阅必须在投递 StartTransfer **之前**建立，等待方才能看到终态事件。
/// Tauri 命令丢弃接收端（不等结果），MCP 工具用它等待完成。
pub(crate) async fn enqueue_transfer(
    state: &AppState,
    sid: jsh_core::SessionId,
    direction: jsh_core::TransferDirection,
    remote: String,
    local: std::path::PathBuf,
) -> Result<
    (
        jsh_core::TransferId,
        tokio::sync::broadcast::Receiver<Event>,
    ),
    String,
> {
    let local_display = local.to_string_lossy().to_string();
    match direction {
        jsh_core::TransferDirection::Upload => {
            state
                .audit
                .log_transfer(sid, "UPLOAD", &local_display, &remote);
        }
        jsh_core::TransferDirection::Download => {
            state
                .audit
                .log_transfer(sid, "DOWNLOAD", &local_display, &remote);
        }
    }
    let task = state
        .runtime
        .prepare_transfer(sid, direction, remote, local)
        .await
        .map_err(|e| e.to_string())?;
    let id = task.id;
    // 登记到统一传输中心（SFTP 队列的进度事件随后更新同一记录）。
    let _ = local_display;
    let rx = register_and_start_sftp_task(state, task)?;
    Ok((id, rx))
}

/// 把 SFTP 任务登记到统一传输中心并投递 StartTransfer。
/// 压缩上传/下载与普通 enqueue_transfer 共用，缺少 register 会导致
/// 进度转发与 wait_transfer_terminal 永远收不到终态事件。
fn register_and_start_sftp_task(
    state: &AppState,
    task: jsh_core::TransferTask,
) -> Result<tokio::sync::broadcast::Receiver<Event>, String> {
    let id = task.id;
    let sid = task.session_id;
    let direction = task.direction;
    let name = match direction {
        jsh_core::TransferDirection::Upload => {
            crate::transfers::file_name_of(&task.local_path.to_string_lossy())
        }
        jsh_core::TransferDirection::Download => crate::transfers::file_name_of(&task.remote_path),
    };
    state.runtime.transfers().register(
        id,
        crate::transfers::TransferOp::Sftp { task: task.clone() },
        sid,
        "sftp",
        direction,
        name,
        task.local_path.to_string_lossy().to_string(),
        task.remote_path.clone(),
        task.bytes_total,
        true,
        0,
    );
    let rx = state.bus.subscribe();
    if state
        .bus
        .try_send_command(Command::StartTransfer { task })
        .is_none()
    {
        state
            .runtime
            .transfers()
            .fail(id, "命令队列已满，传输未能启动");
        return Err("命令队列已满".to_string());
    }
    Ok(rx)
}

// ─── 统一传输中心：列表 / 暂停 / 恢复 / 取消 / 重试 / 清空 ──────────────

/// 全部传输任务（含本会话历史）。前端传输面板与 MCP `list_transfers` 共用。
pub fn list_transfers(state: &AppState) -> Vec<crate::transfers::TransferRecord> {
    state.runtime.transfer_tasks()
}

/// 请求暂停：置中止标志并中止 SFTP 队列令牌；状态在协议层确认后落成 paused。
pub async fn pause_transfer(state: &AppState, task_id: u64) -> Result<(), String> {
    let id = jsh_core::TransferId(task_id);
    if !state.runtime.transfers().pause(id) {
        return Err("任务不存在或已结束".into());
    }
    state.runtime.cancel_queue(id);
    Ok(())
}

/// 取消任务：终态由协议层确认后恰好发一次。
pub async fn cancel_transfer(state: &AppState, task_id: u64) -> Result<(), String> {
    if state.runtime.cancel_transfer(jsh_core::TransferId(task_id)) {
        Ok(())
    } else {
        Err("任务不存在或已结束".into())
    }
}

/// 恢复暂停的任务（各协议按自己的续传能力重跑）。
pub async fn resume_transfer(state: &AppState, task_id: u64) -> Result<(), String> {
    let id = jsh_core::TransferId(task_id);
    let op = state
        .runtime
        .transfers()
        .resume(id)
        .ok_or("任务不存在或不在暂停状态")?;
    dispatch_transfer_op(&state, id, op).await
}

/// 重试失败/已取消的任务（可续传任务保留偏移，不可续传从头开始）。
pub async fn retry_transfer(state: &AppState, task_id: u64) -> Result<(), String> {
    let id = jsh_core::TransferId(task_id);
    let op = state
        .runtime
        .transfers()
        .retry(id)
        .ok_or("只有失败或已取消的任务可以重试")?;
    dispatch_transfer_op(&state, id, op).await
}

/// 清空全部终态任务（进行中/暂停的保留），返回清除数量。
pub fn clear_transfers(state: &AppState) -> usize {
    state.runtime.transfers().clear_finished()
}

/// 按任务记录重跑（暂停恢复 / 失败重试）：从注册表取回协议参数后统一分派。
/// 任何早期校验失败（源文件不存在、会话已关闭、队列满等）都必须把任务落为 failed，
/// 否则任务会永远停在 queued 状态。
pub(crate) async fn dispatch_transfer_op(
    state: &AppState,
    id: jsh_core::TransferId,
    op: crate::transfers::TransferOp,
) -> Result<(), String> {
    let result = dispatch_transfer_op_inner(state, id, op).await;
    if let Err(e) = &result {
        let still_active = state
            .runtime
            .transfers()
            .get(id)
            .map(|r| !r.is_terminal())
            .unwrap_or(false);
        if still_active {
            state.runtime.transfers().fail(id, e.clone());
        }
    }
    result
}

async fn dispatch_transfer_op_inner(
    state: &AppState,
    id: jsh_core::TransferId,
    op: crate::transfers::TransferOp,
) -> Result<(), String> {
    use crate::transfers::TransferOp as Op;
    match op {
        Op::Sftp { mut task } => {
            let rec = state.runtime.transfers().get(id).ok_or("任务不存在")?;
            task.id = id;
            task.bytes_done = rec.done;
            task.state = jsh_core::TransferState::Queued;
            state
                .bus
                .try_send_command(Command::StartTransfer { task })
                .ok_or("命令队列已满")?;
            Ok(())
        }
        Op::FtpUpload {
            sid,
            local,
            remote,
            resume,
        } => crate::ftp::ftp_upload_resume_impl(
            state,
            sid,
            local.to_string_lossy().into_owned(),
            remote,
            resume,
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::FtpDownload {
            sid,
            remote,
            local,
            resume,
        } => crate::ftp::ftp_download_resume_impl(
            state,
            sid,
            remote,
            local.to_string_lossy().into_owned(),
            resume,
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::FtpUploadTree {
            sid,
            local,
            remote,
            resume,
            into_parent,
        } => crate::ftp::ftp_upload_tree_impl(
            state,
            sid,
            local.to_string_lossy().into_owned(),
            remote,
            crate::ftp::FtpTreeTransferOptions {
                resume,
                into_parent,
            },
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::FtpDownloadTree {
            sid,
            remote,
            local,
            resume,
            into_parent,
        } => crate::ftp::ftp_download_tree_impl(
            state,
            sid,
            remote,
            local.to_string_lossy().into_owned(),
            crate::ftp::FtpTreeTransferOptions {
                resume,
                into_parent,
            },
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::SmbDownload { sid, remote, local } => crate::smb::smb_download_file_impl(
            state,
            sid.get().to_string(),
            remote,
            local.to_string_lossy().into_owned(),
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::SmbDownloadDir { sid, remote, local } => crate::smb::smb_download_dir_impl(
            state,
            sid.get().to_string(),
            remote,
            local.to_string_lossy().into_owned(),
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::SmbUpload { sid, local, remote } => crate::smb::smb_upload_file_impl(
            state,
            sid.get().to_string(),
            local.to_string_lossy().into_owned(),
            remote,
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::SmbUploadDir { sid, local, remote } => crate::smb::smb_upload_dir_impl(
            state,
            sid.get().to_string(),
            local.to_string_lossy().into_owned(),
            remote,
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::SmbDownloadTree { sid, remote, local } => crate::smb::smb_download_tree_impl(
            state,
            sid.get().to_string(),
            remote,
            local.to_string_lossy().into_owned(),
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::SmbUploadTree { sid, local, remote } => crate::smb::smb_upload_tree_impl(
            state,
            sid.get().to_string(),
            local.to_string_lossy().into_owned(),
            remote,
            Some(id),
        )
        .await
        .map(|_| ()),
        Op::LocalCopy { from, to } => {
            local_copy_impl(
                state,
                from.to_string_lossy().into_owned(),
                to.to_string_lossy().into_owned(),
                Some(id),
            )
            .await
        }
        Op::ContainerUpload { sid, local, remote } => {
            container_upload_transfer(state, id, sid, &local, &remote).await
        }
        Op::ContainerDownload { sid, remote, local } => {
            container_download_transfer(state, id, sid, &remote, &local).await
        }
    }
}

// ─── 本地文件复制（纳入统一传输中心）────────────────────────────────────

/// 本地文件复制：分块读写 + 字节进度 + 暂停/取消。
pub async fn local_copy(state: &AppState, from: String, to: String) -> Result<(), String> {
    local_copy_impl(&state, from, to, None).await
}

/// 无 UI 可调用的本地复制实现；`existing` 为暂停恢复/失败重试沿用的任务 id。
/// 目标已有长度与任务记录一致时从该偏移续写，否则从头覆盖。
/// 比较两个路径是否指向同一文件；用于拒绝自复制截断源文件。
/// Unix 上比较 dev+ino 可识别硬链接；Windows 上通过
/// GetFileInformationByHandle 比较卷序列号 + 文件索引（可识别硬链接）。
fn same_file_identity(a: &std::path::Path, b: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
            _ => false,
        }
    }
    #[cfg(windows)]
    {
        windows_same_file_identity(a, b)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (a, b);
        false
    }
}

#[cfg(windows)]
fn windows_same_file_identity(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            file: *mut std::ffi::c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
    }

    fn file_identity(path: &std::path::Path) -> Option<(u32, u64)> {
        let file = std::fs::File::open(path).ok()?;
        let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetFileInformationByHandle(file.as_raw_handle() as *mut std::ffi::c_void, &mut info)
        };
        if ok == 0 {
            return None;
        }
        let index = ((info.file_index_high as u64) << 32) | info.file_index_low as u64;
        Some((info.volume_serial_number, index))
    }

    match (file_identity(a), file_identity(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

fn same_file_path(from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    match (std::fs::canonicalize(from), std::fs::canonicalize(to)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub(crate) async fn local_copy_impl(
    state: &AppState,
    from: String,
    to: String,
    existing: Option<jsh_core::TransferId>,
) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

    if from.is_empty() || to.is_empty() {
        return Err("源路径与目标路径不能为空".into());
    }
    if from.as_bytes().contains(&0) || to.as_bytes().contains(&0) {
        return Err("路径包含非法 NUL 字节".into());
    }
    let src_meta = tokio::fs::metadata(&from)
        .await
        .map_err(|e| format!("读取源文件信息失败: {e}"))?;
    if !src_meta.is_file() {
        return Err("本地复制只支持普通文件".into());
    }
    let same_path = same_file_path(&from, &to);
    let same_inode = tokio::fs::metadata(&to).await.is_ok()
        && same_file_identity(std::path::Path::new(&from), std::path::Path::new(&to));
    if same_path || same_inode {
        let msg = "源路径与目标路径指向同一文件，已拒绝复制".to_string();
        if let Some(id) = existing {
            state.runtime.transfers().fail(id, msg.clone());
        }
        return Err(msg);
    }
    let total = src_meta.len();
    let registry = state.runtime.transfers();
    let id = existing.unwrap_or_else(|| {
        registry.begin_new(
            crate::transfers::TransferOp::LocalCopy {
                from: from.clone().into(),
                to: to.clone().into(),
            },
            // 本地复制不属于任何会话：用 0 占位，关闭会话不会误取消它。
            jsh_core::SessionId(0),
            "local",
            jsh_core::TransferDirection::Download,
            crate::transfers::file_name_of(&from),
            from.clone(),
            to.clone(),
            total,
            true,
        )
    });
    registry.begin_existing(id);
    let abort = registry.abort_handle(id);
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        let msg = match registry.abort_handle(id).and_then(|a| a.intent()) {
            Some(crate::transfers::AbortIntent::Pause) => "传输已暂停（可在传输面板恢复）",
            _ => "传输已取消",
        };
        registry.finish_aborted(id);
        return Err(msg.to_string());
    }

    // 所有错误路径都必须让注册表进入终态，否则传输面板会永远显示“进行中”。
    let result: Result<(), String> = async {
        let mut src = tokio::fs::File::open(&from)
            .await
            .map_err(|e| format!("打开源文件失败: {e}"))?;
        // 取消检查必须在打开/截断目标之前：已取消/暂停的任务不得改动目标文件。
        if abort.as_ref().is_some_and(|a| a.is_aborted()) {
            let msg = match registry.abort_handle(id).and_then(|a| a.intent()) {
                Some(crate::transfers::AbortIntent::Pause) => "传输已暂停（可在传输面板恢复）",
                _ => "传输已取消",
            };
            registry.finish_aborted(id);
            return Err(msg.to_string());
        }
        let mut dst = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            // 有意不截断：续传时保留已有内容，随后按偏移 seek；从头开始时显式 set_len(0)。
            .truncate(false)
            .open(&to)
            .await
            .map_err(|e| format!("打开目标文件失败: {e}"))?;
        let dst_len = dst.metadata().await.map(|m| m.len()).unwrap_or(0);
        let rec_done = registry.get(id).map(|r| r.done).unwrap_or(0);
        let offset = if rec_done > 0 && dst_len == rec_done && rec_done <= total {
            rec_done
        } else {
            0
        };
        if offset > 0 {
            src.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| format!("定位源文件失败: {e}"))?;
        } else {
            dst.set_len(0)
                .await
                .map_err(|e| format!("截断目标文件失败: {e}"))?;
        }
        dst.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| format!("定位目标文件失败: {e}"))?;

        let mut buf = vec![0u8; 256 * 1024];
        let mut done = offset;
        loop {
            if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                let msg = match registry.abort_handle(id).and_then(|a| a.intent()) {
                    Some(crate::transfers::AbortIntent::Pause) => "传输已暂停（可在传输面板恢复）",
                    _ => "传输已取消",
                };
                registry.finish_aborted(id);
                return Err(msg.to_string());
            }
            let n = src
                .read(&mut buf)
                .await
                .map_err(|e| format!("读取源文件失败: {e}"))?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])
                .await
                .map_err(|e| format!("写入目标文件失败: {e}"))?;
            done += n as u64;
            registry.progress(id, done, total);
        }
        dst.flush()
            .await
            .map_err(|e| format!("刷新目标文件失败: {e}"))?;
        Ok(())
    }
    .await;

    match result {
        Ok(()) => {
            registry.complete(id);
            Ok(())
        }
        Err(e) => {
            // 暂停/取消已由上面的 finish_aborted 落定，不能改写成失败。
            let still_active = registry
                .get(id)
                .map(|r| matches!(r.state.as_str(), "running" | "queued"))
                .unwrap_or(false);
            if still_active {
                registry.fail(id, e.clone());
            }
            Err(e)
        }
    }
}

// ─── 端口转发 / SFTP 提权 ───────────────────────────────────────────────

/// kind: 0 本地(L) / 1 远程(R) / 2 动态(SOCKS5)
pub fn add_forward(
    state: &AppState,
    sid: String,
    kind: i32,
    listen: String,
    target: String,
) -> Result<(), String> {
    add_forward_impl(&state, &sid, kind, &listen, &target)
}

/// 无 UI 可调用的新增转发实现（MCP 服务端复用）。
pub fn add_forward_impl(
    state: &AppState,
    sid: &str,
    kind: i32,
    listen: &str,
    target: &str,
) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    let kind = match kind {
        0 => jsh_core::ForwardKind::Local,
        1 => jsh_core::ForwardKind::Remote,
        _ => jsh_core::ForwardKind::Dynamic,
    };
    let rule = jsh_core::ForwardRule {
        kind,
        listen: listen.to_string(),
        target: target.to_string(),
        session_id: sid,
        auto_reconnect: true,
    };
    state
        .bus
        .try_send_command(Command::AddForward {
            session_id: sid,
            rule,
        })
        .ok_or("命令队列已满".to_string())
        .map(|_| ())
}

pub fn remove_forward(state: &AppState, sid: String, forward_id: u64) -> Result<(), String> {
    remove_forward_impl(&state, &sid, forward_id)
}

/// 无 UI 可调用的移除转发实现（MCP 服务端复用）。
pub fn remove_forward_impl(state: &AppState, sid: &str, forward_id: u64) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    state
        .bus
        .try_send_command(Command::RemoveForward {
            session_id: sid,
            forward_id,
        })
        .ok_or("命令队列已满".to_string())
        .map(|_| ())
}

pub fn list_forwards(state: &AppState, sid: String) -> Vec<serde_json::Value> {
    list_forwards_impl(&state, &sid)
}

/// 无 UI 可调用的转发列表实现（MCP 服务端复用）。
pub fn list_forwards_impl(state: &AppState, sid: &str) -> Vec<serde_json::Value> {
    let Some(sid_ok) = sid.parse::<u64>().ok().map(jsh_core::SessionId) else {
        return Vec::new();
    };
    state
        .runtime
        .forwards_of(sid_ok)
        .into_iter()
        .map(|(id, kind, desc)| serde_json::json!({ "id": id, "kind": kind, "desc": desc }))
        .collect()
}

/// SFTP sudo 提权：password 为空时使用会话凭证里的密码（NOPASSWD 亦可）。
/// 结果经 sftp:state 事件反馈。
pub fn enable_sudo(state: &AppState, sid: String, password: Option<String>) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    state
        .bus
        .try_send_command(Command::EnableSudo {
            session_id: sid,
            password: password.filter(|p| !p.is_empty()),
        })
        .ok_or("命令队列已满".to_string())
        .map(|_| ())
}

// ─── 远程文件操作（右键菜单）─────────────────────────────────────────────

// 直接 await SFTP 后端操作：前端拿到 Ok 后再刷新才不会出现“刷新早于落盘”。
// EventBus 的 FileMkdir/FileRename/FileRemove 仍保留给 selftest 与其它内部分支。
pub async fn file_mkdir(state: &AppState, sid: String, path: String) -> Result<(), String> {
    file_mkdir_impl(&state, &sid, &path).await
}

/// 无 UI 可调用的新建目录实现（MCP 服务端复用）。
pub async fn file_mkdir_impl(state: &AppState, sid: &str, path: &str) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if let Some(cfs) = state.runtime.container_fs(sid) {
        return cfs.mkdir(path).await.map_err(|e| e.to_string());
    }
    let fs = state
        .runtime
        .ensure_sftp(sid)
        .await
        .ok_or("当前会话不支持 SFTP，无法新建目录")?;
    fs.mkdir(path).await.map_err(|e| e.to_string())
}

pub async fn file_rename(
    state: &AppState,
    sid: String,
    from: String,
    to: String,
) -> Result<(), String> {
    file_rename_impl(&state, &sid, &from, &to).await
}

/// 无 UI 可调用的重命名实现（MCP 服务端复用）。
pub async fn file_rename_impl(
    state: &AppState,
    sid: &str,
    from: &str,
    to: &str,
) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if let Some(cfs) = state.runtime.container_fs(sid) {
        return cfs.rename(from, to).await.map_err(|e| e.to_string());
    }
    let fs = state
        .runtime
        .ensure_sftp(sid)
        .await
        .ok_or("当前会话不支持 SFTP，无法重命名")?;
    fs.rename(from, to).await.map_err(|e| e.to_string())
}

pub async fn file_remove(state: &AppState, sid: String, path: String) -> Result<(), String> {
    file_remove_impl(&state, &sid, &path).await
}

/// 无 UI 可调用的删除实现（MCP 服务端复用）。
pub async fn file_remove_impl(state: &AppState, sid: &str, path: &str) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if let Some(cfs) = state.runtime.container_fs(sid) {
        return cfs.remove(path).await.map_err(|e| e.to_string());
    }
    let fs = state
        .runtime
        .ensure_sftp(sid)
        .await
        .ok_or("当前会话不支持 SFTP，无法删除")?;
    // SFTP FileSystem::remove 对目录递归删除，并带根路径护栏。
    fs.remove(path).await.map_err(|e| e.to_string())
}

/// 修改远端 SFTP 文件/目录权限（POSIX 八进制，如 0o755）。
pub async fn file_chmod_impl(
    state: &AppState,
    sid: &str,
    path: &str,
    mode: u32,
) -> Result<(), String> {
    let sid = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if let Some(cfs) = state.runtime.container_fs(sid) {
        return cfs.chmod(path, mode).await.map_err(|e| e.to_string());
    }
    let fs = state
        .runtime
        .ensure_sftp(sid)
        .await
        .ok_or("当前会话不支持 SFTP，无法修改权限")?;
    fs.chmod(path, mode).await.map_err(|e| e.to_string())
}

/// 纯 SFTP 原生递归上传目录（不依赖远端 `tar` 命令，兼容 Windows OpenSSH / Alpine / chroot）。
pub async fn sftp_upload_dir_impl(
    state: &AppState,
    sid: &str,
    local_dir: &str,
    remote_parent: &str,
) -> Result<(usize, usize), String> {
    use tokio::io::AsyncReadExt;
    validate_local_path(local_dir)?;
    let sid_num = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if let Some(cfs) = state.runtime.container_fs(sid_num) {
        return container_upload_dir_impl(&cfs, local_dir, remote_parent).await;
    }
    let fs = state
        .runtime
        .ensure_sftp(sid_num)
        .await
        .ok_or("当前会话不支持 SFTP，无法上传目录")?;
    let src_root = std::path::PathBuf::from(local_dir);
    if !src_root.is_dir() {
        return Err("所选本地路径不是目录".into());
    }
    let root_name = src_root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or("无效的本地目录名")?;
    let remote_root = if remote_parent.is_empty() || remote_parent == "/" {
        format!("/{root_name}")
    } else {
        format!("{}/{root_name}", remote_parent.trim_end_matches('/'))
    };
    let _ = fs.mkdir(&remote_root).await;

    let mut stack: Vec<(std::path::PathBuf, String, usize)> =
        vec![(src_root, remote_root, 0)];
    let mut files = 0usize;
    let mut dirs = 1usize;
    const CHUNK: usize = 256 * 1024;
    const MAX_DEPTH: usize = 64;

    while let Some((cur_local, cur_remote, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(format!("目录层级超过 {MAX_DEPTH} 层，已中止"));
        }
        let mut rd = tokio::fs::read_dir(&cur_local)
            .await
            .map_err(|e| format!("读取本地目录失败: {e}"))?;
        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| format!("遍历本地目录失败: {e}"))?
        {
            let name = entry.file_name().to_string_lossy().to_string();
            let ft = entry
                .file_type()
                .await
                .map_err(|e| format!("读取文件类型失败: {e}"))?;
            if ft.is_symlink() {
                continue;
            }
            let child_remote = format!("{}/{}", cur_remote.trim_end_matches('/'), name);
            if ft.is_dir() {
                let _ = fs.mkdir(&child_remote).await;
                dirs += 1;
                stack.push((entry.path(), child_remote, depth + 1));
            } else if ft.is_file() {
                let mut f = tokio::fs::File::open(entry.path())
                    .await
                    .map_err(|e| format!("打开本地文件失败: {e}"))?;
                let mut offset = 0u64;
                let mut buf = vec![0u8; CHUNK];
                let mut wrote_any = false;
                loop {
                    let n = f
                        .read(&mut buf)
                        .await
                        .map_err(|e| format!("读取本地文件失败: {e}"))?;
                    if n == 0 {
                        if !wrote_any {
                            fs.write(&child_remote, 0, &[])
                                .await
                                .map_err(|e| e.to_string())?;
                        }
                        break;
                    }
                    fs.write(&child_remote, offset, &buf[..n])
                        .await
                        .map_err(|e| e.to_string())?;
                    offset += n as u64;
                    wrote_any = true;
                }
                files += 1;
            }
        }
    }
    Ok((files, dirs))
}

/// 纯 SFTP 原生递归下载目录（不依赖远端 `tar` 命令，兼容 Windows OpenSSH / Alpine / chroot）。
pub async fn sftp_download_dir_impl(
    state: &AppState,
    sid: &str,
    remote_dir: &str,
    local_parent: &str,
) -> Result<(usize, usize), String> {
    use tokio::io::AsyncWriteExt;
    validate_local_path(local_parent)?;
    let sid_num = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if let Some(cfs) = state.runtime.container_fs(sid_num) {
        return container_download_dir_impl(&cfs, remote_dir, local_parent).await;
    }
    let fs = state
        .runtime
        .ensure_sftp(sid_num)
        .await
        .ok_or("当前会话不支持 SFTP，无法下载目录")?;
    let base = safe_download_root_name(remote_dir)?;
    let local_root = std::path::PathBuf::from(local_parent).join(&base);
    tokio::fs::create_dir_all(&local_root)
        .await
        .map_err(|e| format!("创建本地目录失败: {e}"))?;

    let mut stack: Vec<(String, std::path::PathBuf, usize)> =
        vec![(remote_dir.to_string(), local_root, 0)];
    let mut files = 0usize;
    let mut dirs = 1usize;
    let mut skipped: Vec<(String, String)> = Vec::new();
    const CHUNK: usize = 256 * 1024;
    const MAX_DEPTH: usize = 64;

    while let Some((cur_remote, cur_local, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(format!("远端目录层级超过 {MAX_DEPTH} 层，已中止"));
        }
        let entries = fs.readdir(&cur_remote).await.map_err(|e| e.to_string())?;
        for entry in entries {
            let entry_name = match crate::transfers::safe_local_entry_name(&entry.name) {
                Ok(name) => name,
                Err(reason) => {
                    skipped.push((entry.name.clone(), reason));
                    continue;
                }
            };
            let child_remote = if cur_remote.ends_with('/') {
                format!("{}{}", cur_remote, entry_name)
            } else {
                format!("{}/{}", cur_remote, entry_name)
            };
            let child_local = cur_local.join(entry_name);
            if entry.is_dir {
                tokio::fs::create_dir_all(&child_local)
                    .await
                    .map_err(|e| format!("创建本地子目录失败: {e}"))?;
                dirs += 1;
                stack.push((child_remote, child_local, depth + 1));
            } else {
                let mut f = tokio::fs::File::create(&child_local)
                    .await
                    .map_err(|e| format!("创建本地文件失败: {e}"))?;
                let mut offset = 0u64;
                loop {
                    let data = fs
                        .read(&child_remote, offset, CHUNK)
                        .await
                        .map_err(|e| e.to_string())?;
                    if data.is_empty() {
                        break;
                    }
                    f.write_all(&data)
                        .await
                        .map_err(|e| format!("写入本地文件失败: {e}"))?;
                    offset += data.len() as u64;
                }
                let _ = f.flush().await;
                files += 1;
            }
        }
    }
    reject_skipped_download_entries(&skipped)?;
    Ok((files, dirs))
}

/// 目录下载遇到无法安全保存到本地文件系统的远端条目名时，
/// 不能静默跳过并报告成功：汇总数量与名称返回明确错误。
fn reject_skipped_download_entries(skipped: &[(String, String)]) -> Result<(), String> {
    if skipped.is_empty() {
        return Ok(());
    }
    const SHOW: usize = 5;
    let shown: Vec<String> = skipped
        .iter()
        .take(SHOW)
        .map(|(name, reason)| format!("{name:?}（{reason}）"))
        .collect();
    let more = if skipped.len() > SHOW {
        format!(" 等共 {} 项", skipped.len())
    } else {
        String::new()
    };
    Err(format!(
        "目录下载未完成：{} 个远端条目名无法安全保存到本地，已跳过：{}{more}",
        skipped.len(),
        shown.join("、")
    ))
}

// ─── 容器文件通道：目录上传/下载与单文件传输任务 ──────────────────────────

async fn container_upload_dir_impl(
    cfs: &crate::container_fs::ContainerFs,
    local_dir: &str,
    remote_parent: &str,
) -> Result<(usize, usize), String> {
    let src_root = std::path::PathBuf::from(local_dir);
    if !src_root.is_dir() {
        return Err("所选本地路径不是目录".into());
    }
    let root_name = src_root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or("无效的本地目录名")?;
    let remote_root = if remote_parent.is_empty() || remote_parent == "/" {
        format!("/{root_name}")
    } else {
        format!("{}/{root_name}", remote_parent.trim_end_matches('/'))
    };
    cfs.mkdir(&remote_root).await.map_err(|e| e.to_string())?;

    let mut stack: Vec<(std::path::PathBuf, String, usize)> =
        vec![(src_root, remote_root, 0)];
    let mut files = 0usize;
    let mut dirs = 1usize;
    const MAX_DEPTH: usize = 64;

    while let Some((cur_local, cur_remote, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(format!("目录层级超过 {MAX_DEPTH} 层，已中止"));
        }
        let mut rd = tokio::fs::read_dir(&cur_local)
            .await
            .map_err(|e| format!("读取本地目录失败: {e}"))?;
        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| format!("遍历本地目录失败: {e}"))?
        {
            let name = entry.file_name().to_string_lossy().to_string();
            let ft = entry
                .file_type()
                .await
                .map_err(|e| format!("读取文件类型失败: {e}"))?;
            if ft.is_symlink() {
                continue;
            }
            let child_remote = format!("{}/{}", cur_remote.trim_end_matches('/'), name);
            if ft.is_dir() {
                cfs.mkdir(&child_remote)
                    .await
                    .map_err(|e| e.to_string())?;
                dirs += 1;
                stack.push((entry.path(), child_remote, depth + 1));
            } else if ft.is_file() {
                cfs.upload_local_file(&entry.path(), &child_remote, None)
                    .await
                    .map_err(|e| e.to_string())?;
                files += 1;
            }
        }
    }
    Ok((files, dirs))
}

async fn container_download_dir_impl(
    cfs: &crate::container_fs::ContainerFs,
    remote_dir: &str,
    local_parent: &str,
) -> Result<(usize, usize), String> {
    validate_local_path(local_parent)?;
    let base = safe_download_root_name(remote_dir)?;
    let local_root = std::path::PathBuf::from(local_parent).join(&base);
    tokio::fs::create_dir_all(&local_root)
        .await
        .map_err(|e| format!("创建本地目录失败: {e}"))?;

    let mut stack: Vec<(String, std::path::PathBuf, usize)> =
        vec![(remote_dir.to_string(), local_root, 0)];
    let mut files = 0usize;
    let mut dirs = 1usize;
    let mut skipped: Vec<(String, String)> = Vec::new();
    const MAX_DEPTH: usize = 64;

    while let Some((cur_remote, cur_local, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(format!("远端目录层级超过 {MAX_DEPTH} 层，已中止"));
        }
        let entries = cfs
            .readdir(&cur_remote)
            .await
            .map_err(|e| e.to_string())?;
        for entry in entries {
            let entry_name = match crate::transfers::safe_local_entry_name(&entry.name) {
                Ok(name) => name,
                Err(reason) => {
                    skipped.push((entry.name.clone(), reason));
                    continue;
                }
            };
            let child_remote = if cur_remote.ends_with('/') {
                format!("{}{}", cur_remote, entry_name)
            } else {
                format!("{}/{}", cur_remote, entry_name)
            };
            let child_local = cur_local.join(entry_name);
            if entry.is_dir {
                tokio::fs::create_dir_all(&child_local)
                    .await
                    .map_err(|e| format!("创建本地子目录失败: {e}"))?;
                dirs += 1;
                stack.push((child_remote, child_local, depth + 1));
            } else {
                cfs.download_remote_file(&child_remote, &child_local, None)
                    .await
                    .map_err(|e| e.to_string())?;
                files += 1;
            }
        }
    }
    reject_skipped_download_entries(&skipped)?;
    Ok((files, dirs))
}

async fn container_upload_transfer(
    state: &AppState,
    id: jsh_core::TransferId,
    sid: jsh_core::SessionId,
    local: &std::path::Path,
    remote: &str,
) -> Result<(), String> {
    let registry = state.runtime.transfers();
    registry.begin_existing(id);
    let Some(cfs) = state.runtime.container_fs(sid) else {
        let msg = "容器文件通道不可用（会话已关闭或容器不支持）".to_string();
        registry.fail(id, msg.clone());
        return Err(msg);
    };
    let total = tokio::fs::metadata(local)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let abort = registry.abort_handle(id);
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        registry.finish_aborted(id);
        return Err("传输已暂停或取消".into());
    }
    let mut hook = |done: u64| -> bool {
        if abort.as_ref().is_some_and(|a| a.is_aborted()) {
            return false;
        }
        registry.progress(id, done, total);
        true
    };
    let result = cfs
        .upload_local_file(local, remote, Some(&mut hook))
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
    match result {
        Ok(()) => {
            registry.complete(id);
            Ok(())
        }
        Err(e) => {
            if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                registry.finish_aborted(id);
                return Err(e);
            }
            let still_active = registry
                .get(id)
                .map(|r| matches!(r.state.as_str(), "running" | "queued"))
                .unwrap_or(false);
            if still_active {
                registry.fail(id, e.clone());
            }
            Err(e)
        }
    }
}

async fn container_download_transfer(
    state: &AppState,
    id: jsh_core::TransferId,
    sid: jsh_core::SessionId,
    remote: &str,
    local: &std::path::Path,
) -> Result<(), String> {
    let registry = state.runtime.transfers();
    registry.begin_existing(id);
    let Some(cfs) = state.runtime.container_fs(sid) else {
        let msg = "容器文件通道不可用（会话已关闭或容器不支持）".to_string();
        registry.fail(id, msg.clone());
        return Err(msg);
    };
    let meta = match cfs.stat(remote).await {
        Ok(m) => m,
        Err(e) => {
            let msg = e.to_string();
            registry.fail(id, msg.clone());
            return Err(msg);
        }
    };
    if meta.is_dir {
        let msg = "该路径是目录，请使用“下载目录”".to_string();
        registry.fail(id, msg.clone());
        return Err(msg);
    }
    let total = meta.size;
    let abort = registry.abort_handle(id);
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        registry.finish_aborted(id);
        return Err("传输已暂停或取消".into());
    }
    let mut hook = |done: u64| -> bool {
        if abort.as_ref().is_some_and(|a| a.is_aborted()) {
            return false;
        }
        registry.progress(id, done, total);
        true
    };
    let result = cfs
        .download_remote_file(remote, local, Some(&mut hook))
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
    match result {
        Ok(()) => {
            registry.complete(id);
            Ok(())
        }
        Err(e) => {
            if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                registry.finish_aborted(id);
                return Err(e);
            }
            let still_active = registry
                .get(id)
                .map(|r| matches!(r.state.as_str(), "running" | "queued"))
                .unwrap_or(false);
            if still_active {
                registry.fail(id, e.clone());
            }
            Err(e)
        }
    }
}

async fn container_upload_compressed(
    state: &AppState,
    cfs: &crate::container_fs::ContainerFs,
    sid: jsh_core::SessionId,
    local_path: &str,
    remote_dir: &str,
) -> Result<String, String> {
    let name = std::path::Path::new(local_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload")
        .to_string();
    let suffix = unique_transfer_suffix();
    let archive_path = new_transfer_archive_path("jsh_up")?;
    let archive = archive_path.to_string_lossy().to_string();
    let size = match jsh_sftp::pack_targz(local_path, &archive) {
        Ok(size) => size,
        Err(e) => {
            let _ = std::fs::remove_file(&archive_path);
            return Err(e.to_string());
        }
    };

    let trimmed_target = remote_dir.trim_end_matches('/');
    let target = if trimmed_target.is_empty() {
        "/"
    } else {
        trimmed_target
    };
    if target != "/" {
        if let Err(e) = cfs.mkdir(target).await {
            let _ = std::fs::remove_file(&archive_path);
            return Err(format!("创建容器目标目录 {target} 失败: {e}"));
        }
    }
    let remote_archive = join_remote_child(
        target,
        &format!(".jsh_up_{}_{}.tar.gz", name, suffix),
    );
    state
        .audit
        .log_transfer(sid, "UPLOAD(tar.gz)", local_path, &remote_archive);
    if let Err(e) = cfs
        .upload_local_file(&archive_path, &remote_archive, None)
        .await
    {
        let _ = std::fs::remove_file(&archive_path);
        return Err(format!("上传容器归档失败: {e}"));
    }
    let extract = format!(
        "tar -xzf {} -C {}",
        sh_quote_posix(&remote_archive),
        sh_quote_posix(target)
    );
    let extract_res = cfs
        .exec_script(&extract, std::time::Duration::from_secs(300))
        .await;
    let _ = cfs
        .exec_script(
            &format!("rm -f {}", sh_quote_posix(&remote_archive)),
            std::time::Duration::from_secs(30),
        )
        .await;
    let _ = std::fs::remove_file(&archive_path);
    extract_res.map_err(|e| format!("容器内解压失败: {e}"))?;
    Ok(format!(
        "压缩上传完成：{name} → {target}（{size} 字节归档）"
    ))
}

async fn container_download_compressed(
    state: &AppState,
    cfs: &crate::container_fs::ContainerFs,
    sid: jsh_core::SessionId,
    remote_path: &str,
    local_dir: &str,
) -> Result<String, String> {
    let parent = match remote_path.rsplit_once('/') {
        Some(("", _)) => "/",
        Some((p, _)) => p,
        None => ".",
    };
    let base = remote_path.rsplit('/').next().unwrap_or("");
    validate_tar_download_base(base)?;
    let suffix = unique_transfer_suffix();
    let remote_archive =
        join_remote_child(parent, &format!(".jsh_dl_{}_{}.tar.gz", base, suffix));
    let pack = format!(
        "tar -czf {} -C {} -- {}",
        sh_quote_posix(&remote_archive),
        sh_quote_posix(parent),
        sh_quote_posix(base)
    );
    if let Err(e) = cfs
        .exec_script(&pack, std::time::Duration::from_secs(300))
        .await
    {
        let _ = cfs
            .exec_script(
                &format!("rm -f {}", sh_quote_posix(&remote_archive)),
                std::time::Duration::from_secs(30),
            )
            .await;
        return Err(format!("容器内打包失败: {e}"));
    }
    let meta = match cfs.stat(&remote_archive).await {
        Ok(m) => m,
        Err(e) => {
            let _ = cfs
                .exec_script(
                    &format!("rm -f {}", sh_quote_posix(&remote_archive)),
                    std::time::Duration::from_secs(30),
                )
                .await;
            return Err(e.to_string());
        }
    };
    let archive_path = new_transfer_archive_path("jsh_dl")?;
    let archive = archive_path.to_string_lossy().to_string();
    state
        .audit
        .log_transfer(sid, "DOWNLOAD(tar.gz)", &archive, remote_path);
    let downloaded = cfs
        .download_remote_file(&remote_archive, &archive_path, None)
        .await;
    let _ = cfs
        .exec_script(
            &format!("rm -f {}", sh_quote_posix(&remote_archive)),
            std::time::Duration::from_secs(30),
        )
        .await;
    if let Err(e) = downloaded {
        let _ = std::fs::remove_file(&archive_path);
        return Err(format!("从容器下载归档失败: {e}"));
    }
    let count = match jsh_sftp::unpack_targz(&archive, local_dir) {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&archive_path);
            return Err(e.to_string());
        }
    };
    let _ = std::fs::remove_file(&archive_path);
    Ok(format!(
        "压缩下载完成：{base} → {local_dir}（{count} 个条目，归档 {size} 字节）",
        size = meta.size
    ))
}

// ─── 压缩传输（tar.gz）───────────────────────────────────────────────────

/// 等待传输任务进入终态。调用方必须在发送 StartTransfer **之前**订阅总线，
/// 否则可能错过已完成事件而一直等到超时。
pub(crate) async fn wait_transfer_terminal(
    rx: &mut tokio::sync::broadcast::Receiver<Event>,
    task_id: jsh_core::TransferId,
    dur: std::time::Duration,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + dur;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err("传输等待完成超时".into());
        }
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Ok(Event::TransferEvent {
                task_id: id, state, ..
            })) if id == task_id => match state.as_str() {
                "completed" => return Ok(()),
                "failed" => return Err("传输失败".into()),
                "cancelled" => return Err("传输已取消".into()),
                // 暂停不是终态，但等待方不能无限等：交给用户恢复或取消后重试。
                "paused" => return Err("传输已暂停".into()),
                _ => {}
            },
            Ok(Ok(_)) => {}
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(_)) => return Err("事件总线已关闭".into()),
            Err(_) => return Err("传输等待完成超时".into()),
        }
    }
}

/// 压缩上传：本地打包为 .tar.gz → 分块上传到远端 → 远端 tar 解压到目标目录。
pub async fn upload_compressed(
    state: &AppState,
    sid: String,
    local_path: String,
    remote_dir: String,
) -> Result<String, String> {
    upload_compressed_impl(&state, &sid, &local_path, &remote_dir).await
}

/// 无 UI 可调用的压缩上传实现（MCP 服务端复用）。
pub async fn upload_compressed_impl(
    state: &AppState,
    sid: &str,
    local_path: &str,
    remote_dir: &str,
) -> Result<String, String> {
    let sid_num = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if let Some(cfs) = state.runtime.container_fs(sid_num) {
        return container_upload_compressed(state, &cfs, sid_num, local_path, remote_dir).await;
    }
    let name = std::path::Path::new(&local_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload")
        .to_string();
    let suffix = unique_transfer_suffix();
    let archive_path = new_transfer_archive_path("jsh_up")?;
    let archive = archive_path.to_string_lossy().to_string();
    let size = match jsh_sftp::pack_targz(local_path, &archive) {
        Ok(size) => size,
        Err(e) => {
            let _ = std::fs::remove_file(&archive_path);
            return Err(e.to_string());
        }
    };

    // 根目录 "/" 去掉尾斜杠会变成空串，tar -C "" 直接失败：显式还原为 "/"。
    let trimmed_target = remote_dir.trim_end_matches('/');
    let target = if trimmed_target.is_empty() && remote_dir.starts_with('/') {
        "/"
    } else {
        trimmed_target
    };
    // 目标目录不存在时自动递归创建，避免 SFTP 上传归档阶段只返回笼统的「传输失败」。
    if !target.is_empty() && target != "/" {
        let (mk_code, mk_out) = state
            .runtime
            .exec_remote_argv(sid_num, &["mkdir", "-p", "--", target])
            .await
            .map_err(|e| {
                let _ = std::fs::remove_file(&archive_path);
                format!("创建远端目标目录 {target} 失败: {e}")
            })?;
        if mk_code != 0 {
            let _ = std::fs::remove_file(&archive_path);
            return Err(format!(
                "创建远端目标目录 {target} 失败（退出码 {mk_code}）: {}",
                mk_out.trim()
            ));
        }
    }

    // 远端归档也带唯一后缀：并发同名上传不会互相覆盖，也不会读到上次残留的旧包。
    let remote = join_remote_child(remote_dir, &format!("{name}_{suffix}.tar.gz"));
    state
        .audit
        .log_transfer(sid_num, "UPLOAD(tar.gz)", local_path, &remote);
    let task = state
        .runtime
        .prepare_transfer(
            sid_num,
            jsh_core::TransferDirection::Upload,
            remote.clone(),
            archive_path.clone(),
        )
        .await
        .map_err(|e| {
            let _ = std::fs::remove_file(&archive_path);
            e.to_string()
        })?;
    // 必须在投递任务前登记并订阅：完成判定以 TransferEvent 终态为准。
    let transfer_id = task.id;
    let mut transfer_rx = match register_and_start_sftp_task(state, task) {
        Ok(rx) => rx,
        Err(e) => {
            let _ = state
                .runtime
                .exec_remote_argv(sid_num, &["rm", "-f", remote.as_str()])
                .await;
            let _ = std::fs::remove_file(&archive_path);
            return Err(e);
        }
    };
    if let Err(e) = wait_transfer_terminal(
        &mut transfer_rx,
        transfer_id,
        std::time::Duration::from_secs(300),
    )
    .await
    {
        let _ = state
            .runtime
            .exec_remote_argv(sid_num, &["rm", "-f", remote.as_str()])
            .await;
        let _ = std::fs::remove_file(&archive_path);
        return Err(e);
    }
    let (code, output) = match state
        .runtime
        .exec_remote_argv(sid_num, &["tar", "-xzf", &remote, "-C", target])
        .await
    {
        Ok(v) => v,
        Err(e) => {
            let _ = state
                .runtime
                .exec_remote_argv(sid_num, &["rm", "-f", remote.as_str()])
                .await;
            let _ = std::fs::remove_file(&archive_path);
            return Err(e.to_string());
        }
    };
    let _ = state
        .runtime
        .exec_remote_argv(sid_num, &["rm", "-f", &remote])
        .await;
    let _ = std::fs::remove_file(&archive_path);
    if code != 0 {
        return Err(format!("远端解压失败: {output}"));
    }
    Ok(format!(
        "压缩上传完成：{name} → {target}（{size} 字节归档）"
    ))
}

/// 压缩下载：远端 tar 打包 → 分块下载 → 本地解压到指定目录。
pub async fn download_compressed(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_dir: String,
) -> Result<String, String> {
    download_compressed_impl(&state, &sid, &remote_path, &local_dir).await
}

/// 无 UI 可调用的压缩下载实现（MCP 服务端复用）。
pub async fn download_compressed_impl(
    state: &AppState,
    sid: &str,
    remote_path: &str,
    local_dir: &str,
) -> Result<String, String> {
    let sid_num = sid
        .parse::<u64>()
        .map(jsh_core::SessionId)
        .map_err(|_| "无效会话")?;
    if let Some(cfs) = state.runtime.container_fs(sid_num) {
        return container_download_compressed(state, &cfs, sid_num, remote_path, local_dir).await;
    }
    // 绝对顶层路径（/foo）的父目录是空串，但 tar -C "" 会失败：还原为根目录。
    let parent = match remote_path.rsplit_once('/') {
        Some(("", _)) => "/",
        Some((p, _)) => p,
        None => ".",
    };
    let base = remote_path.rsplit('/').next().unwrap_or("");
    validate_tar_download_base(base)?;
    // 唯一后缀（时间戳 + pid + 自增序号）：并发下载同名目录不会互相覆盖；
    // 残留的旧归档也不会被下一次调用误判为"已完成"并解出旧内容。
    let suffix = unique_transfer_suffix();
    let remote_archive = join_remote_child(parent, &format!(".jsh_dl_{}_{}.tar.gz", base, suffix));
    // 必须用 -C <parent> -- <base>，否则 tar 会把 parent 整个目录（含无关文件）打进去；
    // `--` 终止选项解析，避免以 `-` 开头的名字被当作 tar 选项。
    let (code, output) = state
        .runtime
        .exec_remote_argv(
            sid_num,
            &["tar", "-czf", &remote_archive, "-C", parent, "--", base],
        )
        .await
        .map_err(|e| e.to_string())?;
    if code != 0 {
        let _ = state
            .runtime
            .exec_remote_argv(sid_num, &["rm", "-f", remote_archive.as_str()])
            .await;
        return Err(format!("远端打包失败: {output}"));
    }
    let Some(sftp) = state.runtime.ensure_sftp(sid_num).await else {
        let _ = state
            .runtime
            .exec_remote_argv(sid_num, &["rm", "-f", remote_archive.as_str()])
            .await;
        return Err("无 SFTP 会话".into());
    };
    let meta = match sftp.stat(&remote_archive).await {
        Ok(m) => m,
        Err(e) => {
            let _ = state
                .runtime
                .exec_remote_argv(sid_num, &["rm", "-f", remote_archive.as_str()])
                .await;
            return Err(e.to_string());
        }
    };
    let archive_path = new_transfer_archive_path("jsh_dl")?;
    let archive = archive_path.to_string_lossy().to_string();
    state
        .audit
        .log_transfer(sid_num, "DOWNLOAD(tar.gz)", &archive, remote_path);
    let task = match state
        .runtime
        .prepare_transfer(
            sid_num,
            jsh_core::TransferDirection::Download,
            remote_archive.clone(),
            archive_path.clone(),
        )
        .await
    {
        Ok(task) => task,
        Err(e) => {
            let _ = state
                .runtime
                .exec_remote_argv(sid_num, &["rm", "-f", remote_archive.as_str()])
                .await;
            let _ = std::fs::remove_file(&archive_path);
            return Err(e.to_string());
        }
    };
    // 先登记并订阅再投递，确保拿到终态事件；不再依赖本地文件大小做完成判定。
    let transfer_id = task.id;
    let mut transfer_rx = match register_and_start_sftp_task(state, task) {
        Ok(rx) => rx,
        Err(e) => {
            let _ = state
                .runtime
                .exec_remote_argv(sid_num, &["rm", "-f", remote_archive.as_str()])
                .await;
            let _ = std::fs::remove_file(&archive_path);
            return Err(e);
        }
    };
    if let Err(e) = wait_transfer_terminal(
        &mut transfer_rx,
        transfer_id,
        std::time::Duration::from_secs(300),
    )
    .await
    {
        let _ = state
            .runtime
            .exec_remote_argv(sid_num, &["rm", "-f", remote_archive.as_str()])
            .await;
        let _ = std::fs::remove_file(&archive_path);
        return Err(e);
    }
    let _ = state
        .runtime
        .exec_remote_argv(sid_num, &["rm", "-f", &remote_archive])
        .await;
    let count = match jsh_sftp::unpack_targz(&archive, local_dir) {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&archive_path);
            return Err(e.to_string());
        }
    };
    let _ = std::fs::remove_file(&archive_path);
    Ok(format!(
        "压缩下载完成：{base} → {local_dir}（{count} 个条目，归档 {size} 字节）",
        size = meta.size
    ))
}

// ─── MCP ────────────────────────────────────────────────────────────────

pub async fn mcp_connect(state: &AppState, id: String) -> Result<String, String> {
    let loaded = AppSettings::load(state.store.as_deref());
    if loaded.has_locked_secret_placeholders() {
        return Err(
            "凭证保险库已锁定，无法读取 MCP 服务器密钥（env）；请先解锁凭证保险库后重试".into(),
        );
    }
    let cfg = loaded
        .without_locked_placeholders()
        .mcp_servers
        .into_iter()
        .find(|s| s.id == id)
        .ok_or("MCP 服务器配置不存在")?;
    state
        .runtime
        .mcp
        .connect(&id, &cfg)
        .await
        .map_err(|e| e.to_string())
}

pub async fn mcp_disconnect(state: &AppState, id: String) -> Result<(), String> {
    state
        .runtime
        .mcp
        .disconnect(&id)
        .await
        .map_err(|e| e.to_string())
}

pub async fn mcp_list_tools(
    state: &AppState,
    id: String,
) -> Result<Vec<jsh_mcp::client::ToolInfo>, String> {
    state
        .runtime
        .mcp
        .list_tools(&id)
        .await
        .map_err(|e| e.to_string())
}

pub async fn mcp_status(state: &AppState) -> Result<Vec<serde_json::Value>, String> {
    Ok(state
        .runtime
        .mcp
        .status()
        .await
        .into_iter()
        .map(|(id, info)| serde_json::json!({ "id": id, "serverInfo": info }))
        .collect())
}

/// 工具风险标签（供原生确认框文案使用）。
pub fn mcp_tool_risk_label(tool: &str) -> String {
    format!("{:?}", jsh_mcp::infer_tool_risk(tool))
}

/// 手动调用已连接 MCP 服务器的工具（两道闸门与旧版 Tauri 一致）：
/// ① 服务器配置的 scope（主机/工具/风险上限）；② ToolPolicy 决策。
/// `confirmed=false` 且策略要求确认时返回 `decision="RequiresConfirmation"` 且不执行；
/// UI 弹确认框后以 `confirmed=true` 再调用：仅本次调用一次性放行，不持久化授权，
/// 不会让 AI 自动模式随后无确认复用该写/危险工具。
pub async fn mcp_call_tool(
    state: &AppState,
    server: String,
    tool: String,
    args: serde_json::Value,
    confirmed: bool,
) -> Result<crate::runtime::McpToolCallOutcome, String> {
    validate_mcp_name(&server, "server")?;
    validate_mcp_name(&tool, "tool")?;
    if !args.is_object() {
        return Err("args 必须是 JSON 对象".into());
    }
    let host = scope_target_host(state, &tool, &args);
    let risk = jsh_mcp::infer_tool_risk(&tool);
    if !state.runtime.mcp.scope_permits(&server, &host, &tool, risk) {
        state.runtime.mcp.record_manual_denial(
            &server,
            &tool,
            jsh_mcp::AuthDecision::Denied,
            &format!("scope 拒绝（主机 {host:?}，风险 {risk:?}）"),
        );
        return Err(format!(
            "MCP 工具调用被 AI 访问策略阻止：服务器 {server}、工具 {tool}（风险 {risk:?}）、当前主机 {host:?} 不在该服务器的 scope 允许范围内"
        ));
    }
    if state.runtime.mcp.decision(&server, &tool) != jsh_mcp::AuthDecision::Allowed {
        if !confirmed {
            state.runtime.mcp.record_manual_denial(
                &server,
                &tool,
                jsh_mcp::AuthDecision::RequiresConfirmation,
                &format!("等待用户确认（风险 {risk:?}），未执行"),
            );
            return Ok(crate::runtime::McpToolCallOutcome {
                server,
                tool,
                decision: "RequiresConfirmation".into(),
                output: String::new(),
            });
        }
        return state
            .runtime
            .mcp
            .call_tool_manual(&server, &tool, args, true)
            .await
            .map_err(|e| e.to_string());
    }
    state
        .runtime
        .mcp
        .call_tool_manual(&server, &tool, args, false)
        .await
        .map_err(|e| e.to_string())
}

/// MCP 名称类参数校验：非空、拒绝 CRLF 与 NUL（防止注入 MCP 控制消息）。
fn validate_mcp_name(value: &str, label: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label}不能为空"));
    }
    if value.contains('\r') || value.contains('\n') || value.as_bytes().contains(&0) {
        return Err(format!("{label}不能包含换行符或 NUL 字节"));
    }
    Ok(())
}

/// 当前活动会话的目标主机（供 MCP scope / AI 策略判定）；无会话时为空串。
fn active_session_host(state: &AppState) -> String {
    let sid = *state.active_sid.lock().unwrap();
    let Some(sid) = sid else {
        return String::new();
    };
    session_host(state, sid).unwrap_or_default()
}

/// 指定会话的目标主机；会话不存在或没有 profile 时返回 None。
fn session_host(state: &AppState, sid: jsh_core::SessionId) -> Option<String> {
    let info = state
        .runtime
        .sessions_snapshot()
        .into_iter()
        .find(|s| s.id == sid)?;
    state
        .store
        .as_ref()
        .and_then(|s| s.profile(info.profile_id))
        .map(|p| p.host)
}

/// MCP scope 判定用的目标主机：优先工具参数里显式指定的会话 / 连接，
/// 否则回退当前活动会话。
///
/// 不能只看活动会话：工具完全可能带 `sid` 作用于另一台主机，
/// 那样 allowed_hosts 白名单会被绕过。解析不出来的目标返回空串
/// （配置了 allowed_hosts 时即拒绝，fail-closed）。
fn scope_target_host(state: &AppState, tool: &str, args: &serde_json::Value) -> String {
    // connect_profile 作用的对象还没有会话：按要连接的 profile 判定。
    if tool == "connect_profile" {
        if let Some(pid) = args
            .get("id")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| s.parse::<u64>().ok())
        {
            return state
                .store
                .as_ref()
                .and_then(|st| st.profile(jsh_core::ProfileId(pid)))
                .map(|p| p.host)
                .unwrap_or_default();
        }
    }
    let explicit = ["sid", "sessionId", "session"]
        .iter()
        .find_map(|k| args.get(*k).and_then(serde_json::Value::as_str))
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(jsh_core::SessionId);
    match explicit {
        Some(sid) => session_host(state, sid).unwrap_or_default(),
        None => active_session_host(state),
    }
}

// ── 凭证保险库（keyring 不可用时的主口令加密兜底）──

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultStatusDto {
    /// keyring：系统密钥环；vault：主口令保险库；unavailable：两种后端都不可用。
    pub mode: String,
    pub initialized: bool,
    /// 语义为"凭证引擎就绪"：内存 DK 已加载，或本地 vault.key 有效、可按需解密。
    /// 不代表曾用主口令解锁；日常连接与增删改不依赖此字段。
    pub unlocked: bool,
}

fn require_vault(state: &AppState) -> Result<Arc<jsh_store::Vault>, String> {
    state
        .vault
        .clone()
        .ok_or_else(|| "当前使用系统密钥环，未启用主口令保险库".to_string())
}

/// 把 DK 持久化到程序数据目录的 `vault.key`：凭证读写时按需懒加载，只有首次设置/改口令/
/// 导出才需要主口令。不再写 OS keyring（其中可能残留与数据库不匹配的旧 DK）。
/// `no_vault_auto_unlock`（选项或 `JSH_VAULT_NO_AUTOUNLOCK`）启用时绝不写回密钥文件。
fn persist_auto_unlock(state: &AppState, vault: &Arc<jsh_store::Vault>) {
    if state.no_vault_auto_unlock {
        // 禁用自动解锁时顺手清除任何残留密钥，避免外部/旧版本遗留文件被后续进程利用。
        clear_local_auto_unlock(state);
        return;
    }
    if let Ok(key) = vault.export_key() {
        if let Err(e) = jsh_store::local_key::save_dk(&state.data_dir, &key) {
            tracing::warn!("保存本地自动解锁密钥失败: {e}");
        }
    }
}

/// 确保数据目录中不再残留可自动解锁的 `vault.key`（锁定/重置/禁用自动解锁时调用）。
fn clear_local_auto_unlock(state: &AppState) {
    if let Err(e) = jsh_store::local_key::clear_dk(&state.data_dir) {
        tracing::warn!("清除本地自动解锁密钥失败: {e}");
    }
}

/// 把设置应用到审计 / AI / 图形运行时（调用方负责传入已剥离锁定占位符的设置）。
fn apply_settings_to_runtime(state: &AppState, settings: &AppSettings) {
    state.audit.configure(&settings.logging);
    state.audit.configure_cleanup(&settings.cleanup);
    state.runtime.reload_ai(&settings.ai);
    state.runtime.reload_graphics(&settings.graphics);
}

/// 确保默认 Local Shell profile 的凭证存在（首次启动时若保险库未初始化/锁定，
/// 当时的凭证写入会失败；初始化/解锁后据此补建空密码凭证）。
pub(crate) fn ensure_local_shell_credential(state: &AppState) -> Result<(), String> {
    let Some(store) = state.store.as_ref() else {
        return Ok(());
    };
    let profiles = store.profiles();
    let Some(profile) = profiles
        .iter()
        .find(|p| {
            p.protocol == Protocol::Local
                && !p.options.extra.contains_key("serial_port")
                && (p.credential_ref.as_str() == "jokershell:local" || p.name == "Local Shell")
        })
        .or_else(|| {
            profiles.iter().find(|p| {
                p.protocol == Protocol::Local && !p.options.extra.contains_key("serial_port")
            })
        })
    else {
        return Ok(());
    };
    match store.lookup_credential(&profile.credential_ref) {
        jsh_store::CredentialLookup::Found(_) => Ok(()),
        jsh_store::CredentialLookup::Locked => {
            Err("凭证保险库仍处于锁定状态，无法修复本地终端默认凭证".into())
        }
        jsh_store::CredentialLookup::Missing
        | jsh_store::CredentialLookup::Unavailable(_) => store
            .put_credential(
                &profile.credential_ref,
                &Credential {
                    username: "local".into(),
                    secret: Secret::Password(String::new()),
                },
            )
            .map(|_| ())
            .map_err(|e| format!("修复本地终端默认凭证失败: {e}")),
    }
}

/// 初始化/解锁后把老版本留在系统 keyring 的凭证复制进保险库。
fn migrate_after_unlock(state: &AppState, vault: &Arc<jsh_store::Vault>) {
    if let Some(s) = &state.store {
        crate::migrate_keyring_credentials_to_vault(s, vault);
        // 凭证引擎就绪后才能写凭证，明文代理密码迁移必须等此时再补跑。
        crate::migrate_plaintext_proxy_passwords(s);
        // 旧版本明文存放在设置 JSON 里的 AI key / MCP env 密钥迁移进凭证后端。
        if let Err(e) = crate::settings::migrate_legacy_settings_secrets(s) {
            tracing::warn!("迁移旧设置明文密钥失败: {e}");
        }
    }
}

/// 解锁/初始化后刷新运行期设置（AI/MCP/审计/图形）并修复首次启动遗留的默认凭证。
/// 命令层是同步 API，异步 MCP HTTP 协调与 MCP 重连放到后台任务执行。
fn refresh_runtime_settings_after_unlock(state: &AppState) {
    let settings = AppSettings::load(state.store.as_deref()).without_locked_placeholders();
    apply_settings_to_runtime(state, &settings);
    if let Err(e) = ensure_local_shell_credential(state) {
        tracing::warn!("{e}");
    }
    let runtime = state.runtime.clone();
    let servers = settings.mcp_servers.clone();
    let state_for_task = Arc::new((*state).clone());
    let settings_for_http = settings.clone();
    let task = async move {
        if let Err(e) = state_for_task
            .mcp_http
            .reconcile(state_for_task.clone(), &settings_for_http)
            .await
        {
            tracing::warn!("解锁后刷新内置 MCP HTTP 服务失败: {e}");
            publish_mcp_http_error(&state_for_task, &e);
        }
        // 解锁后旧 MCP 连接可能是在锁定/空密钥状态下未建立或配置不完整：全部断开后按最新配置重建。
        for (id, _) in runtime.mcp.status().await {
            let _ = runtime.mcp.disconnect(&id).await;
        }
        runtime.mcp_autostart(&servers).await;
    };
    spawn_background_task(task);
}

/// 锁定/重置保险库后清除运行期内存中的密钥态：重新加载已脱敏设置、停止持有
/// 内存 Token 的 MCP HTTP 监听并断开 MCP 子进程连接（解锁后刷新流程会重新应用）。
fn clear_secrets_from_runtime_on_lock(state: &AppState) {
    let settings = AppSettings::load(state.store.as_deref()).without_locked_placeholders();
    apply_settings_to_runtime(state, &settings);
    state.mcp_http.stop_listener();
    let runtime = state.runtime.clone();
    spawn_background_task(async move {
        for (id, _) in runtime.mcp.status().await {
            let _ = runtime.mcp.disconnect(&id).await;
        }
    });
}

pub fn vault_status(state: &AppState) -> VaultStatusDto {
    match &state.vault {
        Some(v) => VaultStatusDto {
            mode: "vault".into(),
            initialized: v.is_initialized(),
            // 引擎就绪即可；日常可用性不再由"是否已用主口令解锁"决定。
            unlocked: v.is_ready(),
        },
        None => VaultStatusDto {
            mode: if jsh_store::KeyringCredentialStore::available() {
                "keyring".into()
            } else {
                "unavailable".into()
            },
            initialized: false,
            unlocked: false,
        },
    }
}

pub fn vault_initialize(state: &AppState, passphrase: String) -> Result<(), String> {
    let vault = require_vault(&state)?;
    vault.initialize(&passphrase).map_err(|e| e.to_string())?;
    persist_auto_unlock(&state, &vault);
    migrate_after_unlock(&state, &vault);
    refresh_runtime_settings_after_unlock(state);
    Ok(())
}

pub fn vault_unlock(state: &AppState, passphrase: String) -> Result<(), String> {
    let vault = require_vault(&state)?;
    vault.unlock(&passphrase).map_err(|e| e.to_string())?;
    persist_auto_unlock(&state, &vault);
    migrate_after_unlock(&state, &vault);
    refresh_runtime_settings_after_unlock(state);
    Ok(())
}

pub fn vault_lock(state: &AppState) -> Result<(), String> {
    let vault = require_vault(&state)?;
    let result = vault
        .lock()
        .map_err(|e| format!("锁定凭证保险库失败: {e}"));
    // Vault 未配置 dk_file（no_auto_unlock 启动）时 lock 不会删文件，这里始终兜底清理。
    clear_local_auto_unlock(state);
    result?;
    clear_secrets_from_runtime_on_lock(state);
    Ok(())
}

/// 重置（或忘记密码后清空）凭证保险库：
/// - 默认仅删除主口令与已存储的账户密码/私钥等加密凭据，保留全部连接记录；
/// - 当 `delete_profiles` 为 true 时，同时删除全部已保存的连接记录。
pub fn vault_reset(state: &AppState, delete_profiles: bool) -> Result<(), String> {
    let vault = require_vault(&state)?;
    let reset_result = vault
        .reset()
        .map_err(|e| format!("重置凭证保险库失败: {e}"));
    // 同上：无论 Vault 实例是否持有 dk_file，都不留下可自动解锁的 vault.key。
    clear_local_auto_unlock(state);
    reset_result?;
    if delete_profiles {
        if let Some(store) = &state.store {
            let ids: Vec<jsh_core::ProfileId> = store.profiles().into_iter().map(|p| p.id).collect();
            for id in ids {
                let _ = store.delete_profile(id);
            }
        }
    }
    clear_secrets_from_runtime_on_lock(state);
    Ok(())
}

pub fn vault_change_passphrase(
    state: &AppState,
    old_passphrase: String,
    new_passphrase: String,
) -> Result<(), String> {
    let vault = require_vault(&state)?;
    // 先单独校验原口令，给出明确错误；change_passphrase 内部也会再次校验。
    vault
        .verify_passphrase(&old_passphrase)
        .map_err(|_| "原主口令不正确".to_string())?;
    vault
        .change_passphrase(&old_passphrase, &new_passphrase)
        .map_err(|e| e.to_string())?;
    persist_auto_unlock(&state, &vault);
    Ok(())
}

fn vault_export_impl(vault: &jsh_store::Vault, passphrase: &str) -> Result<String, String> {
    // 用主口令临时解出 DK 读取全部凭证：保险库锁定且无 vault.key 时也能导出，
    // 且不改变全局锁定状态。
    let creds = vault
        .export_all_with_passphrase(passphrase)
        .map_err(|_| "主口令不正确，无法导出凭证".to_string())?;
    let mut items = Vec::with_capacity(creds.len());
    for (r, c) in creds {
        items.push(serde_json::json!({
            "ref": r.as_str(),
            "username": c.username,
            "secret": c.secret,
        }));
    }
    let plaintext = serde_json::to_string_pretty(&serde_json::json!({
        "version": 1,
        "exportedAt": chrono::Utc::now().to_rfc3339(),
        "credentials": items,
    }))
    .map_err(|e| e.to_string())?;
    // 导出文件必须用主口令加密，绝不让明文凭证落盘。
    jsh_store::encrypt_export_json(passphrase, &plaintext)
        .map_err(|e| format!("加密导出凭证失败: {e}"))
}

/// 导出凭证：必须重新输入主口令验证，返回 JSON（前端选择路径保存）。
pub fn vault_export(state: &AppState, passphrase: String) -> Result<String, String> {
    let vault = require_vault(&state)?;
    vault_export_impl(&vault, &passphrase)
}

// ─── 会话导入 / 导出（不含明文凭证）──────────────────────────────────────

/// 导出用的单条连接：完整 profile 元信息 + 主凭证用户名。
/// 用户名不是秘密；密码/私钥/NT hash 一律不导出，只保留 credential_ref。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportedProfile {
    #[serde(flatten)]
    profile: jsh_core::ConnectionProfile,
    /// 主凭证中的用户名（从凭证后端读取）。
    username: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfilesExport {
    version: u32,
    exported_at: String,
    profiles: Vec<ExportedProfile>,
}

/// 清掉可能残留的明文代理密码/跳板机内联秘密；只保留凭证引用形态。
fn exportable_profile(mut p: jsh_core::ConnectionProfile) -> jsh_core::ConnectionProfile {
    if let Some(proxy) = p.options.proxy.as_mut() {
        if let Some(pw) = proxy.password.as_deref() {
            if !pw.starts_with(jsh_core::PROXY_PASSWORD_REF_PREFIX) {
                proxy.password = None;
            }
        }
    }
    for jh in &mut p.options.jump_hosts {
        // 跳板内联密码/私钥绝不能进导出 JSON；降级为 Agent，要求重新填写凭证。
        if matches!(
            jh.auth,
            jsh_core::JumpAuth::Password(_) | jsh_core::JumpAuth::PrivateKey { .. }
        ) {
            jh.auth = jsh_core::JumpAuth::Agent;
        }
        if let Some(px) = jh.proxy.as_mut() {
            if let Some(pw) = px.password.as_deref() {
                if !pw.starts_with(jsh_core::PROXY_PASSWORD_REF_PREFIX) {
                    px.password = None;
                }
            }
        }
    }
    p
}

/// 导入前校验 profile 文本字段：拒绝控制字符、超长与空名称。
fn validate_imported_profile(item: &ExportedProfile) -> Result<(), String> {
    let p = &item.profile;
    validate_profile_field(
        "导入连接名称",
        p.name.trim(),
        PROFILE_NAME_MAX_CHARS,
        false,
    )?;
    validate_profile_field(
        "导入连接主机地址",
        p.host.trim(),
        PROFILE_HOST_MAX_CHARS,
        true,
    )?;
    validate_profile_field(
        "导入连接域名",
        p.options.domain.trim(),
        PROFILE_FIELD_MAX_CHARS,
        true,
    )?;
    validate_profile_field(
        "导入连接用户名",
        item.username.trim(),
        PROFILE_FIELD_MAX_CHARS,
        true,
    )?;
    if let Some(group) = jsh_core::group_of(p) {
        jsh_core::validate_group_name(&group)?;
    }
    Ok(())
}

/// 导入时重建 profile：分配全新 id 与 credential_ref（凭证不随 JSON 迁移，
/// 用户需重新输入密码）；代理密码引用也一并清空，避免指向不存在的 keyring 条目。
fn imported_profile(src: jsh_core::ConnectionProfile) -> jsh_core::ConnectionProfile {
    let name = src.name.trim().to_string();
    let host = src.host.trim().to_string();
    let mut p = jsh_core::ConnectionProfile::new(name, src.protocol, host, src.port);
    p.color = src.color.clone();
    p.tags = src.tags.clone();
    p.options = exportable_profile(src).options;
    p.options.domain = p.options.domain.trim().to_string();
    if let Some(proxy) = p.options.proxy.as_mut() {
        proxy.password = None;
    }
    for jh in &mut p.options.jump_hosts {
        if let Some(px) = jh.proxy.as_mut() {
            px.password = None;
        }
    }
    p
}

/// 导入/比较前归一化文本字段：去重必须基于 trim 后的 name/host/domain，
/// 否则 `" prod "` / `" 10.0.0.1 "` 会绕过与现有连接的匹配或产生重复项。
fn normalize_import_profile(mut p: jsh_core::ConnectionProfile) -> jsh_core::ConnectionProfile {
    p.name = p.name.trim().to_string();
    p.host = p.host.trim().to_string();
    p.options.domain = p.options.domain.trim().to_string();
    p
}

/// 去重键：name + host + protocol（按任务约定不做大小写折叠，但先 trim 归一化）。
fn profile_identity(p: &jsh_core::ConnectionProfile) -> (String, String, String) {
    (
        p.name.trim().to_string(),
        p.host.trim().to_string(),
        format!("{:?}", p.protocol),
    )
}

/// 纯函数：选出本次真正要导入的 profile。
/// merge 跳过已存在的同名/同主机/同协议项；replace 忽略现有集合。
/// 导入包内部的重复项同样去重（保留第一条）；返回的 profile 已做文本 trim 归一化。
fn select_imports(
    existing: &[jsh_core::ConnectionProfile],
    incoming: &[ExportedProfile],
    replace: bool,
) -> Vec<jsh_core::ConnectionProfile> {
    let existing_keys: std::collections::HashSet<_> = if replace {
        std::collections::HashSet::new()
    } else {
        existing.iter().map(profile_identity).collect()
    };
    let mut seen = std::collections::HashSet::new();
    incoming
        .iter()
        .filter_map(|item| {
            let normalized = normalize_import_profile(item.profile.clone());
            let key = profile_identity(&normalized);
            if existing_keys.contains(&key) || !seen.insert(key) {
                None
            } else {
                Some(normalized)
            }
        })
        .collect()
}

/// 导出全部连接配置为 JSON 字符串（pretty 格式，便于前端直接落盘/预览）。
/// 只含元信息与 credential_ref，绝不含明文凭证；导入后需重新输入密码。
fn export_profiles_impl(s: &AppStore) -> Result<String, String> {
    let profiles = s
        .profiles()
        .into_iter()
        .map(|p| {
            let username = s
                .credential(&p.credential_ref)
                .map(|c| c.username)
                .unwrap_or_default();
            ExportedProfile {
                profile: exportable_profile(p),
                username,
            }
        })
        .collect();
    let export = ProfilesExport {
        version: 1,
        exported_at: chrono::Utc::now().to_rfc3339(),
        profiles,
    };
    serde_json::to_string_pretty(&export).map_err(|e| e.to_string())
}

pub fn export_profiles(state: &AppState) -> Result<String, String> {
    let Some(s) = &state.store else {
        return Err("未启用持久化存储".into());
    };
    export_profiles_impl(s)
}

/// 解析 OpenSSH `~/.ssh/config` 文本为可导入的 SSH 连接列表。
/// 支持 `Host`、`HostName`、`Port`、`User`、`IdentityFile`（支持空格与 `=` 分隔），
/// 自动跳过通配符模式（如 `Host *`、`Host *.prod`）与注释行。
fn parse_ssh_config_to_exports(text: &str) -> Vec<ExportedProfile> {
    struct Entry {
        aliases: Vec<String>,
        hostname: Option<String>,
        port: u16,
        user: String,
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut current: Option<Entry> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, val) = if let Some((k, v)) = line.split_once('=') {
            (k.trim(), v.trim())
        } else {
            let mut parts = line.splitn(2, char::is_whitespace);
            let k = parts.next().unwrap_or("").trim();
            let v = parts.next().unwrap_or("").trim();
            (k, v)
        };
        if key.is_empty() || val.is_empty() {
            continue;
        }
        let val = val.trim_matches('"').trim_matches('\'');
        match key.to_ascii_lowercase().as_str() {
            "host" => {
                if let Some(e) = current.take() {
                    entries.push(e);
                }
                let aliases: Vec<String> = val
                    .split_whitespace()
                    .filter(|a| !a.is_empty() && !a.contains('*') && !a.contains('?') && !a.starts_with('!'))
                    .map(|s| s.to_string())
                    .collect();
                current = Some(Entry {
                    aliases,
                    hostname: None,
                    port: 22,
                    user: String::new(),
                });
            }
            "hostname" => {
                if let Some(e) = current.as_mut() {
                    e.hostname = Some(val.to_string());
                }
            }
            "port" => {
                if let Some(e) = current.as_mut() {
                    if let Ok(p) = val.parse::<u16>() {
                        if p > 0 {
                            e.port = p;
                        }
                    }
                }
            }
            "user" => {
                if let Some(e) = current.as_mut() {
                    e.user = val.to_string();
                }
            }
            _ => {}
        }
    }
    if let Some(e) = current.take() {
        entries.push(e);
    }

    let mut out = Vec::new();
    for e in entries {
        for alias in e.aliases {
            let host = e.hostname.clone().unwrap_or_else(|| alias.clone());
            if host.is_empty() {
                continue;
            }
            let mut profile = jsh_core::ConnectionProfile::new(
                alias,
                jsh_core::Protocol::Ssh,
                host,
                e.port,
            );
            profile.tags.push("SSH Config".to_string());
            out.push(ExportedProfile {
                profile,
                username: e.user.clone(),
            });
        }
    }
    out
}

/// 导入连接配置（自动识别 JokerShell 导出 JSON 或 OpenSSH `~/.ssh/config`）。
/// mode="merge" 按 name+host+protocol 去重跳过已存在项；
/// mode="replace" 先清空现有连接再加入（高风险，调用方必须传明确的 "replace" 字符串）。
/// 返回实际导入条数。凭证不会导入，所有连接需重新输入密码。
pub fn import_profiles(state: &AppState, json: String, mode: String) -> Result<usize, String> {
    const IMPORT_MAX_BYTES: usize = 8 * 1024 * 1024;
    if json.len() > IMPORT_MAX_BYTES {
        return Err(format!(
            "导入内容过大（{} 字节，上限 {} 字节）",
            json.len(),
            IMPORT_MAX_BYTES
        ));
    }
    let Some(s) = &state.store else {
        return Err("未启用持久化存储".into());
    };
    let replace = match mode.as_str() {
        "merge" => false,
        "replace" => true,
        other => return Err(format!("无效的导入模式 {other:?}：仅支持 merge / replace")),
    };
    let incoming: Vec<ExportedProfile> = if json.trim_start().starts_with('{') {
        let export: ProfilesExport =
            serde_json::from_str(&json).map_err(|e| format!("导入 JSON 解析失败: {e}"))?;
        if export.version != 1 {
            return Err(format!("不支持的导出格式版本: {}", export.version));
        }
        export.profiles
    } else {
        let parsed = parse_ssh_config_to_exports(&json);
        if parsed.is_empty() {
            return Err("未识别为有效的连接 JSON 或 OpenSSH config（未找到有效 Host 条目）".into());
        }
        parsed
    };
    // 先完整校验全部待导入项，再触碰现有连接（避免 replace 删除后才发现非法条目）。
    for item in &incoming {
        validate_imported_profile(item).map_err(|e| format!("导入连接配置无效：{e}"))?;
    }
    let existing = s.profiles();
    let selected = select_imports(&existing, &incoming, replace);
    // 在删除/写入前先分配好新 id 与 credential_ref，分配失败不影响现有数据。
    let mut prepared = Vec::with_capacity(selected.len());
    for src in selected {
        let mut p = imported_profile(src);
        p.id = s.allocate_profile_id().map_err(|e| e.to_string())?;
        p.credential_ref = CredentialRef::new(format!("jokershell:profile:{}", p.id.get()));
        prepared.push(p);
    }
    if replace {
        // 只删除 profile 本身；凭证引用统一保留对待，避免误删仍被其他条目引用的秘密。
        let mut deleted: std::collections::HashSet<ProfileId> =
            std::collections::HashSet::new();
        for p in &existing {
            if let Err(e) = s.delete_profile(p.id) {
                // 仓储层暂无事务 API：失败时尽力恢复已删除的旧连接。
                for old in &existing {
                    if deleted.contains(&old.id) {
                        let _ = s.upsert_profile(old);
                    }
                }
                return Err(e.to_string());
            }
            deleted.insert(p.id);
        }
        let mut inserted: Vec<ProfileId> = Vec::new();
        for p in &prepared {
            match s.upsert_profile(p) {
                Ok(()) => inserted.push(p.id),
                Err(e) => {
                    for id in inserted {
                        let _ = s.delete_profile(id);
                    }
                    for old in &existing {
                        let _ = s.upsert_profile(old);
                    }
                    return Err(e.to_string());
                }
            }
        }
        return Ok(prepared.len());
    }
    let mut imported = 0usize;
    for p in &prepared {
        s.upsert_profile(p).map_err(|e| e.to_string())?;
        imported += 1;
    }
    Ok(imported)
}

// ─── 工作区保存 / 恢复 ───────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceSession {
    session_id: u64,
    profile_id: u64,
    tab_id: u64,
    name: String,
    protocol: String,
    host: String,
    port: u16,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceData {
    version: u32,
    saved_at: String,
    /// 会话元信息快照：仅用于前端提示"这些会话需要重连"，load 不自动重连。
    sessions: Vec<WorkspaceSession>,
    /// 布局树（与 layout.json 相同的数据结构）。
    layout: jsh_core::LayoutNode,
}

/// 工作区文件名校验：拒绝空名、路径分隔符、`.`/`..`、NUL 与控制字符，避免路径穿越。
fn workspace_file(data_dir: &Path, name: &str) -> Result<std::path::PathBuf, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("工作区名称不能为空".into());
    }
    if name.chars().count() > 64 {
        return Err("工作区名称不能超过 64 个字符".into());
    }
    if name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(|c| c.is_control())
    {
        return Err("工作区名称包含非法字符（路径分隔符 / 控制字符）".into());
    }
    Ok(data_dir.join("workspaces").join(format!("{name}.json")))
}

/// 保存当前会话列表 + 布局到 data/workspaces/<name>.json。
pub fn save_workspace(state: &AppState, name: String) -> Result<(), String> {
    let path = workspace_file(&state.data_dir, &name)?;
    let Some(parent) = path.parent() else {
        return Err("无效的工作区路径".into());
    };
    std::fs::create_dir_all(parent).map_err(|e| format!("创建工作区目录失败: {e}"))?;
    let sessions = state
        .runtime
        .sessions_snapshot()
        .into_iter()
        .map(|s| {
            let profile = state.store.as_ref().and_then(|st| st.profile(s.profile_id));
            WorkspaceSession {
                session_id: s.id.get(),
                profile_id: s.profile_id.get(),
                tab_id: s.tab_id.get(),
                name: profile.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
                protocol: profile
                    .as_ref()
                    .map(|p| proto_name(p.protocol).to_string())
                    .unwrap_or_default(),
                host: profile.as_ref().map(|p| p.host.clone()).unwrap_or_default(),
                port: profile.map(|p| p.port).unwrap_or(0),
            }
        })
        .collect();
    let data = WorkspaceData {
        version: 1,
        saved_at: chrono::Utc::now().to_rfc3339(),
        sessions,
        layout: state.runtime.layout(),
    };
    let text = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("保存工作区失败: {e}"))
}

/// 列出已保存的工作区名称（按字母序）。
pub fn list_workspaces(state: &AppState) -> Vec<String> {
    let dir = state.data_dir.join("workspaces");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|x| x.to_str()) == Some("json") {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

/// 恢复布局：读回布局树，经 EventBus 发 Command::SetLayout。
/// 会话本身不自动重连——前端应根据 WorkspaceData.sessions 提示用户重新连接。
pub fn load_workspace(state: &AppState, name: String) -> Result<(), String> {
    const WORKSPACE_FILE_MAX_BYTES: u64 = 8 * 1024 * 1024;
    let path = workspace_file(&state.data_dir, &name)?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("读取工作区失败: {e}"))?;
    if meta.len() > WORKSPACE_FILE_MAX_BYTES {
        return Err(format!(
            "工作区文件过大（{} 字节，上限 {} 字节）",
            meta.len(),
            WORKSPACE_FILE_MAX_BYTES
        ));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("读取工作区失败: {e}"))?;
    let data: WorkspaceData =
        serde_json::from_str(&text).map_err(|e| format!("工作区格式无效: {e}"))?;
    // 工作区布局里的 TabId 来自旧进程：推进计数器避免新标签复用旧 id。
    if let Some(max) = data.layout.max_tab_id() {
        jsh_core::TabId::ensure_after(max.get());
    }
    state
        .bus
        .try_send_command(Command::SetLayout { root: data.layout })
        .map(|_| ())
        .ok_or_else(|| "命令队列已满".to_string())
}

// ─── 串口会话 ────────────────────────────────────────────────────────────

/// 前端传来的串口配置（camelCase，与 UI 表单字段一一对应）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerialConfigJson {
    /// 前端表单里的连接名称（用于会话标题）。
    #[serde(default)]
    pub name: Option<String>,
    pub port: String,
    #[serde(default = "default_baud_rate")]
    pub baud_rate: u32,
    #[serde(default = "default_data_bits")]
    pub data_bits: u8,
    #[serde(default = "default_stop_bits")]
    pub stop_bits: u8,
    #[serde(default = "default_parity")]
    pub parity: String,
    #[serde(default = "default_flow_control")]
    pub flow_control: String,
}

fn default_baud_rate() -> u32 {
    115_200
}
fn default_data_bits() -> u8 {
    8
}
fn default_stop_bits() -> u8 {
    1
}
fn default_parity() -> String {
    "none".into()
}
fn default_flow_control() -> String {
    "none".into()
}

impl From<SerialConfigJson> for jsh_serial::SerialConfig {
    fn from(v: SerialConfigJson) -> Self {
        Self {
            port: v.port,
            baud_rate: v.baud_rate,
            data_bits: v.data_bits,
            stop_bits: v.stop_bits,
            parity: v.parity,
            flow_control: v.flow_control,
        }
    }
}

/// 枚举系统可用串口（COM3 / /dev/ttyUSB0 ...）。
pub fn list_serial_ports() -> Result<Vec<String>, String> {
    jsh_serial::list_ports().map_err(|e| e.to_string())
}

/// 建立串口会话并接入 EventBus：注册会话骨架、生成 sid（经 session:ready 事件通知前端）、
/// spawn 读任务把收到的数据作为 TerminalOutput 发布。写路径走 runtime 的 write_pty_direct。
pub async fn connect_serial(state: &AppState, config: SerialConfigJson) -> Result<(), String> {
    let name = config.name.clone();
    let config: jsh_serial::SerialConfig = config.into();
    state
        .runtime
        .connect_serial(&config, name.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn remote_child_path_join_is_stable() {
        // 根目录、空目录、尾斜杠与多级目录都不能产生 `//` 或丢层级。
        assert_eq!(join_remote_child("/", "a.txt"), "/a.txt");
        assert_eq!(join_remote_child("", "a.txt"), "/a.txt");
        assert_eq!(join_remote_child("/home/u/", "a.txt"), "/home/u/a.txt");
        assert_eq!(join_remote_child("/home/u", "a.txt"), "/home/u/a.txt");
        assert_eq!(join_remote_child("/home/u///", "a.txt"), "/home/u/a.txt");
    }

    /// 代理密码零明文断言（与 jsh-store 的 zero_plaintext_audit 同一约束）：
    /// profile 中只存 keyring 引用，SQLite 原始字节里不得出现明文密码。
    #[test]
    fn proxy_password_never_appears_in_sqlite_file() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("jsh_proxy_pw_audit_{}_{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("proxy-audit.db");
        const PROXY_SECRET: &str = "PROXY_SUPER_SECRET_7c1d9e";

        {
            let sqlite = Arc::new(jsh_store::SqliteStore::open(&db_path).unwrap());
            let creds = Arc::new(jsh_store::InMemoryCredentialStore::default());
            let store = jsh_store::AppStore::new(sqlite.clone(), sqlite, creds);

            let mut profile = ConnectionProfile::new("proxy-audit", Protocol::Ssh, "1.2.3.4", 22);
            let r = CredentialRef::new(format!("{PROXY_PASSWORD_REF_PREFIX}{}", profile.id.get()));
            store
                .put_credential(
                    &r,
                    &Credential {
                        username: String::new(),
                        secret: Secret::Password(PROXY_SECRET.into()),
                    },
                )
                .unwrap();
            profile.options.proxy = Some(jsh_core::ProxyConfig {
                kind: jsh_core::ProxyKind::Socks5,
                host: "127.0.0.1".into(),
                port: 1080,
                username: None,
                password: Some(r.as_str().to_string()),
            });
            store.upsert_profile(&profile).unwrap();

            let stored = store.profile(profile.id).unwrap();
            assert_eq!(
                stored.options.proxy.unwrap().password.as_deref(),
                Some(r.as_str()),
                "profile 中应只保存代理密码引用"
            );
        }

        let bytes = std::fs::read(&db_path).expect("读取数据库文件");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(PROXY_SECRET),
            "SQLite 文件中出现了明文代理密码！违反零明文落盘约束"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_copy_rejects_same_source_and_target_without_truncating() {
        let (state, _store, dir) = jump_test_state();
        let path = dir.join("same-file.bin");
        let payload = b"must not be truncated";
        std::fs::write(&path, payload).unwrap();
        let p = path.to_string_lossy().to_string();
        let err = local_copy_impl(&state, p.clone(), p, None)
            .await
            .expect_err("自复制必须拒绝");
        assert!(err.contains("同一文件"), "err={err}");
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：编辑连接时关闭代理必须真正清除；留空口令必须保留旧引用与秘密。
    #[test]
    fn editing_proxy_keeps_or_clears_its_secret_consistently() {
        let (app, store, dir) = jump_test_state();
        let proxy = |password: &str| ProxyInput {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: "1080".into(),
            username: "proxy-user".into(),
            password: password.into(),
        };
        let mut conn = edit_conn("proxy-edit", "10.0.0.9", "22", "pw", 1);
        conn.proxy = Some(proxy("proxy-secret"));
        let dto = create_profile_impl(&app, conn).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let pref = store
            .profile(pid)
            .unwrap()
            .options
            .proxy
            .as_ref()
            .and_then(|p| p.password.clone())
            .expect("代理口令应写入引用");
        let cref = CredentialRef::new(pref.clone());
        assert!(store.credential(&cref).is_ok());

        // 口令留空：保留引用与 keyring 里的秘密。
        let mut keep = edit_conn("proxy-edit", "10.0.0.9", "22", "", 1);
        keep.proxy = Some(proxy(""));
        update_profile_impl(&app, &dto.id, keep).unwrap();
        assert_eq!(
            store
                .profile(pid)
                .unwrap()
                .options
                .proxy
                .and_then(|p| p.password),
            Some(pref.clone())
        );
        assert!(store.credential(&cref).is_ok());

        // 关闭代理：配置清除且不再引用的秘密必须删除。
        let mut off = edit_conn("proxy-edit", "10.0.0.9", "22", "", 1);
        off.proxy = None;
        update_profile_impl(&app, &dto.id, off).unwrap();
        assert!(store.profile(pid).unwrap().options.proxy.is_none());
        assert!(
            store.credential(&cref).is_err(),
            "关闭代理后旧口令不能留成孤儿"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_path_validation_rejects_empty_and_nul() {
        assert!(validate_local_path("").is_err());
        assert!(validate_local_path("C:\\Users\\test\\file.txt").is_ok());
        assert!(validate_local_path("D:\\").is_ok(), "不能限制到固定根目录");
        assert!(validate_local_path("abc\0def").is_err());
    }

    #[test]
    fn direct_dir_request_ids_share_the_bus_space() {
        let bus = jsh_protocol::EventBus::new(4);
        let a = next_dir_request_id(&bus);
        // 命令队列与直发目录请求必须来自同一计数器，否则前端映射表会撞号。
        let cmd = bus
            .try_send_command(jsh_protocol::Command::Snapshot)
            .unwrap();
        let b = next_dir_request_id(&bus);
        assert!(
            a > 0 && b > a && cmd > a && cmd < b,
            "a={a} cmd={cmd} b={b}"
        );
    }

    #[test]
    fn unique_transfer_suffixes_do_not_collide() {
        let a = unique_transfer_suffix();
        let b = unique_transfer_suffix();
        assert_ne!(a, b, "并发压缩传输的归档后缀必须唯一");
    }

    #[test]
    fn transfer_temp_dir_is_private_and_archive_paths_are_random() {
        let dir = transfer_temp_dir().unwrap();
        assert!(dir.is_dir(), "私有临时目录应已创建");
        let p1 = new_transfer_archive_path("jsh_up").unwrap();
        let p2 = new_transfer_archive_path("jsh_up").unwrap();
        assert_ne!(p1, p2, "并发临时归档路径必须唯一");
        assert_eq!(p1.parent(), Some(dir));
        let name = p1.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("jsh_up_"), "name={name}");
        assert!(name.ends_with(".tar.gz"), "name={name}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "Unix 传输临时目录必须仅属主可访问");
        }
    }

    #[test]
    fn download_path_validation_blocks_traversal_and_tar_options() {
        assert_eq!(safe_download_root_name("/tmp/ok").unwrap(), "ok");
        assert_eq!(safe_download_root_name("/").unwrap(), "download");
        assert_eq!(safe_download_root_name("/tmp/..").unwrap(), "download");
        #[cfg(windows)]
        {
            assert!(safe_download_root_name("/tmp/a/b\\c").is_err());
            assert!(safe_download_root_name("/tmp/C:evil").is_err());
        }
        #[cfg(not(windows))]
        {
            // Unix 文件名允许反斜杠与冒号（仅 `/` 是路径分隔符）。
            assert_eq!(safe_download_root_name("/tmp/a/b\\c").unwrap(), "b\\c");
            assert_eq!(safe_download_root_name("/tmp/C:evil").unwrap(), "C:evil");
        }

        // tar 调用已用 `--` 终止选项解析：以 `-` 开头的名字是合法文件名，不再拒绝。
        assert!(validate_tar_download_base("-evil").is_ok());
        assert!(validate_tar_download_base("-czf").is_ok());
        assert!(validate_tar_download_base("").is_err());
        assert!(validate_tar_download_base(".").is_err());
        assert!(validate_tar_download_base("..").is_err());
        assert!(validate_tar_download_base("a\nb").is_err());
        assert!(validate_tar_download_base("normal.txt").is_ok());
    }

    #[test]
    fn skipped_download_entries_are_reported_not_silently_ignored() {
        assert!(reject_skipped_download_entries(&[]).is_ok());
        let skipped = vec![
            ("bad:name".to_string(), "非法字符".to_string()),
            ("CON".to_string(), "保留设备名".to_string()),
        ];
        let err = reject_skipped_download_entries(&skipped).unwrap_err();
        assert!(err.contains("2 个"), "{err}");
        assert!(err.contains("bad:name"), "{err}");
        assert!(err.contains("CON"), "{err}");
    }

    #[test]
    fn test_connection_verifier_uses_state_known_hosts() {
        let (app, _store, dir) = jump_test_state();
        app.known_hosts
            .learn("test-conn.example", 2222, "SHA256:known")
            .unwrap();
        let verifier = test_connection_host_key_verifier(&app);
        assert!(verifier
            .verify("test-conn.example", 2222, "SHA256:known")
            .unwrap());
        assert!(
            !verifier
                .verify("test-conn.example", 2222, "SHA256:changed")
                .unwrap(),
            "已知主机密钥变化必须拒绝"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_fields_reject_control_chars_and_oversize() {
        let (app, store, dir) = jump_test_state();
        for bad in [
            edit_conn("bad\nname", "10.0.0.1", "22", "pw", 1),
            edit_conn("ok", "10.0.0.2\rbad", "22", "pw", 1),
            edit_conn("ok", "10.0.0.3", "22", "pw", 1),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, mut c)| {
            if i == 2 {
                c.username = "alice\0".into();
            }
            c
        }) {
            assert!(create_profile_impl(&app, bad).is_err());
        }
        let long_name = "n".repeat(PROFILE_NAME_MAX_CHARS + 1);
        assert!(create_profile_impl(
            &app,
            edit_conn(&long_name, "10.0.0.4", "22", "pw", 1)
        )
        .is_err());
        let long_host = "h".repeat(PROFILE_HOST_MAX_CHARS + 1);
        assert!(create_profile_impl(
            &app,
            edit_conn("ok", &long_host, "22", "pw", 1)
        )
        .is_err());
        assert!(store.profiles().is_empty(), "非法字段不得写入存储");

        let ok = create_profile_impl(&app, edit_conn(" ok ", " 10.0.0.5 ", "22", "pw", 1)).unwrap();
        assert_eq!(ok.name, "ok");
        assert_eq!(ok.address, "10.0.0.5:22");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_profiles_validates_before_replace_and_limits_size() {
        let (app, store, dir) = jump_test_state();
        let existing = ConnectionProfile::new("keep", Protocol::Ssh, "10.0.0.1", 22);
        store.upsert_profile(&existing).unwrap();
        let export = ProfilesExport {
            version: 1,
            exported_at: "2026-01-01T00:00:00Z".into(),
            profiles: vec![sample_export("10.0.0.9", "evil\nname")],
        };
        let err = import_profiles(&app, serde_json::to_string(&export).unwrap(), "replace".into())
            .unwrap_err();
        assert!(err.contains("控制字符"), "err={err}");
        assert_eq!(store.profiles().len(), 1, "校验失败不得删除现有连接");
        assert_eq!(store.profiles()[0].name, "keep");

        let export = ProfilesExport {
            version: 1,
            exported_at: "2026-01-01T00:00:00Z".into(),
            profiles: vec![sample_export("bad\rhost", "ok")],
        };
        assert!(import_profiles(&app, serde_json::to_string(&export).unwrap(), "merge".into())
            .is_err());

        let oversized = " ".repeat(8 * 1024 * 1024 + 1);
        let err = import_profiles(&app, oversized, "merge".into()).unwrap_err();
        assert!(err.contains("过大"), "err={err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn manual_mcp_confirmation_is_one_shot_not_persisted() {
        let (app, _store, dir) = jump_test_state();
        let before = app.runtime.mcp.decision("srv", "write_terminal");
        assert_ne!(before, jsh_mcp::AuthDecision::Allowed);
        let outcome = mcp_call_tool(
            &app,
            "srv".into(),
            "write_terminal".into(),
            serde_json::json!({}),
            false,
        )
        .await
        .unwrap();
        assert_eq!(outcome.decision, "RequiresConfirmation");

        let err = mcp_call_tool(
            &app,
            "srv".into(),
            "write_terminal".into(),
            serde_json::json!({}),
            true,
        )
        .await
        .unwrap_err();
        assert!(err.contains("未连接"), "err={err}");
        assert_eq!(
            app.runtime.mcp.decision("srv", "write_terminal"),
            before,
            "手动确认只能一次性放行，不得持久化授权给 AI 自动模式"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn spawn_http_once(response: Vec<u8>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(&response).await;
                let _ = stream.shutdown().await;
            }
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn list_ai_models_does_not_follow_redirects() {
        let (addr, handle) = spawn_http_once(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        )
        .await;
        let mut settings = AppSettings::default();
        settings.ai.provider = Some(jsh_ai::AiProviderConfig::OpenAI(jsh_ai::OpenAiConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: String::new(),
            model: "m".into(),
        }));
        let err = list_ai_models(settings).await.unwrap_err();
        assert!(err.contains("302"), "err={err}");
        let _ = handle.await;
    }

    #[tokio::test]
    async fn list_ai_models_rejects_oversized_response() {
        let (addr, handle) = spawn_http_once(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 5000000\r\nConnection: close\r\n\r\n"
                .to_vec(),
        )
        .await;
        let mut settings = AppSettings::default();
        settings.ai.provider = Some(jsh_ai::AiProviderConfig::OpenAI(jsh_ai::OpenAiConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: String::new(),
            model: "m".into(),
        }));
        let err = list_ai_models(settings).await.unwrap_err();
        assert!(
            err.contains("过大") || err.contains("上限"),
            "err={err}"
        );
        let _ = handle.await;
    }

    #[test]
    fn mcp_config_change_detection() {
        use crate::settings::McpServerConfig;
        let base = McpServerConfig {
            id: "s".into(),
            name: "S".into(),
            command: "node".into(),
            args: vec!["a.js".into()],
            env: Default::default(),
            enabled: true,
            auto_start: true,
            scope: None,
        };
        let mut same = base.clone();
        same.name = "renamed".into();
        assert!(mcp_connection_config_same(&base, &same));
        same.command = "deno".into();
        assert!(!mcp_connection_config_same(&base, &same));
        let mut args_changed = base.clone();
        args_changed.args.push("--flag".into());
        assert!(!mcp_connection_config_same(&base, &args_changed));
        let mut env_changed = base.clone();
        env_changed.env.insert("K".into(), "V".into());
        assert!(!mcp_connection_config_same(&base, &env_changed));
        let mut scope_changed = base.clone();
        scope_changed.scope = Some(jsh_mcp::access::McpResourceScope::default());
        assert!(!mcp_connection_config_same(&base, &scope_changed));
    }

    #[tokio::test]
    async fn wait_transfer_terminal_only_accepts_matching_task() {
        use jsh_core::TransferId;
        let transfer_ev =
            |id: TransferId, done: u64, total: u64, state: &str| Event::TransferEvent {
                task_id: id,
                done,
                total,
                state: state.into(),
                protocol: "sftp".into(),
                direction: "upload".into(),
                name: "a.bin".into(),
                error: None,
                speed: 0,
                eta: None,
                resumable: true,
                offset: 0,
            };
        let (tx, mut rx) = tokio::sync::broadcast::channel::<Event>(16);
        let target = TransferId(4242);
        tx.send(transfer_ev(TransferId(1), 1, 1, "completed"))
            .unwrap();
        tx.send(transfer_ev(target, 1, 1, "completed")).unwrap();
        wait_transfer_terminal(&mut rx, target, std::time::Duration::from_millis(500))
            .await
            .expect("匹配任务的 completed 事件应返回成功");

        let (tx2, mut rx2) = tokio::sync::broadcast::channel::<Event>(16);
        tx2.send(transfer_ev(target, 0, 0, "failed")).unwrap();
        assert!(
            wait_transfer_terminal(&mut rx2, target, std::time::Duration::from_millis(500))
                .await
                .is_err(),
            "failed 终态必须报错"
        );
    }

    /// 本地复制走统一传输中心：字节进度、completed 终态恰好一次、文件内容一致。
    #[tokio::test]
    async fn local_copy_registers_progress_and_terminal_once() {
        let (state, _store, dir) = jump_test_state();
        let from = dir.join("copy-src.bin");
        let to = dir.join("copy-dst.bin");
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&from, &payload).unwrap();
        let mut rx = state.bus.subscribe();
        local_copy_impl(
            &state,
            from.to_string_lossy().into(),
            to.to_string_lossy().into(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), payload);

        let recs = state.runtime.transfer_tasks();
        let rec = recs
            .iter()
            .find(|r| r.protocol == "local" && r.state == "completed")
            .expect("本地复制应登记为 completed 任务");
        assert_eq!(rec.total, payload.len() as u64);
        assert_eq!(rec.done, payload.len() as u64);

        let (mut saw_running, mut completed) = (false, 0);
        while let Ok(ev) = rx.try_recv() {
            if let Event::TransferEvent { task_id, state, .. } = ev {
                if task_id == jsh_core::TransferId(rec.id) {
                    match state.as_str() {
                        "running" => saw_running = true,
                        "completed" => completed += 1,
                        _ => {}
                    }
                }
            }
        }
        assert!(saw_running, "应收到 running 进度事件");
        assert_eq!(completed, 1, "completed 终态必须恰好一次");
    }

    #[test]
    fn profile_dto_emits_os_kind_as_camel_case() {
        let dto = ProfileDto {
            id: "1".into(),
            name: "dev".into(),
            protocol: "SSH".into(),
            address: "127.0.0.1:22".into(),
            username: String::new(),
            fav: false,
            recent: true,
            last_used: 1_700_000_000_000,
            domain: String::new(),
            auth_method: "password".into(),
            extra_keys: 0,
            privacy: false,
            login_cleanup: true,
            os_kind: jsh_core::os_kind::UBUNTU.into(),
            group: Some("生产环境".into()),
            legacy_algorithms: true,
            auto_enable_restricted_admin: true,
            agent_allowed_fingerprints: vec!["SHA256:abc".into()],
            rdp_resolution: Some("1920x1080".into()),
            rdp_fps: Some(60),
            rdp_tls_cert_policy: "systemRoots".into(),
            rdp_tls_min: "1.2".into(),
            rdp_allow_standard_security: false,
            rdp_allow_remote_clipboard_files: false,
            smb_wmi: false,
            vnc_username_auth: true,
            init_commands: vec!["export A=1".into()],
            client_banner: "my-banner".into(),
            color_depth: 32,
            ftps: true,
            ftps_accept_invalid_certs: true,
            vnc_tls_policy: "systemRoots".into(),
            vnc_tls_pinned_pem: String::new(),
            proxy: Some(ProfileProxyDto {
                kind: "http".into(),
                host: "127.0.0.1".into(),
                port: 8080,
                username: "u".into(),
            }),
            jump_host_count: 2,
            serial: None,
            smb_share: "Users".into(),
        };
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["osKind"], "ubuntu");
        // 新增的回显字段同样必须是 camelCase，前端表单才读得到。
        assert_eq!(json["vncUsernameAuth"], true);
        assert_eq!(json["initCommands"], serde_json::json!(["export A=1"]));
        assert_eq!(json["clientBanner"], "my-banner");
        assert_eq!(json["colorDepth"], 32);
        assert_eq!(json["ftps"], true);
        assert_eq!(json["ftpsAcceptInvalidCerts"], true);
        assert_eq!(json["vncTlsPolicy"], "systemRoots");
        assert_eq!(json["vncTlsPinnedPem"], "");
        assert_eq!(json["proxy"]["kind"], "http");
        assert_eq!(json["jumpHostCount"], 2);
        assert_eq!(json["smbShare"], "Users");
        assert!(json.get("vnc_username_auth").is_none());
        assert!(json.get("jump_host_count").is_none());
        assert_eq!(
            json["agentAllowedFingerprints"],
            serde_json::json!(["SHA256:abc"])
        );
        assert!(json.get("os_kind").is_none());
        assert_eq!(json["lastUsed"], 1_700_000_000_000u64);
        assert!(json.get("last_used").is_none());
        assert_eq!(json["autoEnableRestrictedAdmin"], true);
        assert_eq!(json["loginCleanup"], true);
        assert!(json.get("login_cleanup").is_none());
        // 前端 Profile 接口读 authMethod / extraKeys：必须显式 camelCase，不能漏成蛇形。
        assert_eq!(json["authMethod"], "password");
        assert_eq!(json["extraKeys"], 0);
        assert!(json.get("auth_method").is_none());
        assert!(json.get("extra_keys").is_none());
        // RDP 连接级会话规格同样回显 camelCase。
        assert_eq!(json["rdpResolution"], "1920x1080");
        assert_eq!(json["rdpFps"], 60);
        assert!(json.get("rdp_resolution").is_none());
        // ProfileDto 无 rename_all，分组字段名保持 `group`，前端读 p.group。
        assert_eq!(json["group"], "生产环境");
        assert!(json.get("groupName").is_none());
        // 兼容开关显式 camelCase，字段名与前端 Profile.legacyAlgorithms 一致。
        assert_eq!(json["legacyAlgorithms"], true);
        assert!(json.get("legacy_algorithms").is_none());
    }

    // ─── 导入导出 / 工作区 / 串口 DTO ───────────────────────────────────

    fn sample_export(host: &str, name: &str) -> ExportedProfile {
        let mut p = jsh_core::ConnectionProfile::new(name, Protocol::Ssh, host, 22);
        p.options.domain = "example.local".into();
        p.options.proxy = Some(jsh_core::ProxyConfig {
            kind: jsh_core::ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port: 1080,
            username: None,
            // 明文代理密码：导出必须被剥离，只保留 credential_ref 形态的引用。
            password: Some("PLAINTEXT_PROXY_SECRET".into()),
        });
        ExportedProfile {
            profile: exportable_profile(p),
            username: "alice".into(),
        }
    }

    #[test]
    fn profiles_export_roundtrip_has_no_plaintext_secret() {
        let export = ProfilesExport {
            version: 1,
            exported_at: "2026-01-01T00:00:00Z".into(),
            profiles: vec![sample_export("10.0.0.1", "prod")],
        };
        let json = serde_json::to_string(&export).unwrap();
        assert!(!json.contains("PLAINTEXT_PROXY_SECRET"));
        // ConnectionProfile 未启用 rename_all，flatten 后字段保持蛇形。
        assert!(json.contains("credential_ref"), "应保留凭证引用供人工映射");
        assert!(json.contains("\"username\":\"alice\""));
        assert!(json.contains("example.local"));
        let back: ProfilesExport = serde_json::from_str(&json).unwrap();
        assert_eq!(back.version, 1);
        assert_eq!(back.profiles.len(), 1);
        assert_eq!(back.profiles[0].username, "alice");
        assert_eq!(back.profiles[0].profile.host, "10.0.0.1");
        assert_eq!(back.profiles[0].profile.options.domain, "example.local");
        assert!(back.profiles[0]
            .profile
            .options
            .proxy
            .as_ref()
            .unwrap()
            .password
            .is_none());
    }

    #[test]
    fn select_imports_merge_dedup_and_replace() {
        let existing = vec![jsh_core::ConnectionProfile::new(
            "keep",
            Protocol::Ssh,
            "10.0.0.1",
            22,
        )];
        let incoming = vec![
            sample_export("10.0.0.1", "keep"), // 已存在 → merge 跳过
            sample_export("10.0.0.2", "new"),  // 新增
            sample_export("10.0.0.2", "new"),  // 包内重复 → 跳过
        ];
        let merged = select_imports(&existing, &incoming, false);
        assert_eq!(merged.len(), 1, "merge 应跳过已存在项与包内重复项");
        assert_eq!(merged[0].host, "10.0.0.2");
        let replaced = select_imports(&existing, &incoming, true);
        assert_eq!(replaced.len(), 2, "replace 忽略现有集合但仍去重包内重复项");

        // 导入后 id / credential_ref 必须是新的，且不继承明文代理密码。
        let imported = imported_profile(merged[0].clone());
        assert_ne!(imported.id, merged[0].id);
        assert_eq!(
            imported.credential_ref.as_str(),
            format!("jokershell:profile:{}", imported.id.get())
        );
        assert!(imported.options.proxy.unwrap().password.is_none());
    }

    #[test]
    fn serial_config_json_is_camel_case_and_converts() {
        let json = r#"{
            "name": "Serial USB",
            "port": "COM3",
            "baudRate": 9600,
            "dataBits": 7,
            "stopBits": 2,
            "parity": "even",
            "flowControl": "software"
        }"#;
        let dto: SerialConfigJson = serde_json::from_str(json).unwrap();
        assert_eq!(dto.name.as_deref(), Some("Serial USB"));
        let cfg: jsh_serial::SerialConfig = dto.into();
        assert_eq!(cfg.port, "COM3");
        assert_eq!(cfg.baud_rate, 9600);
        assert_eq!(cfg.data_bits, 7);
        assert_eq!(cfg.stop_bits, 2);
        assert_eq!(cfg.parity, "even");
        assert_eq!(cfg.flow_control, "software");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn workspace_name_rejects_path_traversal() {
        let dir = std::path::PathBuf::from("data");
        assert!(workspace_file(&dir, "ok").is_ok());
        assert!(workspace_file(&dir, "  ok  ").is_ok());
        assert!(workspace_file(&dir, "").is_err());
        assert!(workspace_file(&dir, "..").is_err());
        assert!(workspace_file(&dir, "a/b").is_err());
        assert!(workspace_file(&dir, "a\\b").is_err());
        assert!(workspace_file(&dir, "a\0b").is_err());
    }

    #[test]
    fn workspace_data_roundtrip() {
        let root = jsh_core::LayoutNode::leaf(jsh_core::TabId(7));
        let data = WorkspaceData {
            version: 1,
            saved_at: "2026-01-01T00:00:00Z".into(),
            sessions: vec![WorkspaceSession {
                session_id: 1,
                profile_id: 2,
                tab_id: 7,
                name: "prod".into(),
                protocol: "SSH".into(),
                host: "10.0.0.1".into(),
                port: 22,
            }],
            layout: root.clone(),
        };
        let json = serde_json::to_string(&data).unwrap();
        let back: WorkspaceData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.version, 1);
        assert_eq!(back.layout, root);
        assert_eq!(back.sessions[0].host, "10.0.0.1");
    }

    /// UI 契约：jumpHosts 元素以 camelCase `profileRef` 携带引用 id，其余字段摊平进 JumpHostConfig。
    #[test]
    fn jump_host_input_deserializes_profile_ref() {
        let json = r#"{
            "host": "manual.example",
            "port": 2222,
            "username": "manual",
            "auth": { "Ref": "jokershell:jump:9" },
            "proxy": null,
            "profileRef": "7"
        }"#;
        let input: JumpHostInput = serde_json::from_str(json).unwrap();
        assert_eq!(input.profile_ref.as_deref(), Some("7"));
        assert_eq!(input.config.host, "manual.example");
        assert_eq!(input.config.port, 2222);
        assert_eq!(input.config.username, "manual");
        assert_eq!(
            input.config.auth,
            jsh_core::JumpAuth::Ref("jokershell:jump:9".into())
        );
        assert!(input.config.proxy.is_none());

        // 不传 profileRef 时应退化为普通手填跳板（老调用方完全兼容）。
        let plain: JumpHostInput =
            serde_json::from_str(r#"{"host":"h","username":"u","auth":"Agent"}"#).unwrap();
        assert_eq!(plain.profile_ref, None);
        assert_eq!(plain.config.port, 22);
    }

    fn jump_test_state() -> (AppState, Arc<jsh_store::AppStore>, std::path::PathBuf) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("jsh_jump_ref_{}_{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sqlite = Arc::new(jsh_store::SqliteStore::open(dir.join("test.db")).unwrap());
        let creds = Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = Arc::new(jsh_store::AppStore::new(sqlite.clone(), sqlite, creds));
        let bus = Arc::new(jsh_protocol::EventBus::new(16));
        let verifier = Arc::new(jsh_store::KnownHostsStore::open(dir.join("known_hosts")).unwrap());
        let runtime = Arc::new(crate::runtime::AppRuntime::new(
            bus.clone(),
            Some(store.clone()),
            verifier.clone(),
            Arc::new(jsh_session::SessionManager::new()),
            "cmd".into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
        ));
        let app = AppState {
            bus: bus.clone(),
            runtime: runtime.clone(),
            store: Some(store.clone()),
            vault: None,
            data_dir: dir.clone(),
            no_vault_auto_unlock: false,
            active_sid: Arc::new(std::sync::Mutex::new(None)),
            audit: Arc::new(crate::audit::AuditLogger::new(dir.clone())),
            ftp_sessions: Arc::new(dashmap::DashMap::new()),
            smb_sessions: Arc::new(dashmap::DashMap::new()),
            gfx_hub: Arc::new(crate::gfx_hub::GfxHub::default()),
            known_hosts: verifier,
            transfers: runtime.transfers(),
            mcp_http: Arc::new(crate::mcp_http::McpHttpManager::default()),
        };
        (app, store, dir)
    }

    fn jump_new_connection(profile_ref: &str) -> NewConnection {
        NewConnection {
            name: "target via jump".into(),
            kind: 0,
            host: "target.example".into(),
            port: "22".into(),
            username: "alice".into(),
            password: String::new(),
            domain: String::new(),
            vnc_username_auth: false,
            auth_method: 3,
            keys: Vec::new(),
            proxy: None,
            init_commands: Vec::new(),
            client_banner: String::new(),
            privacy_mode: false,
            login_cleanup: false,
            color_depth: 24,
            auto_enable_restricted_admin: false,
            ftps: false,
            ftps_accept_invalid_certs: false,
            group: None,
            legacy_algorithms: false,
            jump_hosts: vec![JumpHostInput {
                config: jsh_core::JumpHostConfig {
                    host: "placeholder".into(),
                    ..Default::default()
                },
                profile_ref: Some(profile_ref.into()),
            }],
            clear_jump_hosts: false,
            vnc_tls_policy: "acceptAny".into(),
            vnc_tls_pinned_pem: String::new(),
            agent_allowed_fingerprints: String::new(),
            rdp_resolution: String::new(),
            rdp_fps: None,
            rdp_tls_cert_policy: String::new(),
            rdp_tls_min: String::new(),
            rdp_allow_standard_security: false,
            rdp_allow_remote_clipboard_files: false,
            smb_wmi: false,
            serial: None,
            smb_share: String::new(),
        }
    }

    #[test]
    fn jump_profile_ref_expands_and_validates_referenced_profile() {
        let (app, store, dir) = jump_test_state();

        let src = ConnectionProfile::new("jump-src", Protocol::Ssh, "10.0.0.9", 2222);
        let src_cred = src.credential_ref.clone();
        store.upsert_profile(&src).unwrap();
        store
            .put_credential(
                &src_cred,
                &Credential {
                    username: "jumpuser".into(),
                    secret: Secret::Password("pw".into()),
                },
            )
            .unwrap();
        let rdp = ConnectionProfile::new("rdp-src", Protocol::Rdp, "10.0.0.10", 3389);
        store.upsert_profile(&rdp).unwrap();

        // 正常展开：host/port/username 来自被引 profile，auth 为其 credential_ref。
        let dto =
            create_profile_impl(&app, jump_new_connection(&src.id.get().to_string())).unwrap();
        let stored = store.profile(ProfileId(dto.id.parse().unwrap())).unwrap();
        let jh = &stored.options.jump_hosts[0];
        assert_eq!(jh.host, "10.0.0.9");
        assert_eq!(jh.port, 2222);
        assert_eq!(jh.username, "jumpuser");
        assert_eq!(jh.auth, jsh_core::JumpAuth::Ref(src_cred.as_str().into()));

        // 不存在的引用 / 非 SSH profile 都必须明确拒绝。
        let missing_err = create_profile_impl(&app, jump_new_connection("999999"))
            .err()
            .expect("不存在的引用必须拒绝");
        assert!(missing_err.contains("跳板机引用的 SSH 连接不存在"));
        let non_ssh_err = create_profile_impl(&app, jump_new_connection(&rdp.id.get().to_string()))
            .err()
            .expect("非 SSH 引用必须拒绝");
        assert!(non_ssh_err.contains("不是 SSH 协议"));

        // 测试连接与保存共用同一解析函数：引用连接自带代理也应被展开，并拒绝自引用。
        let proxy_ref = format!("{PROXY_PASSWORD_REF_PREFIX}{}", rdp.id.get());
        let mut src_with_proxy = store.profile(src.id).unwrap();
        src_with_proxy.options.proxy = Some(jsh_core::ProxyConfig {
            kind: jsh_core::ProxyKind::Http,
            host: "proxy.example".into(),
            port: 8080,
            username: Some("pxuser".into()),
            password: Some(proxy_ref.clone()),
        });
        store.upsert_profile(&src_with_proxy).unwrap();
        let input = JumpHostInput {
            config: jsh_core::JumpHostConfig {
                host: "placeholder".into(),
                ..Default::default()
            },
            profile_ref: Some(src_with_proxy.id.get().to_string()),
        };
        let (cfg, by_ref) =
            resolve_jump_host_input(Some(ProfileId(999_999)), &input, Some(&store)).unwrap();
        assert!(by_ref);
        assert_eq!(cfg.host, "10.0.0.9");
        assert_eq!(cfg.port, 2222);
        assert_eq!(cfg.username, "jumpuser");
        assert_eq!(
            cfg.auth,
            jsh_core::JumpAuth::Ref(src.credential_ref.as_str().into())
        );
        assert_eq!(
            cfg.proxy.as_ref().and_then(|p| p.password.as_deref()),
            Some(proxy_ref.as_str())
        );
        let self_err =
            resolve_jump_host_input(Some(src_with_proxy.id), &input, Some(&store)).unwrap_err();
        assert!(self_err.contains("自身"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ─── 编辑连接（update_profile）──────────────────────────────────────

    fn edit_conn(
        name: &str,
        host: &str,
        port: &str,
        password: &str,
        auth_method: i32,
    ) -> NewConnection {
        NewConnection {
            name: name.into(),
            kind: 0,
            host: host.into(),
            port: port.into(),
            username: "alice".into(),
            password: password.into(),
            domain: String::new(),
            vnc_username_auth: false,
            auth_method,
            keys: Vec::new(),
            proxy: None,
            init_commands: Vec::new(),
            client_banner: String::new(),
            privacy_mode: false,
            login_cleanup: false,
            color_depth: 24,
            auto_enable_restricted_admin: false,
            ftps: false,
            ftps_accept_invalid_certs: false,
            group: None,
            legacy_algorithms: false,
            jump_hosts: Vec::new(),
            clear_jump_hosts: false,
            vnc_tls_policy: "acceptAny".into(),
            vnc_tls_pinned_pem: String::new(),
            agent_allowed_fingerprints: String::new(),
            rdp_resolution: String::new(),
            rdp_fps: None,
            rdp_tls_cert_policy: String::new(),
            rdp_tls_min: String::new(),
            rdp_allow_standard_security: false,
            rdp_allow_remote_clipboard_files: false,
            smb_wmi: false,
            serial: None,
            smb_share: String::new(),
        }
    }

    fn key_input(marker: &str) -> PrivateKeyInput {
        PrivateKeyInput {
            content: format!("-----BEGIN OPENSSH PRIVATE KEY-----{marker}"),
            passphrase: String::new(),
            certificate: String::new(),
        }
    }

    #[test]
    fn rdp_auto_restricted_admin_option_roundtrips_and_clears() {
        let (app, store, dir) = jump_test_state();
        let hash = "32ed87bdb5fdc5e9cba88547376818d4";
        let mut conn = edit_conn("rdp-auto", "10.0.0.7", "3389", hash, 2);
        conn.kind = 1;
        conn.auto_enable_restricted_admin = true;
        let dto = create_profile_impl(&app, conn).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let stored = store.profile(pid).unwrap();
        assert!(
            jsh_core::wants_restricted_admin_auto_enable(&stored),
            "勾选后必须写入 ProtocolOptions.extra"
        );
        assert_eq!(
            stored
                .options
                .extra
                .get(jsh_core::AUTO_ENABLE_RESTRICTED_ADMIN_EXTRA)
                .map(String::as_str),
            Some("1")
        );

        // 编辑时取消勾选（密码留空保留原 hash）：选项必须被移除，而不是残留 true。
        let mut edit = edit_conn("rdp-auto", "10.0.0.7", "3389", "", 2);
        edit.kind = 1;
        edit.auto_enable_restricted_admin = false;
        update_profile_impl(&app, &dto.id, edit).unwrap();
        let after = store.profile(pid).unwrap();
        assert!(!jsh_core::wants_restricted_admin_auto_enable(&after));
        assert!(!after
            .options
            .extra
            .contains_key(jsh_core::AUTO_ENABLE_RESTRICTED_ADMIN_EXTRA));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：删除内置 Local Shell 后“本地终端”按钮仍可用；
    /// 且不能把串口 profile（同为 Protocol::Local）当成本地终端复用。
    #[test]
    fn local_terminal_profile_is_created_once_and_skips_serial_profiles() {
        let (app, store, dir) = jump_test_state();
        let mut serial = ConnectionProfile::new("COM3", Protocol::Local, "COM3", 0);
        serial
            .options
            .extra
            .insert("serial_port".into(), "COM3".into());
        store.upsert_profile(&serial).unwrap();

        let first = ensure_local_profile(&store).unwrap();
        assert_eq!(first.name, "Local Shell");
        assert!(!first.options.extra.contains_key("serial_port"));
        assert!(store.credential(&first.credential_ref).is_ok());
        assert_eq!(
            first.id,
            store
                .profiles()
                .iter()
                .find(|p| p.name == "Local Shell")
                .unwrap()
                .id
        );

        // 再次点击复用同一 profile，不重复建档。
        let again = ensure_local_profile(&store).unwrap();
        assert_eq!(again.id, first.id);
        assert_eq!(
            store
                .profiles()
                .iter()
                .filter(|p| p.protocol == Protocol::Local)
                .count(),
            2,
            "串口 + 本地终端各一条"
        );

        // 删除后自动补建新 profile（新 id），按钮不会因“找不到配置”失效。
        store.delete_profile(first.id).unwrap();
        let recreated = ensure_local_profile(&store).unwrap();
        assert_ne!(recreated.id, first.id);
        assert_eq!(recreated.name, "Local Shell");
        // app 只是为了让 jump_test_state 的运行时随目录一起释放。
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serial_profile_persists_port_and_params_and_clears_on_protocol_change() {
        let (app, store, dir) = jump_test_state();
        let mut conn = edit_conn("serial", "", "", "", 1);
        conn.kind = 6;
        conn.serial = Some(SerialConfigJson {
            name: Some("serial".into()),
            port: "COM7".into(),
            baud_rate: 9600,
            data_bits: 8,
            stop_bits: 2,
            parity: "even".into(),
            flow_control: "hardware".into(),
        });
        let dto = create_profile_impl(&app, conn).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let stored = store.profile(pid).unwrap();
        // 端口同时写进 host 与 extra：connect 与 connect_serial 都能找到。
        assert_eq!(stored.host, "COM7");
        assert_eq!(
            stored.options.extra.get("serial_port").map(String::as_str),
            Some("COM7")
        );
        assert_eq!(
            stored
                .options
                .extra
                .get("serial_baud_rate")
                .map(String::as_str),
            Some("9600")
        );
        let echo = dto.serial.as_ref().expect("DTO 应回显串口参数");
        assert_eq!(echo.baud_rate, 9600);
        assert_eq!(echo.parity, "even");

        // 改成 SSH：串口标记与参数必须清除，否则 connect 仍会走串口分支。
        let ssh = edit_conn("serial", "1.2.3.4", "22", "", 1);
        update_profile_impl(&app, &dto.id, ssh).unwrap();
        let after = store.profile(pid).unwrap();
        assert!(!after.options.extra.contains_key("serial_port"));
        assert!(!after.options.extra.contains_key("serial_baud_rate"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smb_share_is_stored_separately_from_ntlm_domain() {
        let (app, store, dir) = jump_test_state();
        let mut conn = edit_conn("smb", "10.0.0.2", "445", "pw", 1);
        conn.kind = 5;
        conn.domain = String::new();
        conn.smb_share = "Users".into();
        let dto = create_profile_impl(&app, conn).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let p = store.profile(pid).unwrap();
        assert_eq!(
            p.options.extra.get("smb_share").map(String::as_str),
            Some("Users")
        );
        assert_eq!(p.options.domain, "", "共享名不能写进 NTLM 域");
        assert_eq!(dto.smb_share, "Users");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rdp_session_spec_options_roundtrip_echo_and_clear() {
        let (app, store, dir) = jump_test_state();
        let mut conn = edit_conn("rdp-spec", "10.0.0.8", "3389", "pw", 1);
        conn.kind = 1;
        conn.rdp_resolution = "1920x1080".into();
        conn.rdp_fps = Some(60);
        let dto = create_profile_impl(&app, conn).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        // DTO 必须回显，编辑表单才能带出原值。
        assert_eq!(dto.rdp_resolution.as_deref(), Some("1920x1080"));
        assert_eq!(dto.rdp_fps, Some(60));
        let stored = store.profile(pid).unwrap();
        assert_eq!(
            stored
                .options
                .extra
                .get(jsh_core::RDP_RESOLUTION_EXTRA)
                .map(String::as_str),
            Some("1920x1080")
        );
        assert_eq!(
            stored
                .options
                .extra
                .get(jsh_core::RDP_FPS_EXTRA)
                .map(String::as_str),
            Some("60")
        );

        // 编辑为空 = 跟随全局：extra 清除、DTO 回显 None。
        let mut edit = edit_conn("rdp-spec", "10.0.0.8", "3389", "", 1);
        edit.kind = 1;
        let dto2 = update_profile_impl(&app, &dto.id, edit).unwrap();
        assert_eq!(dto2.rdp_resolution, None);
        assert_eq!(dto2.rdp_fps, None);
        let after = store.profile(pid).unwrap();
        assert!(!after
            .options
            .extra
            .contains_key(jsh_core::RDP_RESOLUTION_EXTRA));
        assert!(!after.options.extra.contains_key(jsh_core::RDP_FPS_EXTRA));

        // 非法值不落库（视为跟随全局）。
        let mut bad = edit_conn("rdp-spec", "10.0.0.8", "3389", "", 1);
        bad.kind = 1;
        bad.rdp_resolution = "9999x1".into();
        bad.rdp_fps = Some(144);
        let dto3 = update_profile_impl(&app, &dto.id, bad).unwrap();
        assert_eq!(dto3.rdp_resolution, None);
        assert_eq!(dto3.rdp_fps, None);

        // 切换协议（RDP → SSH）必须清除旧覆盖，不能残留到其它协议。
        let mut rdp_again = edit_conn("rdp-spec", "10.0.0.8", "3389", "", 1);
        rdp_again.kind = 1;
        rdp_again.rdp_resolution = "window".into();
        rdp_again.rdp_fps = Some(30);
        update_profile_impl(&app, &dto.id, rdp_again).unwrap();
        let mut to_ssh = edit_conn("rdp-spec", "10.0.0.8", "22", "", 1);
        to_ssh.kind = 0;
        update_profile_impl(&app, &dto.id, to_ssh).unwrap();
        let ssh = store.profile(pid).unwrap();
        assert!(!ssh
            .options
            .extra
            .contains_key(jsh_core::RDP_RESOLUTION_EXTRA));
        assert!(!ssh.options.extra.contains_key(jsh_core::RDP_FPS_EXTRA));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_profile_preserves_id_metadata_and_credential_when_password_blank() {
        let (app, store, dir) = jump_test_state();
        let dto = create_profile_impl(&app, edit_conn("old", "1.1.1.1", "22", "oldpw", 1)).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let before = store.profile(pid).unwrap();
        let cred_ref = before.credential_ref.clone();

        let mut conn = edit_conn("new", "2.2.2.2", "2222", "", 1);
        conn.group = Some("生产环境".into());
        conn.domain = "corp.local".into();
        conn.privacy_mode = true;
        conn.legacy_algorithms = true;
        conn.init_commands = vec!["cd /srv".into(), "  ".into()];
        let updated = update_profile_impl(&app, &dto.id, conn).unwrap();
        let after = store.profile(pid).unwrap();

        assert_eq!(updated.id, dto.id);
        assert_eq!(after.id, pid);
        assert_eq!(
            after.created_at, before.created_at,
            "created_at 不能被编辑覆盖"
        );
        assert_eq!(after.credential_ref, cred_ref, "主凭证引用必须沿用原 id");
        assert_eq!(after.name, "new");
        assert_eq!(after.host, "2.2.2.2");
        assert_eq!(after.port, 2222);
        assert_eq!(after.options.domain, "corp.local");
        assert_eq!(after.options.init_commands, vec!["cd /srv"]);
        assert!(after.options.privacy_mode);
        assert!(after.options.legacy_algorithms);
        assert_eq!(jsh_core::group_of(&after).as_deref(), Some("生产环境"));
        // 密码留空（keys 也为空）→ 主凭证原样保留，前端无需回填密码。
        let cred = store.credential(&cred_ref).unwrap();
        assert_eq!(cred.secret, Secret::Password("oldpw".into()));
        assert_eq!(cred.username, "alice");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_cleanup_roundtrips_through_dto_and_edit() {
        let (app, store, dir) = jump_test_state();
        let mut conn = edit_conn("login-clean", "10.0.0.8", "22", "pw", 1);
        conn.login_cleanup = true;
        let dto = create_profile_impl(&app, conn).unwrap();
        assert!(dto.login_cleanup, "DTO 必须回传 loginCleanup 供编辑回显");
        let pid = ProfileId(dto.id.parse().unwrap());
        assert!(store.profile(pid).unwrap().options.login_cleanup);

        // 编辑时取消勾选 → 必须落库为 false，不能残留旧值。
        let edit = edit_conn("login-clean", "10.0.0.8", "22", "", 1);
        let dto2 = update_profile_impl(&app, &dto.id, edit).unwrap();
        assert!(!dto2.login_cleanup);
        assert!(!store.profile(pid).unwrap().options.login_cleanup);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_profile_replaces_credentials_and_cleans_old_extra_keys() {
        let (app, store, dir) = jump_test_state();
        let mut base = edit_conn("keys", "3.3.3.3", "22", "", 2);
        base.keys = vec![key_input("A"), key_input("B")];
        let dto = create_profile_impl(&app, base).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let before = store.profile(pid).unwrap();
        let primary_ref = before.credential_ref.clone();
        let old_extra = before.extra_credentials[0].clone();
        assert!(store.credential(&old_extra).is_ok());

        // 换成两把新私钥：旧附加凭证必须清理，不能累积垃圾条目。
        let mut conn = edit_conn("keys-new", "3.3.3.3", "22", "", 2);
        conn.keys = vec![key_input("C"), key_input("D")];
        update_profile_impl(&app, &dto.id, conn).unwrap();
        let after = store.profile(pid).unwrap();
        assert_eq!(after.extra_credentials.len(), 1);
        // 附加引用按序号生成，同一序号会复用 key；旧值被覆盖为新私钥内容。
        assert_eq!(after.extra_credentials[0], old_extra);
        assert_eq!(
            store.credential(&old_extra).unwrap().secret,
            secret_from_key_input(&key_input("D")),
            "旧附加凭证内容应已替换为新私钥"
        );
        let current_extra = after.extra_credentials[0].clone();
        assert_eq!(
            store.credential(&primary_ref).unwrap().secret,
            secret_from_key_input(&key_input("C")),
            "第 0 把私钥应写入主凭证"
        );

        // 改为密码认证并清空 keys：附加引用与对应凭证全部清掉，主凭证覆盖。
        let mut conn2 = edit_conn("keys-to-pw", "3.3.3.3", "22", "newpw", 1);
        conn2.username = "bob".into();
        update_profile_impl(&app, &dto.id, conn2).unwrap();
        let after2 = store.profile(pid).unwrap();
        assert!(after2.extra_credentials.is_empty());
        assert!(store.credential(&current_extra).is_err());
        assert_eq!(after2.credential_ref, primary_ref);
        let cred = store.credential(&primary_ref).unwrap();
        assert_eq!(cred.username, "bob");
        assert_eq!(cred.secret, Secret::Password("newpw".into()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_profile_rejects_invalid_or_missing_id() {
        let (app, _store, dir) = jump_test_state();
        assert!(update_profile_impl(&app, "abc", edit_conn("x", "h", "22", "p", 1)).is_err());
        let err = update_profile_impl(&app, "999999", edit_conn("x", "h", "22", "p", 1))
            .err()
            .expect("不存在的 id 必须报错");
        assert!(err.contains("连接不存在"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ─── 复制连接（duplicate_profile）──────────────────────────────────────

    #[test]
    fn duplicate_profile_clones_metadata_and_credentials() {
        let (app, store, dir) = jump_test_state();
        let mut conn = edit_conn("orig", "10.0.0.5", "2222", "", 2);
        conn.keys = vec![key_input("A"), key_input("B")];
        conn.proxy = Some(ProxyInput {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: "1080".into(),
            username: "proxy-user".into(),
            password: "proxy-pass".into(),
        });
        conn.group = Some("生产环境".into());
        let dto = create_profile_impl(&app, conn).unwrap();
        let src = store.profile(ProfileId(dto.id.parse().unwrap())).unwrap();

        // 不传分组：沿用原分组。
        let copy_dto = duplicate_profile_impl(&app, &dto.id, None).unwrap();
        let copy = store
            .profile(ProfileId(copy_dto.id.parse().unwrap()))
            .unwrap();
        assert_ne!(copy.id, src.id, "副本必须分配新 id");
        assert_eq!(copy.name, "orig 副本");
        assert_eq!(copy.protocol, src.protocol);
        assert_eq!(copy.host, src.host);
        assert_eq!(copy.port, src.port);
        assert_eq!(jsh_core::group_of(&copy), Some("生产环境".into()));

        // 主凭证、附加私钥、代理密码都在保险库内复制到指向新 id 的引用。
        assert_ne!(copy.credential_ref, src.credential_ref);
        assert_eq!(
            store.credential(&copy.credential_ref).unwrap().secret,
            store.credential(&src.credential_ref).unwrap().secret
        );
        assert_eq!(copy.extra_credentials.len(), 1);
        assert_ne!(copy.extra_credentials[0], src.extra_credentials[0]);
        assert_eq!(
            store.credential(&copy.extra_credentials[0]).unwrap().secret,
            secret_from_key_input(&key_input("B"))
        );
        let src_proxy_ref = src
            .options
            .proxy
            .as_ref()
            .unwrap()
            .password
            .clone()
            .unwrap();
        let copy_proxy_ref = copy
            .options
            .proxy
            .as_ref()
            .unwrap()
            .password
            .clone()
            .unwrap();
        assert_ne!(src_proxy_ref, copy_proxy_ref);
        assert_eq!(
            store
                .credential(&CredentialRef::new(&copy_proxy_ref))
                .unwrap()
                .secret,
            Secret::Password("proxy-pass".into())
        );

        // 删除原连接后副本仍能独立工作（凭证没有被共享引用连带删除）。
        delete_profile_impl(&app, &dto.id).unwrap();
        assert!(store.credential(&copy.credential_ref).is_ok());
        assert!(store.credential(&copy.extra_credentials[0]).is_ok());
        assert!(store
            .credential(&CredentialRef::new(&copy_proxy_ref))
            .is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_profile_group_param_ids_and_validation() {
        let (app, store, dir) = jump_test_state();
        let dto = create_profile_impl(&app, edit_conn("g", "h", "22", "pw", 1)).unwrap();

        // 指定分组。
        let moved = duplicate_profile_impl(&app, &dto.id, Some("实验室")).unwrap();
        assert_eq!(moved.group.as_deref(), Some("实验室"));
        // 空白参数 = 清除分组。
        let cleared = duplicate_profile_impl(&app, &dto.id, Some("   ")).unwrap();
        assert_eq!(cleared.group, None);
        // 连续复制两次 id 不冲突。
        let a = duplicate_profile_impl(&app, &dto.id, None).unwrap();
        let b = duplicate_profile_impl(&app, &dto.id, None).unwrap();
        assert_ne!(a.id, b.id);

        // 非法分组：在写入任何凭证/连接之前拒绝。
        let before = store.profiles().len();
        assert!(duplicate_profile_impl(&app, &dto.id, Some(&"x".repeat(41))).is_err());
        assert_eq!(store.profiles().len(), before);
        // 不存在的 id 明确报错。
        assert!(duplicate_profile_impl(&app, "999999", None).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// MCP scope 的主机判定必须跟随工具参数里的显式会话，而不是永远看活动会话：
    /// 否则 allowed_hosts 白名单可以通过换一个 sid 绕过。
    #[test]
    fn scope_target_host_follows_explicit_session_and_connect_target() {
        let (app, store, dir) = jump_test_state();
        let mut prod =
            jsh_core::ConnectionProfile::new("prod", jsh_core::Protocol::Ssh, "prod.example", 22);
        prod.id = jsh_core::ProfileId(7);
        store.upsert_profile(&prod).unwrap();
        let tab = app
            .runtime
            .session_manager()
            .add_tab(jsh_core::Tab::new(jsh_core::TabKind::Terminal, "prod"));
        let sid = app
            .runtime
            .session_manager()
            .begin_connect_with_tab(prod.id, tab, "prod", jsh_core::TabKind::Terminal)
            .unwrap();

        // 活动会话指向另一台（甚至不存在）：带 sid 的调用按 sid 判定。
        *app.active_sid.lock().unwrap() = Some(jsh_core::SessionId(9999));
        let args = serde_json::json!({ "sid": sid.get().to_string() });
        assert_eq!(
            scope_target_host(&app, "read_terminal", &args),
            "prod.example"
        );

        // 未带 sid：沿用活动会话（不存在 → 空串）。
        assert_eq!(
            scope_target_host(&app, "list_sessions", &serde_json::json!({})),
            ""
        );

        // connect_profile：目标尚未建会话，按要连接的 profile 判定。
        let connect = serde_json::json!({ "id": "7" });
        assert_eq!(
            scope_target_host(&app, "connect_profile", &connect),
            "prod.example"
        );
        // 未知会话 / 未知 profile：空串（配置白名单时 fail-closed）。
        let unknown = serde_json::json!({ "sid": "12345" });
        assert_eq!(scope_target_host(&app, "read_terminal", &unknown), "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jump_inline_secrets_are_stored_as_refs_and_never_exported_in_plaintext() {
        let (app, store, dir) = jump_test_state();
        let mut conn = edit_conn("jump-inline", "target.example", "22", "target-pw", 1);
        conn.jump_hosts = vec![
            JumpHostInput {
                config: jsh_core::JumpHostConfig {
                    host: "jump1.example".into(),
                    port: 22,
                    username: "j1".into(),
                    auth: jsh_core::JumpAuth::Password("JUMP_PASSWORD_SECRET".into()),
                    proxy: Some(jsh_core::ProxyConfig {
                        kind: jsh_core::ProxyKind::Socks5,
                        host: "127.0.0.1".into(),
                        port: 1080,
                        username: Some("px".into()),
                        password: Some("JUMP_PROXY_SECRET".into()),
                    }),
                },
                profile_ref: None,
            },
            JumpHostInput {
                config: jsh_core::JumpHostConfig {
                    host: "jump2.example".into(),
                    port: 22,
                    username: "j2".into(),
                    auth: jsh_core::JumpAuth::PrivateKey {
                        content: "-----BEGIN OPENSSH PRIVATE KEY-----JUMP_KEY_SECRET".into(),
                        passphrase: Some("KEY_PASS_SECRET".into()),
                    },
                    proxy: None,
                },
                profile_ref: None,
            },
        ];
        let dto = create_profile_impl(&app, conn).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let stored = store.profile(pid).unwrap();
        let stored_json = serde_json::to_string(&stored).unwrap();
        let secrets = [
            "JUMP_PASSWORD_SECRET",
            "JUMP_PROXY_SECRET",
            "JUMP_KEY_SECRET",
            "KEY_PASS_SECRET",
        ];
        for secret in secrets {
            assert!(!stored_json.contains(secret), "profile 落库含明文 {secret}");
        }
        // SQLite 主文件与 WAL 原始字节都不得出现跳板机明文秘密。
        let db_path = dir.join("test.db");
        for suffix in ["", "-wal", "-shm"] {
            let p = format!("{}{}", db_path.display(), suffix);
            if let Ok(bytes) = std::fs::read(&p) {
                let text = String::from_utf8_lossy(&bytes);
                for secret in secrets {
                    assert!(!text.contains(secret), "SQLite 文件 {p} 含明文 {secret}");
                }
            }
        }
        let auth0 = &stored.options.jump_hosts[0].auth;
        let jsh_core::JumpAuth::Ref(pw_ref) = auth0 else {
            panic!("inline password 必须转为 Ref，实际 {auth0:?}");
        };
        assert!(pw_ref.starts_with(&format!("jokershell:profile:{}:jump:0", pid.get())));
        let pw_cred = store
            .credential(&CredentialRef::new(pw_ref.clone()))
            .unwrap();
        assert_eq!(
            pw_cred.secret,
            Secret::Password("JUMP_PASSWORD_SECRET".into())
        );
        let px_ref = stored.options.jump_hosts[0]
            .proxy
            .as_ref()
            .and_then(|p| p.password.clone())
            .expect("跳板代理密码应写引用");
        assert!(px_ref.starts_with(PROXY_PASSWORD_REF_PREFIX));
        assert_eq!(
            store
                .credential(&CredentialRef::new(px_ref))
                .unwrap()
                .secret,
            Secret::Password("JUMP_PROXY_SECRET".into())
        );
        let jsh_core::JumpAuth::Ref(key_ref) = &stored.options.jump_hosts[1].auth else {
            panic!("inline private key 必须转为 Ref");
        };
        assert!(matches!(
            store
                .credential(&CredentialRef::new(key_ref.clone()))
                .unwrap()
                .secret,
            Secret::PrivateKey { .. }
        ));

        let exported = export_profiles_impl(&store).unwrap();
        for secret in [
            "JUMP_PASSWORD_SECRET",
            "JUMP_PROXY_SECRET",
            "JUMP_KEY_SECRET",
            "KEY_PASS_SECRET",
        ] {
            assert!(!exported.contains(secret), "导出 JSON 含明文 {secret}");
        }
        // 复制连接必须复制跳板机凭证并重写为副本自己的引用，删除原连接不影响副本。
        let copy = duplicate_profile_impl(&app, &dto.id, None).unwrap();
        let copy_pid = ProfileId(copy.id.parse().unwrap());
        let copy_profile = store.profile(copy_pid).unwrap();
        let Some(jsh_core::JumpAuth::Ref(copy_ref)) = copy_profile
            .options
            .jump_hosts
            .first()
            .map(|j| j.auth.clone())
        else {
            panic!("副本跳板机应保留 Ref");
        };
        assert!(copy_ref.starts_with(&format!("jokershell:profile:{}:jump:0", copy_pid.get())));
        assert_eq!(
            store
                .credential(&CredentialRef::new(copy_ref))
                .unwrap()
                .secret,
            Secret::Password("JUMP_PASSWORD_SECRET".into())
        );
        delete_profile_impl(&app, &dto.id).unwrap();
        assert!(
            store
                .credential(&CredentialRef::new(pw_ref.clone()))
                .unwrap_err()
                .to_string()
                .contains("未找到凭证"),
            "删除原连接应清理原跳板机凭证"
        );
        assert!(store
            .credential(&CredentialRef::new(
                match &copy_profile.options.jump_hosts[1].auth {
                    jsh_core::JumpAuth::Ref(k) => k.clone(),
                    other => panic!("副本第二跳应为 Ref，实际 {other:?}"),
                }
            ))
            .is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_profile_validation_failure_preserves_old_credentials() {
        let (app, store, dir) = jump_test_state();
        let mut conn = edit_conn("tx", "1.2.3.4", "22", "", 2);
        conn.keys = vec![key_input("ONE"), key_input("TWO")];
        let dto = create_profile_impl(&app, conn).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let before = store.profile(pid).unwrap();
        let old_refs = before.credential_refs();
        // 场景 A：SSH 含附加私钥 -> 编辑成 RDP 非法 NT hash，必须失败且旧凭证仍在。
        let mut bad_rdp = edit_conn("tx", "1.2.3.4", "3389", "bad", 2);
        bad_rdp.kind = 1;
        let err = update_profile_impl(&app, &dto.id, bad_rdp)
            .err()
            .expect("非法 NT hash 更新必须失败");
        assert!(err.contains("NT hash"), "err={err}");
        let after = store.profile(pid).unwrap();
        assert_eq!(after.protocol, Protocol::Ssh);
        assert_eq!(after.extra_credentials, before.extra_credentials);
        for r in &old_refs {
            assert!(store.credential(r).is_ok(), "旧凭证 {r:?} 被误删");
        }

        // 场景 B：新代理密码 + 无效跳板 profileRef，失败后旧代理密码不得被覆盖。
        let mut with_proxy = edit_conn("tx-proxy", "1.2.3.4", "22", "pw", 1);
        with_proxy.proxy = Some(ProxyInput {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: "1080".into(),
            username: "px".into(),
            password: "OLD_PROXY_PW".into(),
        });
        let dto2 = create_profile_impl(&app, with_proxy).unwrap();
        let pid2 = ProfileId(dto2.id.parse().unwrap());
        let px_ref = store
            .profile(pid2)
            .unwrap()
            .options
            .proxy
            .unwrap()
            .password
            .unwrap();
        let mut bad_jump = edit_conn("tx-proxy", "1.2.3.4", "22", "", 1);
        bad_jump.proxy = Some(ProxyInput {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: "1080".into(),
            username: "px".into(),
            password: "NEW_PROXY_PW".into(),
        });
        bad_jump.jump_hosts = vec![JumpHostInput {
            config: jsh_core::JumpHostConfig {
                host: "placeholder".into(),
                ..Default::default()
            },
            profile_ref: Some("999999".into()),
        }];
        let err = update_profile_impl(&app, &dto2.id, bad_jump)
            .err()
            .expect("无效跳板引用必须失败");
        assert!(err.contains("跳板机引用的 SSH 连接不存在"), "err={err}");
        assert_eq!(
            store
                .credential(&CredentialRef::new(px_ref))
                .unwrap()
                .secret,
            Secret::Password("OLD_PROXY_PW".into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_ssh_password_connection_to_agent_writes_agent_credential() {
        let (app, store, dir) = jump_test_state();
        let dto =
            create_profile_impl(&app, edit_conn("agent-switch", "1.2.3.4", "22", "pw", 1)).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let stored = store.profile(pid).unwrap();
        assert_eq!(
            store.credential(&stored.credential_ref).unwrap().secret,
            Secret::Password("pw".into())
        );
        let mut edit = edit_conn("agent-switch", "1.2.3.4", "22", "", 3);
        edit.auth_method = 3;
        let updated = update_profile_impl(&app, &dto.id, edit).unwrap();
        assert_eq!(updated.auth_method, "agent");
        let stored = store.profile(pid).unwrap();
        assert_eq!(
            store.credential(&stored.credential_ref).unwrap().secret,
            Secret::Agent
        );
        assert_eq!(
            stored.options.auth_preference.first(),
            Some(&AuthMethod::Agent)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn connect_missing_profile_is_an_error_not_local_shell() {
        let (app, _store, dir) = jump_test_state();
        let err = connect_impl(&app, "999999").await.unwrap_err();
        assert!(err.contains("连接不存在"), "err={err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vault_export_works_with_passphrase_while_locked() {
        use jsh_core::CredentialStore as _;
        let vault = jsh_store::Vault::in_memory().unwrap();
        let pass = "correct-horse-battery";
        vault.initialize(pass).unwrap();
        let r = CredentialRef::new("jokershell:test:vault:export-locked");
        vault
            .put(
                &r,
                &Credential {
                    username: "alice".into(),
                    secret: Secret::Password("export-secret".into()),
                },
            )
            .unwrap();
        vault.lock().unwrap();
        assert!(!vault.is_unlocked());
        let json = vault_export_impl(&vault, pass).unwrap();
        assert!(
            !json.contains("export-secret"),
            "导出文件不得包含明文凭证: {json}"
        );
        let plaintext = jsh_store::decrypt_export_json(pass, &json).expect("解密导出内容");
        assert!(plaintext.contains("export-secret"), "{plaintext}");
        assert!(plaintext.contains("alice"), "{plaintext}");
        assert!(
            jsh_store::decrypt_export_json("wrong-passphrase", &json).is_err(),
            "错误主口令不得解开导出文件"
        );
        assert!(!vault.is_unlocked(), "导出不得改变锁定状态");
        assert!(vault_export_impl(&vault, "wrong-passphrase").is_err());
    }

    #[test]
    fn register_sftp_transfer_registers_before_waiting() {
        let (app, _store, dir) = jump_test_state();
        let task = jsh_core::TransferTask::new(
            jsh_core::TransferDirection::Upload,
            jsh_core::SessionId(1),
            "/remote/a.tar.gz".to_string(),
            std::path::PathBuf::from("/tmp/a.tar.gz"),
            10,
        );
        let id = task.id;
        let _rx = register_and_start_sftp_task(&app, task).unwrap();
        let rec = app
            .runtime
            .transfers()
            .get(id)
            .expect("压缩/普通 SFTP 传输都必须先登记到统一传输中心");
        assert_eq!(rec.protocol, "sftp");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reveal_mcp_token_with_passphrase_works_while_vault_locked() {
        use jsh_core::CredentialStore as _;
        let (mut app, _store, dir) = jump_test_state();
        let pass = "correct-horse-battery";
        let vault = jsh_store::Vault::in_memory().unwrap();
        vault.initialize(pass).unwrap();
        let key = CredentialRef::new(crate::mcp_http::MCP_HTTP_TOKEN_REF);
        vault
            .put(
                &key,
                &Credential {
                    username: "mcp-http".into(),
                    secret: Secret::Password("jsh_mcp_locked_token".into()),
                },
            )
            .unwrap();
        vault.lock().unwrap();
        assert!(!vault.is_unlocked());
        app.vault = Some(Arc::new(vault));
        assert_eq!(
            app.mcp_http.reveal_token(&app, Some(pass)).unwrap(),
            "jsh_mcp_locked_token"
        );
        assert!(app
            .mcp_http
            .reveal_token(&app, Some("wrong-passphrase"))
            .is_err());
        assert!(app.mcp_http.reveal_token(&app, None).is_err());
        assert!(
            !app.vault.as_ref().unwrap().is_unlocked(),
            "查看 Token 不得解锁保险库"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detached_session_info_preserves_tab_id_and_smb_wmi() {
        let info = DetachedSessionInfo {
            sid: 7,
            profile_id: "3".into(),
            proto: "SMB".into(),
            name: "win".into(),
            user: "admin".into(),
            addr: "10.0.0.2:445".into(),
            os_kind: Some("windows".into()),
            tab_id: Some(42),
            smb_wmi: Some(true),
        };
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["tabId"], 42);
        assert_eq!(json["smbWmi"], true);
        let back: DetachedSessionInfo = serde_json::from_value(json).unwrap();
        assert_eq!(back.tab_id, Some(42));
        assert_eq!(back.smb_wmi, Some(true));
        // 旧后端缺少新字段时仍可反序列化。
        let old: DetachedSessionInfo = serde_json::from_value(serde_json::json!({
            "sid": 1, "profileId": "1", "proto": "SSH", "name": "h",
            "user": "u", "addr": "a"
        }))
        .unwrap();
        assert_eq!(old.tab_id, None);
        assert_eq!(old.smb_wmi, None);
    }

    #[test]
    fn import_dedup_trims_names_and_hosts() {
        let existing = vec![jsh_core::ConnectionProfile::new(
            "prod",
            Protocol::Ssh,
            "10.0.0.1",
            22,
        )];
        let mut dup = sample_export("10.0.0.1", "prod");
        dup.profile.name = " prod ".into();
        dup.profile.host = " 10.0.0.1 ".into();
        let mut fresh = sample_export("10.0.0.2", "stage");
        fresh.profile.name = " stage ".into();
        fresh.profile.host = " 10.0.0.2 ".into();
        let fresh_dup = fresh.clone();
        let selected = select_imports(&existing, &[dup, fresh, fresh_dup], false);
        assert_eq!(selected.len(), 1, "trim 后应同时命中已有项并对包内重复去重");
        assert_eq!(selected[0].name, "stage");
        assert_eq!(selected[0].host, "10.0.0.2");
    }

    #[test]
    fn delete_and_update_profiles_preserve_credentials_referenced_by_others() {
        let (app, store, dir) = jump_test_state();
        // A: SSH profile with proxy password ref.
        let mut conn_a = edit_conn("ref-src", "10.9.0.1", "22", "pw-a", 1);
        conn_a.proxy = Some(ProxyInput {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: "1080".into(),
            username: "px".into(),
            password: "proxy-secret".into(),
        });
        let dto_a = create_profile_impl(&app, conn_a).unwrap();
        let pid_a = ProfileId(dto_a.id.parse().unwrap());
        let stored_a = store.profile(pid_a).unwrap();
        let main_ref = stored_a.credential_ref.clone();
        let proxy_ref = stored_a
            .options
            .proxy
            .as_ref()
            .and_then(|p| p.password.clone())
            .expect("proxy ref");
        let proxy_cref = CredentialRef::new(proxy_ref.clone());
        assert!(store.credential(&main_ref).is_ok());

        // B 引用 A 作为跳板机（JumpAuth::Ref 共享 A 主凭证，proxy 也被复制共享同一引用）。
        let dto_b = create_profile_impl(&app, jump_new_connection(&dto_a.id)).unwrap();
        let pid_b = ProfileId(dto_b.id.parse().unwrap());
        let stored_b = store.profile(pid_b).unwrap();
        assert_eq!(
            stored_b
                .options
                .jump_hosts[0]
                .proxy
                .as_ref()
                .and_then(|p| p.password.as_deref()),
            Some(proxy_ref.as_str())
        );

        // 更新 A 关闭代理：旧代理密码仍被 B 的跳板机引用，不得删除。
        let mut edit_a = edit_conn("ref-src", "10.9.0.1", "22", "", 1);
        edit_a.proxy = None;
        update_profile_impl(&app, &dto_a.id, edit_a).unwrap();
        assert!(store.profile(pid_a).unwrap().options.proxy.is_none());
        assert!(
            store.credential(&proxy_cref).is_ok(),
            "被其它 profile 跳板机引用的代理密码不得删除"
        );

        // 删除 A：B 仍通过 JumpAuth::Ref / 跳板代理引用 A 的凭证，两条凭证都必须保留。
        delete_profile_impl(&app, &dto_a.id).unwrap();
        assert!(store.profile(pid_a).is_none());
        assert!(store.profile(pid_b).is_some());
        assert!(
            store.credential(&main_ref).is_ok(),
            "被跳板机引用的主凭证不得随被引用 profile 删除"
        );
        assert!(
            store.credential(&proxy_cref).is_ok(),
            "被跳板机代理引用的凭证不得随被引用 profile 删除"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn retry_resume_dispatch_failure_marks_transfer_failed() {
        let (app, _store, dir) = jump_test_state();
        let task = jsh_core::TransferTask::new(
            jsh_core::TransferDirection::Download,
            jsh_core::SessionId(1),
            "/remote/a.bin".to_string(),
            std::path::PathBuf::from("/tmp/a.bin"),
            10,
        );
        let id = task.id;
        app.runtime.transfers().register(
            id,
            crate::transfers::TransferOp::Sftp { task: task.clone() },
            jsh_core::SessionId(1),
            "sftp",
            jsh_core::TransferDirection::Download,
            "a.bin".into(),
            "/tmp/a.bin".into(),
            "/remote/a.bin".into(),
            10,
            true,
            0,
        );
        app.runtime.transfers().start(id);
        assert!(app.runtime.transfers().pause(id));
        assert_eq!(
            app.runtime.transfers().finish_aborted(id).as_deref(),
            Some("paused")
        );
        // 填满命令队列让分派在早期校验阶段失败。
        for _ in 0..16 {
            assert!(app.bus.try_send_command(Command::Snapshot).is_some());
        }
        let err = resume_transfer(&app, id.get()).await.unwrap_err();
        assert!(err.contains("队列"), "err={err}");
        let rec = app.runtime.transfers().get(id).unwrap();
        assert_eq!(rec.state, "failed", "早期失败不得让任务卡在 queued: {rec:?}");
        assert!(rec.error.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn close_session_delivers_even_when_queue_full() {
        let bus = jsh_protocol::EventBus::new(1);
        assert!(bus.try_send_command(Command::Snapshot).is_some());
        let sid = SessionId(7);
        let deliver = send_close_session_reliably(&bus, sid);
        tokio::pin!(deliver);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut deliver)
                .await
                .is_err(),
            "队列已满时应等待容量而不是丢弃 CloseSession"
        );
        let first = bus.recv_command().await.unwrap();
        assert!(matches!(first.payload, Command::Snapshot));
        tokio::time::timeout(std::time::Duration::from_secs(1), deliver)
            .await
            .expect("队列腾出后必须完成投递");
        let next = tokio::time::timeout(std::time::Duration::from_secs(1), bus.recv_command())
            .await
            .expect("应收到 CloseSession")
            .unwrap();
        assert!(matches!(next.payload, Command::CloseSession { session_id } if session_id == sid));
    }

    #[tokio::test]
    async fn close_session_with_active_cleanup_is_non_blocking_and_still_closes() {
        let (app, store, dir) = jump_test_state();
        let mut settings = AppSettings::default();
        settings.cleanup.enabled = true;
        settings.save(Some(&store)).unwrap();
        let mut p = ConnectionProfile::new("ssh-clean", Protocol::Ssh, "127.0.0.1", 22);
        p.id = ProfileId(42);
        store.upsert_profile(&p).unwrap();
        let tab = app
            .runtime
            .session_manager()
            .add_tab(jsh_core::Tab::new(jsh_core::TabKind::Terminal, "ssh-clean"));
        let sid = app
            .runtime
            .session_manager()
            .begin_connect_with_tab(p.id, tab, "ssh-clean", jsh_core::TabKind::Terminal)
            .unwrap();
        let started = std::time::Instant::now();
        close_session_impl(&app, &sid.get().to_string()).await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "清理不应阻塞关闭调用"
        );
        let req = tokio::time::timeout(std::time::Duration::from_secs(3), app.bus.recv_command())
            .await
            .expect("CloseSession 最终必须送达")
            .unwrap();
        assert!(
            matches!(req.payload, Command::CloseSession { session_id } if session_id == sid)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proxy_input_deserializes_without_password_and_preserves_on_edit() {
        let input: ProxyInput = serde_json::from_value(serde_json::json!({
            "kind": "http", "host": "127.0.0.1", "port": "8080", "username": "u"
        }))
        .unwrap();
        assert!(input.password.is_empty());

        let (app, store, dir) = jump_test_state();
        let mut conn = edit_conn("proxy-dto", "10.9.1.1", "22", "pw", 1);
        conn.proxy = Some(ProxyInput {
            kind: "http".into(),
            host: "127.0.0.1".into(),
            port: "8080".into(),
            username: "u".into(),
            password: "secret".into(),
        });
        let dto = create_profile_impl(&app, conn).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let pref = store
            .profile(pid)
            .unwrap()
            .options
            .proxy
            .as_ref()
            .and_then(|p| p.password.clone())
            .unwrap();
        let mut edit = edit_conn("proxy-dto", "10.9.1.1", "22", "", 1);
        edit.proxy = Some(input);
        update_profile_impl(&app, &dto.id, edit).unwrap();
        assert_eq!(
            store
                .profile(pid)
                .unwrap()
                .options
                .proxy
                .and_then(|p| p.password),
            Some(pref),
            "DTO 未带 password 时应保留旧代理密码引用"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rdp_security_options_roundtrip_and_clear_on_protocol_change() {
        let (app, store, dir) = jump_test_state();
        let mut conn = edit_conn("rdp-sec", "10.9.2.1", "3389", "pw", 1);
        conn.kind = 1;
        conn.rdp_tls_cert_policy = "acceptInvalid".into();
        conn.rdp_tls_min = "1.0".into();
        conn.rdp_allow_standard_security = true;
        conn.rdp_allow_remote_clipboard_files = true;
        let dto = create_profile_impl(&app, conn).unwrap();
        let pid = ProfileId(dto.id.parse().unwrap());
        let stored = store.profile(pid).unwrap();
        let extra = &stored.options.extra;
        assert_eq!(
            extra
                .get(jsh_rdp::PROFILE_OPTION_TLS_CERT_POLICY)
                .map(String::as_str),
            Some("acceptInvalid")
        );
        assert_eq!(
            extra
                .get(jsh_rdp::PROFILE_OPTION_TLS_MIN)
                .map(String::as_str),
            Some("1.0")
        );
        assert_eq!(
            extra
                .get(jsh_rdp::PROFILE_OPTION_ALLOW_STANDARD_SECURITY)
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            extra
                .get(jsh_rdp::PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES)
                .map(String::as_str),
            Some("1")
        );
        let opts = jsh_rdp::RdpConnectOptions::from_profile(&stored);
        assert_eq!(opts.tls_cert_policy, jsh_rdp::RdpTlsCertPolicy::AcceptInvalid);
        assert_eq!(opts.min_tls_version, jsh_rdp::RdpTlsMinVersion::Tls10);
        assert!(opts.allow_standard_security_fallback);
        assert!(opts.clipboard.allow_remote_files);
        let dto = profile_dto(&store, &stored);
        assert_eq!(dto.rdp_tls_cert_policy, "acceptInvalid");
        assert_eq!(dto.rdp_tls_min, "1.0");
        assert!(dto.rdp_allow_standard_security);
        assert!(dto.rdp_allow_remote_clipboard_files);

        // 切换为非 RDP 协议时必须清除全部 RDP 选项。
        let mut to_ssh = edit_conn("rdp-sec", "10.9.2.1", "22", "", 0);
        to_ssh.rdp_tls_cert_policy = "acceptInvalid".into();
        update_profile_impl(&app, &dto.id, to_ssh).unwrap();
        let cleared = store.profile(pid).unwrap();
        for key in [
            jsh_rdp::PROFILE_OPTION_TLS_CERT_POLICY,
            jsh_rdp::PROFILE_OPTION_TLS_MIN,
            jsh_rdp::PROFILE_OPTION_ALLOW_STANDARD_SECURITY,
            jsh_rdp::PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES,
        ] {
            assert!(!cleared.options.extra.contains_key(key), "未清理 {key}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn local_copy_rejects_windows_hardlink_self_copy() {
        let (state, _store, dir) = jump_test_state();
        let a = dir.join("hard-a.bin");
        let b = dir.join("hard-b.bin");
        let payload = b"must survive hardlink copy";
        std::fs::write(&a, payload).unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let err = local_copy_impl(
            &state,
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
            None,
        )
        .await
        .expect_err("硬链接自复制必须拒绝");
        assert!(err.contains("同一文件"), "err={err}");
        assert_eq!(std::fs::read(&a).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mcp_http_apply_disable_with_invalid_draft_preserves_previous_host_port() {
        let (app, store, dir) = jump_test_state();
        let mut prev = AppSettings::default();
        prev.mcp_http.enabled = false;
        prev.mcp_http.host = "127.0.0.1".into();
        prev.mcp_http.port = 19001;
        prev.mcp_local_root = "/tmp/jsh-mcp-safe-work".into();
        prev.save(Some(&store)).unwrap();
        let result = mcp_http_apply(
            &app,
            false,
            "   ".into(),
            1,
            "read".into(),
            false,
            Vec::new(),
            Vec::new(),
            "relative\\bad".into(),
        )
        .await
        .expect("关闭服务时非法草稿 host/port/local-root 不得阻止停止");
        assert!(!result.status.enabled);
        let loaded = AppSettings::load(Some(&store));
        assert_eq!(loaded.mcp_http.host, "127.0.0.1");
        assert_eq!(loaded.mcp_http.port, 19001);
        assert_eq!(loaded.mcp_local_root, "/tmp/jsh-mcp-safe-work");
        // 启用时非法工作目录必须明确拒绝且不落盘（也不启动监听）。
        let err = mcp_http_apply(
            &app,
            true,
            "127.0.0.1".into(),
            18923,
            "read".into(),
            false,
            Vec::new(),
            Vec::new(),
            "relative\\bad".into(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("MCP 本机文件工作目录"), "{err}");
        let loaded = AppSettings::load(Some(&store));
        assert_eq!(loaded.mcp_local_root, "/tmp/jsh-mcp-safe-work");
        // 启用时非法地址/端口必须明确拒绝且不落盘。
        let err = mcp_http_apply(
            &app,
            true,
            "bad host".into(),
            1,
            "read".into(),
            false,
            Vec::new(),
            Vec::new(),
            String::new(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("监听") || err.contains("端口"), "{err}");
        let loaded = AppSettings::load(Some(&store));
        assert!(!loaded.mcp_http.enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ai_helpers_reject_locked_secret_placeholders() {
        let mut settings = AppSettings::default();
        settings.ai.enabled = true;
        settings.ai.base_url = "http://127.0.0.1:1".into();
        settings.ai.api_key = crate::settings::LOCKED_SECRET_PLACEHOLDER.into();
        let err = test_ai(settings.clone()).await.unwrap_err();
        assert!(err.contains("锁定"), "{err}");
        let err = list_ai_models(settings).await.unwrap_err();
        assert!(err.contains("锁定"), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn local_rename_allows_case_only_change() {
        let dir = std::env::temp_dir().join(format!(
            "jsh_case_rename_{}_{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let from = dir.join("foo.txt");
        let to = dir.join("FOO.TXT");
        std::fs::write(&from, b"hello").unwrap();
        local_rename(
            from.to_string_lossy().into_owned(),
            to.to_string_lossy().into_owned(),
        )
        .unwrap();
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(names.iter().any(|n| n == "FOO.TXT"), "names={names:?}");
        assert_eq!(std::fs::read(&to).unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
