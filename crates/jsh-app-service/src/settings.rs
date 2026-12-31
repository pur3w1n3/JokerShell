//! 应用设置：AI 供应商 / MCP 服务器 / 终端偏好，JSON 持久化到 store 配置表
//! （敏感字段 API key 仅存 SQLite config —— 见 docs/00 §4 风险说明：key 属低敏感
//! 云端调用凭证，与 SSH 凭证分层；如需也可迁移至 keyring）。

use jsh_store::AppStore;
use serde::{Deserialize, Serialize};

pub const SETTINGS_KEY: &str = "settings";

fn default_accent() -> String {
    "joker".into()
}

fn default_background() -> String {
    "joker".into()
}

fn default_ui_scale() -> u32 {
    100
}

fn default_ui_font_size() -> u32 {
    13
}

fn default_ui_density() -> String {
    "comfortable".into()
}

fn default_window_opacity() -> u32 {
    100
}

fn default_gfx_resolution() -> String {
    "1600x900".into()
}

fn default_gfx_fps() -> u32 {
    30
}

fn default_gfx_decode() -> String {
    "auto".into()
}

/// RDP 共享目录（驱动器重定向）设置。
///
/// 安全默认：关闭 + 只读。启用会弹风险确认；切到读写必须再次确认。
/// 目录为空时使用 `<应用数据目录>/rdp-share`，且必须是专用小目录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct RdpShareSettings {
    /// 是否建立 rdpdr 驱动器重定向通道（默认关闭）。
    pub enabled: bool,
    /// 共享根目录；空串 = `<应用数据目录>/rdp-share`。
    pub directory: String,
    /// 只读（默认）或读写。读写模式对远端完全可写，UI 必须再次确认。
    pub read_only: bool,
}

impl Default for RdpShareSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            directory: String::new(),
            read_only: true,
        }
    }
}

/// 图形会话规格（RDP 桌面尺寸 + 帧率上限）。
///
/// 分辨率在连接/重连时生效；支持固定档位或跟随窗口（需要 DisplayControl
/// 动态调整，服务器不支持时保持连接时的尺寸）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct GraphicsSettings {
    /// "1280x720" | "1600x900" | "1920x1080" | "window"（跟随窗口）
    pub resolution: String,
    /// 帧率上限（30 / 60；0 = 不限制）。
    pub fps: u32,
    /// 视频解码偏好："auto"（默认）| "gpu" | "cpu"。
    /// 无解码组件或硬件失败时自动回落；"cpu" 强制软件路径。
    #[serde(default = "default_gfx_decode")]
    pub decode: String,
    /// RDP 共享目录（驱动器重定向）：默认关闭 + 只读。
    #[serde(default)]
    pub rdp_share: RdpShareSettings,
}

impl Default for GraphicsSettings {
    fn default() -> Self {
        Self {
            resolution: default_gfx_resolution(),
            fps: default_gfx_fps(),
            decode: default_gfx_decode(),
            rdp_share: RdpShareSettings::default(),
        }
    }
}

impl GraphicsSettings {
    /// 解析实际会话尺寸：固定档位直接映射；跟随窗口用 `viewport`（前端画布区域），
    /// 缺失时退回默认 1600×900。宽高做偶数对齐并钳制在 [640, 4096] × [480, 2304]。
    pub fn resolve(&self, viewport: Option<(u16, u16)>) -> (u16, u16) {
        let raw = match self.resolution.as_str() {
            "1280x720" => (1280, 720),
            "1920x1080" => (1920, 1080),
            "window" => viewport.unwrap_or((1600, 900)),
            _ => (1600, 900),
        };
        (clamp_dim(raw.0, 640, 4096), clamp_dim(raw.1, 480, 2304))
    }

    /// 帧率上限（钳制 1..=120）。
    pub fn fps_limit(&self) -> u32 {
        self.fps.clamp(1, 120)
    }
}

fn clamp_dim(v: u16, min: u16, max: u16) -> u16 {
    // RDP 桌面宽高用偶数更稳妥（部分服务端/编码器要求）。
    (v.clamp(min, max)) & !1
}

/// 自动工具调用（function calling）设置。
///
/// 默认关闭：关闭时 AI 面板保持手动工具调用行为。开启后模型可在
/// 一轮对话里自动请求 MCP 工具，写/危险工具仍需用户在 UI 中确认。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct AutoToolSettings {
    pub enabled: bool,
    /// 最多请求轮数（运行时钳制 1–32）。
    pub max_rounds: u32,
    /// 最多工具调用次数（运行时钳制 1–64）。
    pub max_calls: u32,
}

impl Default for AutoToolSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            max_rounds: 8,
            max_calls: 16,
        }
    }
}

/// AI 供应商配置（OpenAI 兼容端点 + 多协议供应商 + 访问策略）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AiSettings {
    pub enabled: bool,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 附加系统提示（追加到脱敏上下文之后）。
    pub system_prompt: String,
    /// 提示词预设 ID（如 "ops" / "security" / "script" / "windows" / "concise" / ""）。
    #[serde(default)]
    pub prompt_preset: String,
    /// 思考/推理强度（off / low / medium / high）。
    #[serde(default)]
    pub thinking_effort: jsh_ai::ThinkingEffort,
    /// 多协议供应商配置。None = 用上面的旧字段构造 OpenAI 兼容供应商（向后兼容）。
    #[serde(default)]
    pub provider: Option<jsh_ai::AiProviderConfig>,
    /// AI 可访问的主机 / 动作白名单（空白名单 = 不限制）。
    #[serde(default)]
    pub access_policy: jsh_ai::AiAccessPolicy,
    /// 自动工具调用开关与轮数/次数上限。
    #[serde(default)]
    pub auto_tools: AutoToolSettings,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4o-mini".into(),
            system_prompt: String::new(),
            prompt_preset: "ops".into(),
            thinking_effort: jsh_ai::ThinkingEffort::Off,
            provider: None,
            access_policy: jsh_ai::AiAccessPolicy::default(),
            auto_tools: AutoToolSettings::default(),
        }
    }
}

// AiProviderConfig 未实现 PartialEq（内部持有 dyn provider 配置），
// 用序列化后的 JSON 值比较即可满足设置回读一致性检查（selftest ST_SETTINGS）。
impl PartialEq for AiSettings {
    fn eq(&self, other: &Self) -> bool {
        self.enabled == other.enabled
            && self.base_url == other.base_url
            && self.api_key == other.api_key
            && self.model == other.model
            && self.system_prompt == other.system_prompt
            && self.prompt_preset == other.prompt_preset
            && self.thinking_effort == other.thinking_effort
            && self.access_policy == other.access_policy
            && self.auto_tools == other.auto_tools
            && match (&self.provider, &other.provider) {
                (None, None) => true,
                (Some(a), Some(b)) => serde_json::to_value(a).ok() == serde_json::to_value(b).ok(),
                _ => false,
            }
    }
}

/// MCP 服务器配置（stdio 传输）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct McpServerConfig {
    pub id: String,
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
    pub enabled: bool,
    /// 应用启动时自动连接。
    pub auto_start: bool,
    /// 额外的资源访问范围（主机 / 工具黑白名单 / 风险上限）。
    /// None = 不额外限制，仅沿用 ToolPolicy 的既有授权决策。
    #[serde(default)]
    pub scope: Option<jsh_mcp::access::McpResourceScope>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: Default::default(),
            enabled: true,
            auto_start: true,
            scope: None,
        }
    }
}

/// 终端偏好。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalSettings {
    pub font_size: u32,
    pub scrollback: u32,
    /// 终端配色方案 id（前端内置主题库；空 = 默认 joker-dark）。
    pub theme: String,
    /// 终端字体栈（CSS font-family 语法）。空 = 前端默认等宽栈
    /// （Cascadia Code / JetBrains Mono / Consolas + 中文 fallback）。
    #[serde(default)]
    pub font_family: String,
    /// 行高倍数（xterm lineHeight）；前端应用时钳制到 1.0–2.0。
    #[serde(default = "default_line_height")]
    pub line_height: f64,
    /// 光标样式：block / bar / underline（xterm cursorStyle）。
    #[serde(default = "default_cursor_style")]
    pub cursor_style: String,
    /// 粘贴包含换行的多行内容前是否弹出确认提示（默认 true；关闭后静默直接粘贴）。
    #[serde(default = "default_confirm_multiline_paste")]
    pub confirm_multiline_paste: bool,
}

fn default_line_height() -> f64 {
    1.25
}

fn default_cursor_style() -> String {
    "block".into()
}

fn default_confirm_multiline_paste() -> bool {
    true
}

impl Default for TerminalSettings {
    fn default() -> Self {
        Self {
            font_size: 13,
            scrollback: 5000,
            theme: "joker-dark".into(),
            font_family: String::new(),
            line_height: default_line_height(),
            cursor_style: default_cursor_style(),
            confirm_multiline_paste: default_confirm_multiline_paste(),
        }
    }
}

/// 内置 MCP HTTP 服务端配置（运行在当前 GUI 进程内，复用同一客户端状态，无需启动第二个进程）。
/// 强制 Bearer Token 鉴权；Token 加密存放在凭证保险库，不写入本明文 JSON。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct McpHttpSettings {
    /// 是否开启内置 MCP HTTP 服务（默认关闭）。
    pub enabled: bool,
    /// 监听主机地址（默认 "127.0.0.1"；可设为 "0.0.0.0" 或指定网卡 IP）。
    #[serde(default = "default_mcp_http_host")]
    pub host: String,
    /// 监听端口（默认 18923，范围 1024..=65535）。
    #[serde(default = "default_mcp_http_port")]
    pub port: u16,
    /// 授权级别："read"（默认只读）| "write" | "dangerous"。
    #[serde(default = "default_mcp_http_grant_level")]
    pub grant_level: String,
    /// 是否允许访问默认授权目录（调用 MCP 的目录）之外的本机路径（应用自身 data/ 与日志仍始终拒绝）。
    #[serde(default)]
    pub allow_local_fs: bool,
}

fn default_mcp_http_host() -> String {
    "127.0.0.1".into()
}

fn default_mcp_http_port() -> u16 {
    18923
}

fn default_mcp_http_grant_level() -> String {
    "read".into()
}

impl Default for McpHttpSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            host: default_mcp_http_host(),
            port: default_mcp_http_port(),
            grant_level: default_mcp_http_grant_level(),
            allow_local_fs: false,
        }
    }
}

/// 全局审计日志开关（传输日志 / 命令行日志）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct LoggingSettings {
    /// 总开关；关闭后两类日志均不写入。
    pub enabled: bool,
    /// 记录所有上传/下载（本地路径 ↔ 目标路径 + 主机名/IP + 时间戳）。
    pub transfer_log: bool,
    /// 记录所有终端命令与回显（主机名/IP + 时间戳）。
    pub command_log: bool,
}

impl Default for LoggingSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            transfer_log: true,
            command_log: true,
        }
    }
}

/// 会话结束清理：本机侧 + 服务端自动清理（auto-cleanup）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct CleanupSettings {
    /// 总开关：会话结束时按本设置清理该会话的本机痕迹。
    pub enabled: bool,
    /// 删除该会话写入的全局审计日志行（commands.log / transfers.log）。
    pub purge_audit: bool,
    /// **服务端自动清理**：SSH 会话关闭时自动擦除目标侧本次登录记录
    /// （utmp/wtmp/btmp/lastlog/auth 中本会话条目），不做持久配置变更。
    /// 需要目标上 root 或 `sudo -n`（NOPASSWD）；不满足时自动跳过（debug 日志）。
    /// 字段级 default：旧配置缺失该字段时视为开启。
    #[serde(default = "default_server_cleanup")]
    pub server: bool,
}

impl Default for CleanupSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            purge_audit: true,
            server: default_server_cleanup(),
        }
    }
}

impl CleanupSettings {
    /// 本会话是否应执行服务端自动清理：连接级「登录即清」优先，
    /// 否则沿用全局总开关 + 服务端子开关。全局设置仍是其它会话的默认。
    pub fn server_cleanup_active(&self, login_cleanup: bool) -> bool {
        login_cleanup || (self.enabled && self.server)
    }
}

fn default_server_cleanup() -> bool {
    // 自动清理是本产品对演练节奏的默认承诺：开关关闭只是「不擦」，不是默认隐藏。
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    pub ai: AiSettings,
    pub mcp_servers: Vec<McpServerConfig>,
    pub terminal: TerminalSettings,
    pub logging: LoggingSettings,
    /// 会话结束清理（本机侧 purge + 服务端自动清理）。
    pub cleanup: CleanupSettings,
    /// UI accent preset id; legacy/missing values fall back to "joker".
    #[serde(default = "default_accent")]
    pub accent: String,
    /// UI background preset id; legacy/missing values fall back to "joker" (dark).
    #[serde(default = "default_background")]
    pub background: String,
    /// 界面缩放百分比（90/100/110/125…）：前端经 Tauri Webview zoom 应用，
    /// 不可用时退回 CSS zoom。缺失/旧配置按 100%。
    #[serde(default = "default_ui_scale")]
    pub ui_scale: u32,
    /// 界面字号（px，前端钳制 11–16）：只缩放文字 type scale，不改变控件与间距；
    /// 与 `ui_scale`（整体缩放）相互独立。缺失/旧配置按 13。
    #[serde(default = "default_ui_font_size")]
    pub ui_font_size: u32,
    /// 全局界面密度："comfortable"（默认）| "compact"。
    /// 前端在根节点写 data-density，并通过 CSS 变量收紧行高与内边距。
    #[serde(default = "default_ui_density")]
    pub ui_density: String,
    /// Whole-window opacity percentage (40-100, 100 = opaque).
    #[serde(default = "default_window_opacity")]
    pub window_opacity: u32,
    /// 图形会话规格（分辨率档位 + 帧率上限）。
    pub graphics: GraphicsSettings,
    /// MCP 服务端授权的连接标签/分组范围（用于生成 `--mcp-allow tag:<名称>`，空 = 不限）。
    #[serde(default)]
    pub mcp_allowed_tags: Vec<String>,
    /// MCP 服务端授权的 IP / 主机 / 连接别名范围（用于生成 `--mcp-allow host:<值>`，与标签取并集）。
    #[serde(default)]
    pub mcp_allowed_hosts: Vec<String>,
    /// MCP 本机文件工具的默认工作目录（空 = 使用系统临时目录下的 JokerShell_TmpData）。
    /// 客户端 roots/list 与 `JSH_MCP_LOCAL_ROOT` 仍优先；显式值必须是绝对路径。
    #[serde(default)]
    pub mcp_local_root: String,
    /// 内置 MCP HTTP 服务配置（复用当前 GUI 进程，强制 Bearer Auth）。
    #[serde(default)]
    pub mcp_http: McpHttpSettings,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            ai: AiSettings::default(),
            mcp_servers: Vec::new(),
            terminal: TerminalSettings::default(),
            logging: LoggingSettings::default(),
            cleanup: CleanupSettings::default(),
            accent: "joker".into(),
            background: "joker".into(),
            ui_scale: default_ui_scale(),
            ui_font_size: default_ui_font_size(),
            ui_density: default_ui_density(),
            window_opacity: default_window_opacity(),
            graphics: GraphicsSettings::default(),
            mcp_allowed_tags: Vec::new(),
            mcp_allowed_hosts: Vec::new(),
            mcp_local_root: String::new(),
            mcp_http: McpHttpSettings::default(),
        }
    }
}

pub(crate) const SETTINGS_SECRET_PREFIX: &str = "jokershell:settings:";
pub(crate) const AI_API_KEY_REF: &str = "jokershell:settings:ai:api_key";
pub(crate) const AI_PROVIDER_KEY_REF: &str = "jokershell:settings:ai:provider:api_key";

/// 凭证后端锁定/不可用时的占位符：让 UI 在回传设置时能区分
/// 「未能读取（未知）」与「用户主动清空」，避免把锁定态误当成清空密钥。
/// 该值永不作为真实密钥使用，也不会写入持久化 JSON。
pub const LOCKED_SECRET_PLACEHOLDER: &str = "\u{0}jokershell:secret-locked";

/// 设置加载时的凭证后端状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsCredentialStatus {
    Available,
    Locked,
    Unavailable(String),
}

/// `AppSettings::load_report` 的完整结果：同时返回设置与凭证读取状态。
#[derive(Debug, Clone)]
pub struct SettingsLoadReport {
    pub settings: AppSettings,
    pub credential_status: SettingsCredentialStatus,
    /// 因锁定/后端故障而无法读取的敏感设置引用。
    pub unreadable_refs: Vec<String>,
    /// 仍以旧版明文形式留在设置 JSON 中的敏感字段引用（未迁移/待解锁迁移）。
    pub legacy_plaintext_refs: Vec<String>,
}

impl SettingsLoadReport {
    pub fn credentials_available(&self) -> bool {
        self.credential_status == SettingsCredentialStatus::Available
    }
    pub fn is_locked(&self) -> bool {
        self.credential_status == SettingsCredentialStatus::Locked
    }
}

fn is_locked_placeholder(value: &str) -> bool {
    value == LOCKED_SECRET_PLACEHOLDER
}

fn sha256_tag(parts: &[&[u8]]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(20);
    for b in digest.iter().take(10) {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// 为 MCP 服务器生成稳定、唯一的引用片段：
/// - 有 `id` 时按 id 稳定映射（改名/改参数不变）；
/// - 空 id 时按 name/command/args/env 键/scope 生成稳定指纹，重复项再加序号，
///   不再依赖可变数组下标。
fn mcp_server_tags(servers: &[McpServerConfig]) -> Vec<String> {
    use std::collections::HashMap;
    let mut seen: HashMap<String, usize> = HashMap::new();
    servers
        .iter()
        .map(|s| {
            let base = if !s.id.trim().is_empty() {
                format!(
                    "id-{}",
                    sha256_tag(&[b"id", s.id.trim().as_bytes()])
                )
            } else {
                let mut parts: Vec<Vec<u8>> = vec![
                    b"auto".to_vec(),
                    s.name.as_bytes().to_vec(),
                    s.command.as_bytes().to_vec(),
                ];
                for arg in &s.args {
                    parts.push(arg.as_bytes().to_vec());
                }
                let env_keys: Vec<&str> = s.env.keys().map(String::as_str).collect();
                parts.push(env_keys.join("\u{1f}").into_bytes());
                if let Some(scope) = &s.scope {
                    parts.push(serde_json::to_vec(scope).unwrap_or_default());
                }
                let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
                format!("auto-{}", sha256_tag(&refs))
            };
            let count = seen.entry(base.clone()).or_insert(0);
            let tag = if *count == 0 {
                base.clone()
            } else {
                format!("{base}-{}", *count)
            };
            *count += 1;
            tag
        })
        .collect()
}

fn mcp_env_ref_for_tag(server_tag: &str, var: &str) -> String {
    format!(
        "{SETTINGS_SECRET_PREFIX}mcp:{server_tag}:env:{}",
        sha256_tag(&[b"var", var.as_bytes()])
    )
}

/// 旧版单个 JSON 环境变量映射的凭证引用（兼容读取/迁移/清理）。
pub(crate) fn legacy_mcp_env_ref(id: &str, idx: usize) -> String {
    if id.trim().is_empty() {
        format!("{SETTINGS_SECRET_PREFIX}mcp:idx-{idx}:env")
    } else {
        format!("{SETTINGS_SECRET_PREFIX}mcp:{id}:env")
    }
}

fn provider_api_key(settings: &AppSettings) -> &str {
    match &settings.ai.provider {
        Some(jsh_ai::AiProviderConfig::OpenAI(c)) => c.api_key.as_str(),
        Some(jsh_ai::AiProviderConfig::Anthropic(c)) => c.api_key.as_str(),
        _ => "",
    }
}

fn provider_supports_key(provider: &Option<jsh_ai::AiProviderConfig>) -> bool {
    matches!(
        provider,
        Some(jsh_ai::AiProviderConfig::OpenAI(_))
            | Some(jsh_ai::AiProviderConfig::Anthropic(_))
    )
}

/// 列出设置 JSON 可能引用的全部设置类凭证引用（含旧版 MCP 合并映射引用）。
pub(crate) fn settings_secret_refs_for(settings: &AppSettings) -> Vec<String> {
    let mut refs = vec![AI_API_KEY_REF.to_string(), AI_PROVIDER_KEY_REF.to_string()];
    let tags = mcp_server_tags(&settings.mcp_servers);
    for (idx, server) in settings.mcp_servers.iter().enumerate() {
        refs.push(legacy_mcp_env_ref(&server.id, idx));
        for key in server.env.keys() {
            refs.push(mcp_env_ref_for_tag(&tags[idx], key));
        }
    }
    refs.sort();
    refs.dedup();
    refs
}

pub(crate) fn settings_secret_refs_for_raw(raw: &str) -> Vec<String> {
    match serde_json::from_str::<AppSettings>(raw) {
        Ok(settings) => settings_secret_refs_for(&settings),
        Err(_) => vec![AI_API_KEY_REF.to_string(), AI_PROVIDER_KEY_REF.to_string()],
    }
}

enum SecretRead {
    Value(String),
    Missing,
    Unavailable { locked: bool, detail: String },
}

fn read_secret(s: &AppStore, key: &str) -> SecretRead {
    match s.lookup_credential(&jsh_core::CredentialRef::new(key.to_string())) {
        jsh_store::CredentialLookup::Found(cred) => match cred.secret {
            jsh_core::Secret::Password(p) if !p.is_empty() => SecretRead::Value(p),
            _ => SecretRead::Missing,
        },
        jsh_store::CredentialLookup::Missing => SecretRead::Missing,
        jsh_store::CredentialLookup::Locked => SecretRead::Unavailable {
            locked: true,
            detail: "凭证保险库未解锁".to_string(),
        },
        jsh_store::CredentialLookup::Unavailable(detail) => {
            SecretRead::Unavailable { locked: false, detail }
        }
    }
}

fn has_plaintext_secrets(settings: &AppSettings) -> bool {
    let nonempty = |v: &str| !v.trim().is_empty() && !is_locked_placeholder(v);
    nonempty(&settings.ai.api_key)
        || nonempty(provider_api_key(settings))
        || settings
            .mcp_servers
            .iter()
            .any(|s| s.env.values().any(|v| nonempty(v)))
}

struct StatusTracker {
    locked: bool,
    unavailable: Option<String>,
    unreadable_refs: Vec<String>,
    legacy_plaintext_refs: Vec<String>,
}

impl StatusTracker {
    fn new() -> Self {
        Self {
            locked: false,
            unavailable: None,
            unreadable_refs: Vec::new(),
            legacy_plaintext_refs: Vec::new(),
        }
    }
    fn note_unavailable(&mut self, key: &str, locked: bool, detail: String) {
        self.unreadable_refs.push(key.to_string());
        if locked {
            self.locked = true;
        } else if self.unavailable.is_none() {
            self.unavailable = Some(detail);
        }
    }
    fn status(&self) -> SettingsCredentialStatus {
        if self.locked {
            SettingsCredentialStatus::Locked
        } else if let Some(detail) = &self.unavailable {
            SettingsCredentialStatus::Unavailable(detail.clone())
        } else {
            SettingsCredentialStatus::Available
        }
    }
}

/// 一次性迁移设置 JSON 中的旧版明文密钥（AI key/provider key/MCP env 明文）
/// 以及旧版 MCP 合并 env 映射到逐项凭证引用。凭证后端锁定/不可用时返回 Err，
/// 绝不丢弃/清空任何密钥；下次解锁后可重试。
pub fn migrate_legacy_settings_secrets(store: &AppStore) -> Result<usize, String> {
    let raw = match store.get_raw(SETTINGS_KEY) {
        Some(r) => r,
        None => return Ok(0),
    };
    let settings: AppSettings = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(_) => return Ok(0),
    };
    let plaintext_present = has_plaintext_secrets(&settings);
    // 探测凭证后端是否可用（即使没有明文，也要探测旧 MCP 引用是否需要迁移）。
    if let SecretRead::Unavailable { detail, .. } = read_secret(store, AI_API_KEY_REF) {
        if plaintext_present {
            return Err(format!("凭证存储当前不可用（{detail}），暂不迁移设置明文密钥"));
        }
        // 仍尝试检查旧 MCP 映射引用；锁定/不可用则跳过等待下次解锁。
        return Ok(0);
    }

    let tags = mcp_server_tags(&settings.mcp_servers);
    let mut writes: Vec<(String, String)> = Vec::new();
    let mut legacy_refs_to_delete: Vec<String> = Vec::new();
    let mut changed = 0usize;
    let mut sanitized = settings.clone();

    let nonempty = |v: &str| !v.trim().is_empty() && !is_locked_placeholder(v);

    // AI 顶层 key
    if nonempty(&settings.ai.api_key) {
        match read_secret(store, AI_API_KEY_REF) {
            SecretRead::Missing => writes.push((AI_API_KEY_REF.to_string(), settings.ai.api_key.clone())),
            SecretRead::Value(_) => {}
            SecretRead::Unavailable { detail, .. } => {
                return Err(format!("凭证存储当前不可用（{detail}）"));
            }
        }
        sanitized.ai.api_key.clear();
        changed += 1;
    } else if is_locked_placeholder(&sanitized.ai.api_key) {
        sanitized.ai.api_key.clear();
    }

    // provider key
    let provider_key = provider_api_key(&settings).to_string();
    if nonempty(&provider_key) {
        match read_secret(store, AI_PROVIDER_KEY_REF) {
            SecretRead::Missing => writes.push((AI_PROVIDER_KEY_REF.to_string(), provider_key.clone())),
            SecretRead::Value(_) => {}
            SecretRead::Unavailable { detail, .. } => {
                return Err(format!("凭证存储当前不可用（{detail}）"));
            }
        }
        match sanitized.ai.provider.as_mut() {
            Some(jsh_ai::AiProviderConfig::OpenAI(c)) => c.api_key.clear(),
            Some(jsh_ai::AiProviderConfig::Anthropic(c)) => c.api_key.clear(),
            _ => {}
        }
        changed += 1;
    } else {
        match sanitized.ai.provider.as_mut() {
            Some(jsh_ai::AiProviderConfig::OpenAI(c)) => {
                if is_locked_placeholder(&c.api_key) {
                    c.api_key.clear();
                }
            }
            Some(jsh_ai::AiProviderConfig::Anthropic(c)) => {
                if is_locked_placeholder(&c.api_key) {
                    c.api_key.clear();
                }
            }
            _ => {}
        }
    }

    // MCP env
    for idx in 0..settings.mcp_servers.len() {
        let server = &settings.mcp_servers[idx];
        let legacy_ref = legacy_mcp_env_ref(&server.id, idx);
        let legacy_map = match read_secret(store, &legacy_ref) {
            SecretRead::Value(raw) => {
                serde_json::from_str::<std::collections::BTreeMap<String, String>>(&raw).ok()
            }
            SecretRead::Missing => None,
            SecretRead::Unavailable { detail, .. } => {
                if has_plaintext_secrets(&settings) {
                    return Err(format!("凭证存储当前不可用（{detail}）"));
                }
                return Ok(0);
            }
        };
        let mut source: std::collections::BTreeMap<String, String> = legacy_map.clone().unwrap_or_else(|| server.env.clone());
        // 保留 JSON 中已有的 env 键（新格式以空值保留键名）
        for k in server.env.keys() {
            source.entry(k.clone()).or_insert_with(String::new);
        }
        let mut sanitized_env: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        let mut wrote_any = false;
        for (var, value) in &source {
            if nonempty(value) {
                let new_ref = mcp_env_ref_for_tag(&tags[idx], var);
                match read_secret(store, &new_ref) {
                    SecretRead::Missing => writes.push((new_ref, value.clone())),
                    SecretRead::Value(_) => {}
                    SecretRead::Unavailable { detail, .. } => {
                        return Err(format!("凭证存储当前不可用（{detail}）"));
                    }
                }
                sanitized_env.insert(var.clone(), String::new());
                wrote_any = true;
            } else {
                sanitized_env.insert(var.clone(), String::new());
            }
        }
        if legacy_map.is_some() {
            legacy_refs_to_delete.push(legacy_ref);
            wrote_any = true;
        }
        if wrote_any {
            sanitized.mcp_servers[idx].env = sanitized_env;
            changed += 1;
        }
    }

    if changed == 0 && legacy_refs_to_delete.is_empty() {
        return Ok(0);
    }

    // 1) 先写新引用（全部成功后才改 JSON / 删旧引用）
    for (key, value) in &writes {
        store
            .put_credential(
                &jsh_core::CredentialRef::new(key.clone()),
                &jsh_core::Credential {
                    username: "settings".into(),
                    secret: jsh_core::Secret::Password(value.clone()),
                },
            )
            .map_err(|e| format!("迁移设置敏感字段失败（{key}）: {e}"))?;
    }
    // 2) 再原子替换设置 JSON（清掉明文/保留键名）
    let new_raw = serde_json::to_string(&sanitized).map_err(|e| e.to_string())?;
    store
        .set_raw(SETTINGS_KEY, &new_raw)
        .map_err(|e| format!("保存设置迁移结果失败: {e}"))?;
    // 3) 最后清理旧版合并映射引用（尽力而为，失败下次重试）
    for key in &legacy_refs_to_delete {
        if let Err(e) = store.delete_credential(&jsh_core::CredentialRef::new(key.clone())) {
            tracing::warn!("清理旧版 MCP 环境变量凭据失败（{key}）: {e}");
        }
    }
    Ok(changed.max(writes.len()))
}

/// 清理凭证存储中不再被当前设置引用的 `jokershell:settings:*` 孤儿密钥
/// （删除服务器/改名/旧索引键残留）。仅对可枚举后端（如保险库）有效；
/// 凭证后端锁定/不可用时返回 0，绝不误删。
pub fn cleanup_orphan_settings_secrets(store: &AppStore) -> usize {
    let Some(raw) = store.get_raw(SETTINGS_KEY) else {
        return 0;
    };
    let settings: AppSettings = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(_) => return 0,
    };
    if matches!(
        read_secret(store, AI_API_KEY_REF),
        SecretRead::Unavailable { .. }
    ) {
        return 0;
    }
    let mut active: std::collections::HashSet<String> = std::collections::HashSet::new();
    active.insert(AI_API_KEY_REF.to_string());
    if provider_supports_key(&settings.ai.provider) {
        active.insert(AI_PROVIDER_KEY_REF.to_string());
    }
    let tags = mcp_server_tags(&settings.mcp_servers);
    for (idx, server) in settings.mcp_servers.iter().enumerate() {
        // 保留当前服务器的旧合并引用，避免在旧格式尚未转换时误删其 MCP env。
        active.insert(legacy_mcp_env_ref(&server.id, idx));
        for key in server.env.keys() {
            active.insert(mcp_env_ref_for_tag(&tags[idx], key));
        }
    }
    let refs = match store.list_credentials() {
        Ok(r) => r,
        Err(_) => return 0,
    };
    let mut removed = 0usize;
    for r in refs {
        let rs = r.as_str();
        if !rs.starts_with(SETTINGS_SECRET_PREFIX) || active.contains(rs) {
            continue;
        }
        if let Err(e) = store.delete_credential(&r) {
            tracing::warn!("清理孤儿设置凭据失败（{rs}）: {e}");
        } else {
            removed += 1;
        }
    }
    removed
}

impl AppSettings {
    /// 兼容旧调用：从 store 读取设置（凭证后端锁定时敏感字段填充
    /// [`LOCKED_SECRET_PLACEHOLDER`]，旧版明文仍保留以等待解锁后迁移）。
    /// 需要区分“没有密钥/已锁定/后端故障”的调用方请使用 [`Self::load_report`]。
    pub fn load(store: Option<&AppStore>) -> Self {
        Self::load_report(store).settings
    }

    /// 带凭证状态的加载：区分锁定/不可用与“确实没有密钥”，并自动迁移
    /// 旧版明文设置（仅在凭证后端可用时）。
    pub fn load_report(store: Option<&AppStore>) -> SettingsLoadReport {
        let Some(s) = store else {
            return SettingsLoadReport {
                settings: Self::default(),
                credential_status: SettingsCredentialStatus::Available,
                unreadable_refs: Vec::new(),
                legacy_plaintext_refs: Vec::new(),
            };
        };
        let Some(mut raw) = s.get_raw(SETTINGS_KEY) else {
            return SettingsLoadReport {
                settings: Self::default(),
                credential_status: SettingsCredentialStatus::Available,
                unreadable_refs: Vec::new(),
                legacy_plaintext_refs: Vec::new(),
            };
        };
        let mut settings: AppSettings = serde_json::from_str(&raw).unwrap_or_default();
        if has_plaintext_secrets(&settings) {
            if migrate_legacy_settings_secrets(s).is_ok() {
                if let Some(new_raw) = s.get_raw(SETTINGS_KEY) {
                    raw = new_raw;
                    settings = serde_json::from_str(&raw).unwrap_or_default();
                }
            }
        }
        let mut tracker = StatusTracker::new();
        let nonempty = |v: &str| !v.trim().is_empty() && !is_locked_placeholder(v);

        // AI 顶层 key
        match read_secret(s, AI_API_KEY_REF) {
            SecretRead::Value(key) => settings.ai.api_key = key,
            SecretRead::Missing => {
                if nonempty(&settings.ai.api_key) {
                    tracker.legacy_plaintext_refs.push(AI_API_KEY_REF.to_string());
                }
            }
            SecretRead::Unavailable { locked, detail } => {
                tracker.note_unavailable(AI_API_KEY_REF, locked, detail);
                if !nonempty(&settings.ai.api_key) {
                    settings.ai.api_key = LOCKED_SECRET_PLACEHOLDER.to_string();
                } else {
                    tracker.legacy_plaintext_refs.push(AI_API_KEY_REF.to_string());
                }
            }
        }

        // provider key（仅 OpenAI/Anthropic 使用；其它类型不强行填充占位符）
        let current_provider_uses_key = provider_supports_key(&settings.ai.provider);
        match read_secret(s, AI_PROVIDER_KEY_REF) {
            SecretRead::Value(key) => {
                if current_provider_uses_key {
                    match settings.ai.provider.as_mut() {
                        Some(jsh_ai::AiProviderConfig::OpenAI(c)) => c.api_key = key,
                        Some(jsh_ai::AiProviderConfig::Anthropic(c)) => c.api_key = key,
                        _ => {}
                    }
                }
            }
            SecretRead::Missing => {
                if current_provider_uses_key && nonempty(provider_api_key(&settings)) {
                    tracker
                        .legacy_plaintext_refs
                        .push(AI_PROVIDER_KEY_REF.to_string());
                }
            }
            SecretRead::Unavailable { locked, detail } => {
                if current_provider_uses_key {
                    tracker.note_unavailable(AI_PROVIDER_KEY_REF, locked, detail);
                    let existing_nonempty = nonempty(provider_api_key(&settings));
                    if existing_nonempty {
                        tracker
                            .legacy_plaintext_refs
                            .push(AI_PROVIDER_KEY_REF.to_string());
                    } else {
                        match settings.ai.provider.as_mut() {
                            Some(jsh_ai::AiProviderConfig::OpenAI(c)) => {
                                c.api_key = LOCKED_SECRET_PLACEHOLDER.to_string()
                            }
                            Some(jsh_ai::AiProviderConfig::Anthropic(c)) => {
                                c.api_key = LOCKED_SECRET_PLACEHOLDER.to_string()
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        // MCP env
        let tags = mcp_server_tags(&settings.mcp_servers);
        for idx in 0..settings.mcp_servers.len() {
            let tag = tags[idx].clone();
            let keys: Vec<String> = settings.mcp_servers[idx].env.keys().cloned().collect();
            for var in keys {
                let key = mcp_env_ref_for_tag(&tag, &var);
                let existing = settings.mcp_servers[idx]
                    .env
                    .get(&var)
                    .cloned()
                    .unwrap_or_default();
                match read_secret(s, &key) {
                    SecretRead::Value(v) => {
                        settings.mcp_servers[idx].env.insert(var, v);
                    }
                    SecretRead::Missing => {
                        if nonempty(&existing) {
                            tracker.legacy_plaintext_refs.push(key);
                        }
                    }
                    SecretRead::Unavailable { locked, detail } => {
                        tracker.note_unavailable(&key, locked, detail);
                        if nonempty(&existing) {
                            tracker.legacy_plaintext_refs.push(key);
                        } else {
                            settings.mcp_servers[idx]
                                .env
                                .insert(var, LOCKED_SECRET_PLACEHOLDER.to_string());
                        }
                    }
                }
            }
            let legacy_ref = legacy_mcp_env_ref(&settings.mcp_servers[idx].id, idx);
            match read_secret(s, &legacy_ref) {
                SecretRead::Value(raw_env) => {
                    if let Ok(env) = serde_json::from_str::<
                        std::collections::BTreeMap<String, String>,
                    >(&raw_env)
                    {
                        for (var, value) in env {
                            if !value.is_empty() {
                                settings.mcp_servers[idx].env.insert(var, value);
                            }
                        }
                    }
                }
                SecretRead::Missing => {}
                SecretRead::Unavailable { locked, detail } => {
                    tracker.note_unavailable(&legacy_ref, locked, detail);
                }
            }
        }

        SettingsLoadReport {
            settings,
            credential_status: tracker.status(),
            unreadable_refs: tracker.unreadable_refs,
            legacy_plaintext_refs: tracker.legacy_plaintext_refs,
        }
    }

    /// 是否包含因凭证后端锁定/不可用而留下的占位符。
    pub fn has_locked_secret_placeholders(&self) -> bool {
        is_locked_placeholder(&self.ai.api_key)
            || is_locked_placeholder(provider_api_key(self))
            || self
                .mcp_servers
                .iter()
                .any(|s| s.env.values().any(|v| is_locked_placeholder(v)))
    }

    /// 供运行时使用：把锁定占位符替换为空串，避免把占位符当真实密钥发送。
    pub fn without_locked_placeholders(mut self) -> Self {
        if is_locked_placeholder(&self.ai.api_key) {
            self.ai.api_key.clear();
        }
        match self.ai.provider.as_mut() {
            Some(jsh_ai::AiProviderConfig::OpenAI(c)) => {
                if is_locked_placeholder(&c.api_key) {
                    c.api_key.clear();
                }
            }
            Some(jsh_ai::AiProviderConfig::Anthropic(c)) => {
                if is_locked_placeholder(&c.api_key) {
                    c.api_key.clear();
                }
            }
            _ => {}
        }
        for server in &mut self.mcp_servers {
            for value in server.env.values_mut() {
                if is_locked_placeholder(value) {
                    value.clear();
                }
            }
        }
        self
    }

    /// 保存到 store：AI API key、provider key、MCP server env 逐项写入凭证存储，
    /// 配置 JSON 只保留非敏感字段与 MCP env 键名（值清空）。
    ///
    /// 关键安全语义：
    /// - 锁定/不可用后端：占位符原样跳过（不破坏已有密钥）；试图清空/改写真实密钥
    ///   时返回明确错误，而不是假装成功；
    /// - 其它设置仍可正常保存（旧版明文密钥在锁定时保留在 JSON 中等待解锁迁移）；
    /// - 新凭证全部写入且设置 JSON 成功落盘后，才清理被移除/改名的旧引用。
    pub fn save(&self, store: Option<&AppStore>) -> Result<(), String> {
        let Some(s) = store else {
            return Err("未启用持久化存储".into());
        };
        let prev_raw = s.get_raw(SETTINGS_KEY);
        let prev: Option<AppSettings> = prev_raw
            .as_deref()
            .and_then(|r| serde_json::from_str(r).ok());

        let mut sanitized = self.clone();
        let mut puts: Vec<(String, String)> = Vec::new();
        let mut explicit_deletes: Vec<String> = Vec::new();
        let mut active_refs: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        #[derive(Debug)]
        enum SecretPlan {
            PreservePlaintext,
            UnchangedExisting,
            None,
            Put(String),
            Delete,
        }

        fn plan_secret(
            s: &AppStore,
            key: &str,
            incoming: &str,
            prev_plain: &str,
        ) -> Result<SecretPlan, String> {
            if is_locked_placeholder(incoming) {
                return Ok(SecretPlan::UnchangedExisting);
            }
            match read_secret(s, key) {
                SecretRead::Value(existing) => {
                    if incoming.trim().is_empty() {
                        Ok(SecretPlan::Delete)
                    } else if existing == incoming {
                        Ok(SecretPlan::UnchangedExisting)
                    } else {
                        Ok(SecretPlan::Put(incoming.to_string()))
                    }
                }
                SecretRead::Missing => {
                    if incoming.trim().is_empty() {
                        Ok(SecretPlan::None)
                    } else {
                        Ok(SecretPlan::Put(incoming.to_string()))
                    }
                }
                SecretRead::Unavailable { detail, .. } => {
                    if !incoming.trim().is_empty() {
                        if !prev_plain.is_empty() && incoming == prev_plain {
                            Ok(SecretPlan::PreservePlaintext)
                        } else {
                            Err(format!(
                                "凭证存储当前不可用（{detail}），无法保存敏感设置（{key}）；请先解锁/恢复凭证后端后重试"
                            ))
                        }
                    } else if !prev_plain.is_empty() {
                        Err(format!(
                            "凭证存储当前不可用（{detail}），无法清除敏感设置（{key}）；请先解锁后重试"
                        ))
                    } else {
                        Err(format!(
                            "凭证存储当前不可用（{detail}），无法确认是否清空敏感设置（{key}）；请先解锁后重试"
                        ))
                    }
                }
            }
        }

        // ── AI 顶层 key ──
        {
            let prev_plain = prev
                .as_ref()
                .map(|p| p.ai.api_key.as_str())
                .filter(|v| !v.trim().is_empty() && !is_locked_placeholder(v))
                .unwrap_or("");
            let incoming = self.ai.api_key.as_str();
            match plan_secret(s, AI_API_KEY_REF, incoming, prev_plain)? {
                SecretPlan::PreservePlaintext => {
                    active_refs.insert(AI_API_KEY_REF.to_string());
                    // 保留明文在 JSON 中等待解锁迁移
                }
                SecretPlan::UnchangedExisting => {
                    active_refs.insert(AI_API_KEY_REF.to_string());
                    sanitized.ai.api_key.clear();
                }
                SecretPlan::None => {
                    sanitized.ai.api_key.clear();
                }
                SecretPlan::Put(v) => {
                    puts.push((AI_API_KEY_REF.to_string(), v));
                    active_refs.insert(AI_API_KEY_REF.to_string());
                    sanitized.ai.api_key.clear();
                }
                SecretPlan::Delete => {
                    explicit_deletes.push(AI_API_KEY_REF.to_string());
                    sanitized.ai.api_key.clear();
                }
            }
        }

        // ── provider key ──
        {
            let prev_plain = prev
                .as_ref()
                .map(provider_api_key)
                .filter(|v| !v.trim().is_empty() && !is_locked_placeholder(v))
                .unwrap_or("")
                .to_string();
            let incoming = provider_api_key(self).to_string();
            let now_uses_key = provider_supports_key(&self.ai.provider);
            let prev_uses_key = prev
                .as_ref()
                .map(|p| provider_supports_key(&p.ai.provider))
                .unwrap_or(false);
            match sanitized.ai.provider.as_mut() {
                Some(jsh_ai::AiProviderConfig::OpenAI(c)) => c.api_key.clear(),
                Some(jsh_ai::AiProviderConfig::Anthropic(c)) => c.api_key.clear(),
                _ => {}
            }
            if now_uses_key || prev_uses_key || !prev_plain.is_empty() {
                match plan_secret(s, AI_PROVIDER_KEY_REF, &incoming, &prev_plain)? {
                    SecretPlan::PreservePlaintext => {
                        active_refs.insert(AI_PROVIDER_KEY_REF.to_string());
                        match sanitized.ai.provider.as_mut() {
                            Some(jsh_ai::AiProviderConfig::OpenAI(c)) => {
                                c.api_key = incoming.clone()
                            }
                            Some(jsh_ai::AiProviderConfig::Anthropic(c)) => {
                                c.api_key = incoming.clone()
                            }
                            _ => {}
                        }
                    }
                    SecretPlan::UnchangedExisting => {
                        active_refs.insert(AI_PROVIDER_KEY_REF.to_string());
                    }
                    SecretPlan::None => {}
                    SecretPlan::Put(v) => {
                        puts.push((AI_PROVIDER_KEY_REF.to_string(), v));
                        active_refs.insert(AI_PROVIDER_KEY_REF.to_string());
                    }
                    SecretPlan::Delete => {
                        explicit_deletes.push(AI_PROVIDER_KEY_REF.to_string());
                    }
                }
            }
        }

        // ── MCP env（逐变量引用，避免单条合并 map 超过 keyring 大小限制）──
        let tags = mcp_server_tags(&self.mcp_servers);
        for idx in 0..self.mcp_servers.len() {
            let server = &self.mcp_servers[idx];
            let tag = tags[idx].clone();
            let prev_server = prev.as_ref().and_then(|p| {
                if !server.id.trim().is_empty() {
                    p.mcp_servers
                        .iter()
                        .find(|old| old.id.trim() == server.id.trim())
                } else {
                    p.mcp_servers.get(idx)
                }
            });
            let mut sanitized_env: std::collections::BTreeMap<String, String> =
                std::collections::BTreeMap::new();
            for (var, value) in &server.env {
                let key = mcp_env_ref_for_tag(&tag, var);
                let prev_plain = prev_server
                    .and_then(|old| old.env.get(var))
                    .map(String::as_str)
                    .filter(|v| !v.trim().is_empty() && !is_locked_placeholder(v))
                    .unwrap_or("");
                match plan_secret(s, &key, value, prev_plain)? {
                    SecretPlan::PreservePlaintext => {
                        active_refs.insert(key);
                        sanitized_env.insert(var.clone(), value.clone());
                    }
                    SecretPlan::UnchangedExisting => {
                        active_refs.insert(key);
                        sanitized_env.insert(var.clone(), String::new());
                    }
                    SecretPlan::None => {}
                    SecretPlan::Put(v) => {
                        puts.push((key.clone(), v));
                        active_refs.insert(key);
                        sanitized_env.insert(var.clone(), String::new());
                    }
                    SecretPlan::Delete => {
                        explicit_deletes.push(key);
                    }
                }
            }
            sanitized.mcp_servers[idx].env = sanitized_env;
        }

        // 明确被移除的 MCP 服务器/环境变量：其旧密钥属于「主动清除」，
        // 凭证后端锁定时必须显式失败，不能假装成功留下孤儿。
        if let Some(prev_settings) = &prev {
            let prev_tags = mcp_server_tags(&prev_settings.mcp_servers);
            let mut removed_refs: Vec<String> = Vec::new();
            for (pidx, prev_server) in prev_settings.mcp_servers.iter().enumerate() {
                let still_present = self.mcp_servers.iter().find(|cur| {
                    if !prev_server.id.trim().is_empty() {
                        cur.id.trim() == prev_server.id.trim()
                    } else {
                        cur.id.trim().is_empty()
                            && cur.name == prev_server.name
                            && cur.command == prev_server.command
                            && cur.args == prev_server.args
                            && cur.env.keys().eq(prev_server.env.keys())
                    }
                });
                match still_present {
                    Some(cur) => {
                        for key in prev_server.env.keys() {
                            if !cur.env.contains_key(key) {
                                removed_refs.push(mcp_env_ref_for_tag(&prev_tags[pidx], key));
                            }
                        }
                    }
                    None => {
                        for key in prev_server.env.keys() {
                            removed_refs.push(mcp_env_ref_for_tag(&prev_tags[pidx], key));
                        }
                        removed_refs.push(legacy_mcp_env_ref(&prev_server.id, pidx));
                    }
                }
            }
            removed_refs.sort();
            removed_refs.dedup();
            for key in removed_refs {
                match read_secret(s, &key) {
                    SecretRead::Value(_) => {
                        if !explicit_deletes.contains(&key) {
                            explicit_deletes.push(key);
                        }
                    }
                    SecretRead::Missing => {}
                    SecretRead::Unavailable { detail, .. } => {
                        return Err(format!(
                            "凭证存储当前不可用（{detail}），无法清除被移除的 MCP 环境变量密钥（{key}）；请先解锁后重试"
                        ));
                    }
                }
            }
        }

        // ── 1) 先写入新凭证 ──
        puts.sort();
        puts.dedup();
        for (key, value) in &puts {
            s.put_credential(
                &jsh_core::CredentialRef::new(key.clone()),
                &jsh_core::Credential {
                    username: "settings".into(),
                    secret: jsh_core::Secret::Password(value.clone()),
                },
            )
            .map_err(|e| format!("保存敏感设置失败（{key}）: {e}"))?;
        }

        // ── 2) 原子提交设置 JSON（新设置生效点）──
        let raw = serde_json::to_string(&sanitized).map_err(|e| e.to_string())?;
        s.set_raw(SETTINGS_KEY, &raw).map_err(|e| e.to_string())?;

        // ── 3) 提交后再清理被清空/过期的旧引用 ──
        let mut delete_errors: Vec<String> = Vec::new();
        let mut deleted: std::collections::HashSet<String> = std::collections::HashSet::new();
        explicit_deletes.sort();
        explicit_deletes.dedup();
        for key in &explicit_deletes {
            deleted.insert(key.clone());
            if let Err(e) =
                s.delete_credential(&jsh_core::CredentialRef::new(key.clone()))
            {
                // 删除不存在的条目视为成功（部分后端 NoEntry 映射为 UserError）。
                if !matches!(read_secret(s, key), SecretRead::Missing) {
                    delete_errors.push(format!("{key}: {e}"));
                }
            }
        }

        // 旧设置里可能引用、但新设置不再需要的引用（删除服务器/改名/旧 idx 键等）。
        let mut previous_refs: Vec<String> = prev_raw
            .as_deref()
            .map(settings_secret_refs_for_raw)
            .unwrap_or_default();
        // 兼容旧版空 id 的 idx-N 引用：即使上一版 JSON 缺失也按当前/历史索引清理。
        if let Some(prev_settings) = &prev {
            for (idx, server) in prev_settings.mcp_servers.iter().enumerate() {
                previous_refs.push(legacy_mcp_env_ref(&server.id, idx));
                previous_refs.push(format!(
                    "{SETTINGS_SECRET_PREFIX}mcp:idx-{idx}:env"
                ));
            }
        }
        previous_refs.sort();
        previous_refs.dedup();
        let mut obsolete: Vec<String> = previous_refs
            .into_iter()
            .filter(|r| {
                r.starts_with(SETTINGS_SECRET_PREFIX)
                    && !active_refs.contains(r)
                    && !deleted.contains(r)
            })
            .collect();
        // Vault 等可枚举后端：直接清扫所有未被当前设置引用的 settings 孤儿键。
        let backend_available = !matches!(
            read_secret(s, AI_API_KEY_REF),
            SecretRead::Unavailable { .. }
        );
        if backend_available {
            if let Ok(refs) = s.list_credentials() {
                for r in refs {
                    let rs = r.as_str().to_string();
                    if rs.starts_with(SETTINGS_SECRET_PREFIX)
                        && !active_refs.contains(&rs)
                        && !deleted.contains(&rs)
                    {
                        obsolete.push(rs);
                    }
                }
            }
        }
        obsolete.sort();
        obsolete.dedup();
        for key in &obsolete {
            match read_secret(s, key) {
                SecretRead::Value(_) => {
                    if let Err(e) =
                        s.delete_credential(&jsh_core::CredentialRef::new(key.clone()))
                    {
                        tracing::warn!("清理过期敏感设置凭据失败（{key}）: {e}");
                    }
                }
                SecretRead::Missing => {}
                SecretRead::Unavailable { detail, .. } => {
                    // 锁定/不可用：保留旧引用，等待下次解锁清理，绝不误删。
                    tracing::debug!("凭证后端不可用（{detail}），暂缓清理过期设置引用 {key}");
                }
            }
        }

        if delete_errors.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "设置已保存，但清理敏感设置凭据失败: {}",
                delete_errors.join("; ")
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 旧配置（无 provider / accessPolicy / scope）必须仍能加载，字段走 Default。
    #[test]
    fn legacy_json_without_new_fields_loads() {
        let raw = r#"{
            "ai": {
                "enabled": true,
                "baseUrl": "https://legacy.example/v1",
                "apiKey": "sk-legacy",
                "model": "legacy-model",
                "systemPrompt": "be terse"
            },
            "mcpServers": [{
                "id": "s1",
                "name": "Legacy MCP",
                "command": "node",
                "args": ["server.js"],
                "enabled": true,
                "autoStart": false
            }],
            "terminal": { "fontSize": 16, "scrollback": 1000, "theme": "joker-dark" }
        }"#;
        let s: AppSettings = serde_json::from_str(raw).expect("旧配置应能加载");
        assert_eq!(s.ai.base_url, "https://legacy.example/v1");
        assert_eq!(s.ai.api_key, "sk-legacy");
        assert_eq!(s.ai.system_prompt, "be terse");
        assert!(s.ai.provider.is_none(), "旧配置 provider 应为 None");
        assert_eq!(s.ai.access_policy, jsh_ai::AiAccessPolicy::default());
        assert_eq!(
            s.ai.auto_tools,
            AutoToolSettings::default(),
            "旧配置 autoTools 应走默认（关闭，8 轮 / 16 次）"
        );
        assert_eq!(s.mcp_servers.len(), 1);
        assert!(s.mcp_servers[0].scope.is_none(), "旧配置 scope 应为 None");
        assert_eq!(
            s.cleanup,
            CleanupSettings::default(),
            "旧配置 cleanup 应走 Default（关闭，purgeAudit=true）"
        );
        // 第二轮新增的终端/界面字段：旧配置缺字段时走 Default，不能变成 0。
        assert_eq!(s.terminal.line_height, 1.25);
        assert_eq!(s.terminal.cursor_style, "block");
        assert!(s.terminal.confirm_multiline_paste);
        assert!(s.terminal.font_family.is_empty());
        assert_eq!(s.ui_scale, 100);
        assert_eq!(s.ui_font_size, 13);
        assert_eq!(s.ui_density, "comfortable", "旧配置缺 uiDensity 时默认舒适");
        // 完全空对象同样兼容。
        let empty: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, AppSettings::default());
    }

    /// 新字段（多协议 provider / 访问策略 / MCP scope / cleanup）必须能 roundtrip。
    #[test]
    fn new_fields_roundtrip() {
        let settings = AppSettings {
            ai: AiSettings {
                enabled: true,
                provider: Some(jsh_ai::AiProviderConfig::Anthropic(
                    jsh_ai::AnthropicConfig {
                        base_url: "https://api.anthropic.com".into(),
                        api_key: "sk-ant-xxx".into(),
                        model: "claude-test".into(),
                        max_tokens: 2048,
                    },
                )),
                access_policy: jsh_ai::AiAccessPolicy {
                    allowed_hosts: vec!["prod-*".into()],
                    allowed_actions: vec![jsh_ai::AiAction::ReadTerminal],
                    require_confirm_for_write: false,
                },
                auto_tools: AutoToolSettings {
                    enabled: true,
                    max_rounds: 4,
                    max_calls: 9,
                },
                ..Default::default()
            },
            mcp_servers: vec![McpServerConfig {
                id: "scope-srv".into(),
                scope: Some(jsh_mcp::access::McpResourceScope {
                    allowed_hosts: vec!["prod-*".into()],
                    max_risk: jsh_mcp::ToolRisk::Write,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            cleanup: CleanupSettings {
                enabled: true,
                purge_audit: false,
                server: false,
            },
            ..Default::default()
        };
        let json = serde_json::to_string(&settings).expect("serialize");
        assert!(json.contains("\"provider\""));
        assert!(json.contains("\"Anthropic\""));
        assert!(json.contains("\"accessPolicy\""));
        assert!(json.contains("\"cleanup\""));
        assert!(json.contains("\"purgeAudit\":false"));
        // AiAccessPolicy 与前端契约一致使用 camelCase（旧蛇形数据靠 alias 兼容）。
        assert!(json.contains("\"requireConfirmForWrite\""));
        assert!(json.contains("\"scope\""));
        let back: AppSettings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, settings);
        assert!(matches!(
            back.ai.provider,
            Some(jsh_ai::AiProviderConfig::Anthropic(_))
        ));
        assert_eq!(back.ai.access_policy.allowed_hosts, vec!["prod-*"]);
        assert_eq!(
            back.cleanup,
            CleanupSettings {
                enabled: true,
                purge_audit: false,
                server: false,
            },
            "cleanup 设置必须 roundtrip"
        );
        let scope = back.mcp_servers[0].scope.as_ref().expect("scope 应回读");
        assert_eq!(scope.max_risk, jsh_mcp::ToolRisk::Write);
    }

    #[test]
    fn server_cleanup_active_prefers_profile_flag() {
        // 全局关（enabled=false）：只有连接级「登录即清」能触发。
        let mut c = CleanupSettings::default();
        assert!(!c.server_cleanup_active(false), "未勾选且全局关 → 不触发");
        assert!(c.server_cleanup_active(true), "勾选 + 全局关 → 触发");

        // 全局开：未勾选也触发（沿用全局开关）。
        c.enabled = true;
        assert!(c.server_cleanup_active(false), "全局开 → 触发");

        // 全局总开关关掉服务端子开关后，未勾选不再触发，勾选仍触发。
        c.server = false;
        assert!(!c.server_cleanup_active(false));
        assert!(c.server_cleanup_active(true));
    }

    #[test]
    fn graphics_settings_default_and_resolve() {
        let d = GraphicsSettings::default();
        assert_eq!(d.resolution, "1600x900");
        assert_eq!(d.fps, 30);
        assert_eq!(d.decode, "auto");
        assert_eq!(d.resolve(None), (1600, 900));
        assert_eq!(d.fps_limit(), 30);

        // 固定档位不受视口影响。
        let fixed = GraphicsSettings {
            resolution: "1920x1080".into(),
            fps: 60,
            decode: "gpu".into(),
            rdp_share: Default::default(),
        };
        assert_eq!(fixed.resolve(Some((800, 600))), (1920, 1080));
        assert_eq!(fixed.fps_limit(), 60);

        // 跟随窗口：用视口尺寸，奇数宽被对齐为偶数，并钳制上下限。
        let window = GraphicsSettings {
            resolution: "window".into(),
            fps: 0,
            decode: "cpu".into(),
            rdp_share: Default::default(),
        };
        assert_eq!(window.resolve(Some((1367, 769))), (1366, 769 & !1));
        assert_eq!(window.resolve(Some((100, 100))), (640, 480));
        assert_eq!(window.resolve(Some((9000, 9000))), (4096, 2304));
        assert_eq!(window.resolve(None), (1600, 900));
        assert_eq!(window.fps_limit(), 1);

        // 未知档位回退默认。
        let unknown = GraphicsSettings {
            resolution: "4096x2160".into(),
            fps: 30,
            decode: "auto".into(),
            rdp_share: Default::default(),
        };
        assert_eq!(unknown.resolve(None), (1600, 900));
    }

    /// 旧配置的 graphics 没有 decode 字段：必须回落到 auto，而不是空串。
    #[test]
    fn legacy_graphics_without_decode_defaults_to_auto() {
        let raw = r#"{"graphics":{"resolution":"1920x1080","fps":60}}"#;
        let s: AppSettings = serde_json::from_str(raw).expect("旧配置应能加载");
        assert_eq!(s.graphics.resolution, "1920x1080");
        assert_eq!(s.graphics.fps, 60);
        assert_eq!(s.graphics.decode, "auto");
        // 共享目录同样是安全默认：关闭 + 只读。
        assert!(!s.graphics.rdp_share.enabled);
        assert!(s.graphics.rdp_share.read_only);
        assert!(s.graphics.rdp_share.directory.is_empty());
    }

    #[test]
    fn secrets_are_stored_in_credential_store_not_config_json() {
        use std::sync::Arc;
        let sqlite = Arc::new(jsh_store::SqliteStore::in_memory().unwrap());
        let creds = Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = jsh_store::AppStore::new(sqlite.clone(), sqlite, creds);
        let mut settings = AppSettings {
            ai: AiSettings {
                api_key: "sk-top-secret".into(),
                provider: Some(jsh_ai::AiProviderConfig::Anthropic(
                    jsh_ai::AnthropicConfig {
                        api_key: "sk-ant-provider-secret".into(),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
            ..Default::default()
        };
        settings.mcp_servers.push(McpServerConfig {
            id: "srv1".into(),
            name: "srv1".into(),
            env: [("API_TOKEN".to_string(), "mcp-env-secret".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        });
        settings.save(Some(&store)).unwrap();
        let raw = store
            .get_raw(crate::settings::SETTINGS_KEY)
            .expect("settings json");
        assert!(!raw.contains("sk-top-secret"), "api key 不得落盘明文: {raw}");
        assert!(!raw.contains("sk-ant-provider-secret"), "provider key 不得落盘明文: {raw}");
        assert!(!raw.contains("mcp-env-secret"), "MCP env 不得落盘明文: {raw}");
        let loaded = AppSettings::load(Some(&store));
        assert_eq!(loaded.ai.api_key, "sk-top-secret");
        match loaded.ai.provider.as_ref().unwrap() {
            jsh_ai::AiProviderConfig::Anthropic(c) => {
                assert_eq!(c.api_key, "sk-ant-provider-secret")
            }
            _ => panic!("provider type changed"),
        }
        assert_eq!(
            loaded.mcp_servers[0].env.get("API_TOKEN").map(String::as_str),
            Some("mcp-env-secret")
        );
        // 清除密钥后凭证存储中的旧值必须被删除，重新加载为空。
        settings.ai.api_key.clear();
        settings.mcp_servers[0].env.clear();
        settings.save(Some(&store)).unwrap();
        let cleared = AppSettings::load(Some(&store));
        assert!(cleared.ai.api_key.is_empty());
        assert!(cleared.mcp_servers[0].env.is_empty());
    }

    fn vault_store() -> (std::sync::Arc<jsh_store::SqliteStore>, std::sync::Arc<jsh_store::Vault>, AppStore)
    {
        let sqlite = std::sync::Arc::new(jsh_store::SqliteStore::in_memory().unwrap());
        let vault = std::sync::Arc::new(jsh_store::Vault::in_memory().unwrap());
        vault.initialize("correct-horse-battery").unwrap();
        let store = AppStore::new(sqlite.clone(), sqlite.clone(), vault.clone());
        (sqlite, vault, store)
    }

    fn settings_with_secrets() -> AppSettings {
        let mut settings = AppSettings {
            ai: AiSettings {
                api_key: "sk-top-secret".into(),
                provider: Some(jsh_ai::AiProviderConfig::Anthropic(
                    jsh_ai::AnthropicConfig {
                        api_key: "sk-ant-provider-secret".into(),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
            ..Default::default()
        };
        settings.mcp_servers.push(McpServerConfig {
            id: "srv1".into(),
            name: "srv1".into(),
            env: [
                ("API_TOKEN".to_string(), "mcp-env-secret-1".to_string()),
                ("OTHER".to_string(), "mcp-env-secret-2".to_string()),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        });
        settings
    }

    #[test]
    fn locked_vault_load_reports_locked_and_preserves_secrets_on_saves() {
        let (_sqlite, vault, store) = vault_store();
        let settings = settings_with_secrets();
        settings.save(Some(&store)).unwrap();

        vault.lock().unwrap();
        let report = AppSettings::load_report(Some(&store));
        assert!(report.is_locked(), "锁定时必须显式报告锁定状态");
        assert!(!report.credentials_available());
        assert!(
            report.settings.has_locked_secret_placeholders(),
            "锁定态敏感字段必须是占位符而不是误导性的空串"
        );
        assert!(report
            .unreadable_refs
            .iter()
            .any(|r| r == AI_API_KEY_REF));
        assert!(report
            .unreadable_refs
            .iter()
            .any(|r| r.starts_with("jokershell:settings:mcp:")));

        // 无关设置保存：锁定态应成功且不得清空/破坏已保存密钥。
        let mut unrelated = report.settings.clone();
        unrelated.terminal.font_size = 17;
        unrelated.save(Some(&store)).unwrap();
        let raw = store.get_raw(SETTINGS_KEY).unwrap();
        assert!(!raw.contains("sk-top-secret"));
        assert!(!raw.contains(LOCKED_SECRET_PLACEHOLDER));

        // 锁定态清空 AI key：必须显式失败而不是假装成功。
        let mut cleared = AppSettings::load_report(Some(&store)).settings;
        cleared.ai.api_key.clear();
        let err = cleared.save(Some(&store)).unwrap_err();
        assert!(err.contains("不可用") || err.contains("未解锁") || err.contains("锁定"), "{err}");

        // 锁定态移除 MCP env 变量同样必须失败。
        let mut cleared_env = AppSettings::load_report(Some(&store)).settings;
        cleared_env.mcp_servers[0].env.clear();
        let err = cleared_env.save(Some(&store)).unwrap_err();
        assert!(err.contains("不可用") || err.contains("未解锁") || err.contains("锁定"), "{err}");

        // 锁定态设置新密钥也必须失败。
        let mut new_secret = AppSettings::load_report(Some(&store)).settings;
        new_secret.ai.api_key = "sk-new-while-locked".into();
        assert!(new_secret.save(Some(&store)).is_err());

        // 解锁后所有旧密钥仍在，且无关设置保存已生效。
        vault.unlock("correct-horse-battery").unwrap();
        let loaded = AppSettings::load_report(Some(&store));
        assert!(loaded.credentials_available());
        assert_eq!(loaded.settings.terminal.font_size, 17);
        assert_eq!(loaded.settings.ai.api_key, "sk-top-secret");
        match loaded.settings.ai.provider.as_ref().unwrap() {
            jsh_ai::AiProviderConfig::Anthropic(c) => {
                assert_eq!(c.api_key, "sk-ant-provider-secret")
            }
            _ => panic!("provider changed"),
        }
        let srv = &loaded.settings.mcp_servers[0];
        assert_eq!(
            srv.env.get("API_TOKEN").map(String::as_str),
            Some("mcp-env-secret-1")
        );
        assert_eq!(
            srv.env.get("OTHER").map(String::as_str),
            Some("mcp-env-secret-2")
        );
    }

    #[test]
    fn legacy_plaintext_settings_preserved_when_locked_and_migrated_on_unlock() {
        let (_sqlite, vault, store) = vault_store();
        let mut legacy = settings_with_secrets();
        // 模拟旧版本 JSON 中直接存明文。
        store
            .set_raw(SETTINGS_KEY, &serde_json::to_string(&legacy).unwrap())
            .unwrap();
        legacy.terminal.font_size = 15;
        vault.lock().unwrap();

        // 锁定态：明文仍可读（不因后端锁死而丢），无关保存成功并保留明文。
        let report = AppSettings::load_report(Some(&store));
        assert!(report.is_locked());
        assert_eq!(report.settings.ai.api_key, "sk-top-secret");
        assert!(!report.unreadable_refs.is_empty());
        let mut edited = report.settings.clone();
        edited.terminal.font_size = 15;
        edited.save(Some(&store)).unwrap();
        let raw = store.get_raw(SETTINGS_KEY).unwrap();
        assert!(raw.contains("sk-top-secret"), "锁定态保存不得丢失旧明文");
        assert!(raw.contains("mcp-env-secret-1"));

        // 解锁后自动迁移（load_report 触发）并把明文从 JSON 移除。
        vault.unlock("correct-horse-battery").unwrap();
        let loaded = AppSettings::load_report(Some(&store));
        assert!(loaded.credentials_available());
        assert_eq!(loaded.settings.terminal.font_size, 15);
        assert_eq!(loaded.settings.ai.api_key, "sk-top-secret");
        assert_eq!(
            loaded.settings.mcp_servers[0]
                .env
                .get("API_TOKEN")
                .map(String::as_str),
            Some("mcp-env-secret-1")
        );
        let raw = store.get_raw(SETTINGS_KEY).unwrap();
        assert!(!raw.contains("sk-top-secret"), "{raw}");
        assert!(!raw.contains("sk-ant-provider-secret"), "{raw}");
        assert!(!raw.contains("mcp-env-secret-1"), "{raw}");
        assert!(raw.contains("API_TOKEN"), "env 键名应保留用于逐项水合: {raw}");
    }

    #[test]
    fn locked_vault_clear_after_unlocked_load_fails_visibly() {
        let (_sqlite, vault, store) = vault_store();
        let mut settings = settings_with_secrets();
        settings.save(Some(&store)).unwrap();
        // 已解锁加载后锁定保险库，再清空密钥：必须报错，不能撒谎成功。
        vault.lock().unwrap();
        settings.ai.api_key.clear();
        let err = settings.save(Some(&store)).unwrap_err();
        assert!(err.contains("不可用") || err.contains("未解锁") || err.contains("锁定"), "{err}");
        vault.unlock("correct-horse-battery").unwrap();
        assert_eq!(AppSettings::load(Some(&store)).ai.api_key, "sk-top-secret");
    }

    #[test]
    fn mcp_env_uses_per_key_refs_and_cleans_orphans_on_rename_or_remove() {
        use jsh_core::CredentialStore;
        let sqlite = std::sync::Arc::new(jsh_store::SqliteStore::in_memory().unwrap());
        let creds = std::sync::Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = AppStore::new(sqlite.clone(), sqlite, creds.clone());
        let settings = settings_with_secrets();
        settings.save(Some(&store)).unwrap();
        let refs: Vec<String> = creds
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.as_str().to_string())
            .collect();
        assert!(
            refs.iter().all(|r| !r.ends_with(":env")),
            "不应再写单个 JSON map 合并引用: {refs:?}"
        );
        assert!(refs
            .iter()
            .any(|r| r.contains(":mcp:") && r.contains(":env:")));

        // 重命名服务器 id：旧引用必须被清理，新引用可用。
        let mut renamed = AppSettings::load(Some(&store));
        renamed.mcp_servers[0].id = "srv2".into();
        renamed.mcp_servers[0].name = "srv2".into();
        renamed.save(Some(&store)).unwrap();
        let loaded = AppSettings::load(Some(&store));
        assert_eq!(
            loaded.mcp_servers[0].env.get("API_TOKEN").map(String::as_str),
            Some("mcp-env-secret-1")
        );
        let refs_after: Vec<String> = creds
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.as_str().to_string())
            .collect();
        assert_eq!(
            refs_after
                .iter()
                .filter(|r| r.starts_with("jokershell:settings:mcp:"))
                .count(),
            2,
            "{refs_after:?}"
        );

        // 删除服务器：其 env 密钥与旧合并引用全部清理。
        let mut removed = AppSettings::load(Some(&store));
        removed.mcp_servers.clear();
        removed.save(Some(&store)).unwrap();
        let refs_removed: Vec<String> = creds
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.as_str().to_string())
            .collect();
        assert!(
            !refs_removed
                .iter()
                .any(|r| r.starts_with("jokershell:settings:mcp:")),
            "{refs_removed:?}"
        );
    }

    #[test]
    fn empty_id_mcp_servers_have_stable_unique_refs() {
        use jsh_core::CredentialStore;
        let sqlite = std::sync::Arc::new(jsh_store::SqliteStore::in_memory().unwrap());
        let creds = std::sync::Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = AppStore::new(sqlite.clone(), sqlite, creds.clone());
        let mut settings = AppSettings::default();
        for name in ["alpha", "beta"] {
            settings.mcp_servers.push(McpServerConfig {
                id: String::new(),
                name: name.into(),
                command: format!("cmd-{name}"),
                env: [("TOKEN".to_string(), format!("secret-{name}"))]
                    .into_iter()
                    .collect(),
                ..Default::default()
            });
        }
        settings.save(Some(&store)).unwrap();
        let refs: Vec<String> = creds
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.as_str().to_string())
            .filter(|r| r.starts_with("jokershell:settings:mcp:"))
            .collect();
        assert_eq!(refs.len(), 2);
        assert!(refs.iter().all(|r| !r.contains(":idx-")), "{refs:?}");
        // 重排两个空 id 服务器后仍能分别取回各自密钥（引用不依赖下标）。
        let mut reordered = AppSettings::load(Some(&store));
        reordered.mcp_servers.reverse();
        reordered.save(Some(&store)).unwrap();
        let loaded = AppSettings::load(Some(&store));
        assert_eq!(
            loaded.mcp_servers[0].env.get("TOKEN").map(String::as_str),
            Some("secret-beta")
        );
        assert_eq!(
            loaded.mcp_servers[1].env.get("TOKEN").map(String::as_str),
            Some("secret-alpha")
        );
    }

    #[test]
    fn clearing_env_removes_per_key_credentials_and_persisted_keys() {
        let sqlite = std::sync::Arc::new(jsh_store::SqliteStore::in_memory().unwrap());
        let creds = std::sync::Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = AppStore::new(sqlite.clone(), sqlite, creds);
        let settings = settings_with_secrets();
        settings.save(Some(&store)).unwrap();
        let mut cleared = AppSettings::load(Some(&store));
        cleared.mcp_servers[0].env.clear();
        cleared.save(Some(&store)).unwrap();
        let loaded = AppSettings::load(Some(&store));
        assert!(loaded.mcp_servers[0].env.is_empty());
        let raw = store.get_raw(SETTINGS_KEY).unwrap();
        assert!(!raw.contains("API_TOKEN"), "{raw}");
    }

    #[test]
    fn legacy_consolidated_mcp_env_ref_is_loaded_and_migrated_to_per_key_refs() {
        use jsh_core::CredentialStore;
        let sqlite = std::sync::Arc::new(jsh_store::SqliteStore::in_memory().unwrap());
        let creds = std::sync::Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = AppStore::new(sqlite.clone(), sqlite, creds.clone());
        let mut legacy = AppSettings::default();
        legacy.mcp_servers.push(McpServerConfig {
            id: "legacy-srv".into(),
            name: "legacy".into(),
            command: "node".into(),
            ..Default::default()
        });
        store
            .set_raw(SETTINGS_KEY, &serde_json::to_string(&legacy).unwrap())
            .unwrap();
        let legacy_ref = legacy_mcp_env_ref("legacy-srv", 0);
        assert_eq!(legacy_ref, "jokershell:settings:mcp:legacy-srv:env");
        let env = serde_json::json!({"A": "val-a", "B": "val-b"}).to_string();
        creds
            .put(
                &jsh_core::CredentialRef::new(legacy_ref.clone()),
                &jsh_core::Credential {
                    username: "settings".into(),
                    secret: jsh_core::Secret::Password(env),
                },
            )
            .unwrap();
        // 旧引用仍可被 load 水合。
        let loaded = AppSettings::load(Some(&store));
        assert_eq!(
            loaded.mcp_servers[0].env.get("A").map(String::as_str),
            Some("val-a")
        );
        assert_eq!(
            loaded.mcp_servers[0].env.get("B").map(String::as_str),
            Some("val-b")
        );
        // 启动迁移：写逐项引用、保留键名、删除旧合并引用。
        let changed = migrate_legacy_settings_secrets(&store).unwrap();
        assert!(changed > 0);
        assert!(creds.get(&jsh_core::CredentialRef::new(legacy_ref)).is_err());
        let raw = store.get_raw(SETTINGS_KEY).unwrap();
        assert!(raw.contains("\"A\":\"\""), "{raw}");
        assert!(raw.contains("\"B\":\"\""), "{raw}");
        assert!(!raw.contains("val-a") && !raw.contains("val-b"), "{raw}");
        let loaded2 = AppSettings::load(Some(&store));
        assert_eq!(
            loaded2.mcp_servers[0].env.get("A").map(String::as_str),
            Some("val-a")
        );
        assert_eq!(
            loaded2.mcp_servers[0].env.get("B").map(String::as_str),
            Some("val-b")
        );
    }

    #[test]
    fn vault_orphan_settings_secrets_are_cleaned_without_touching_active() {
        use jsh_core::CredentialStore;
        let (_sqlite, vault, store) = vault_store();
        settings_with_secrets().save(Some(&store)).unwrap();
        let orphan = jsh_core::CredentialRef::new("jokershell:settings:mcp:old-server:env");
        vault
            .put(
                &orphan,
                &jsh_core::Credential {
                    username: "settings".into(),
                    secret: jsh_core::Secret::Password("orphan-secret".into()),
                },
            )
            .unwrap();
        assert_eq!(cleanup_orphan_settings_secrets(&store), 1);
        assert!(vault.get(&orphan).is_err(), "孤儿设置密钥应被清理");
        let loaded = AppSettings::load(Some(&store));
        assert_eq!(loaded.ai.api_key, "sk-top-secret");
        assert_eq!(
            loaded.mcp_servers[0].env.get("API_TOKEN").map(String::as_str),
            Some("mcp-env-secret-1")
        );
    }
}
