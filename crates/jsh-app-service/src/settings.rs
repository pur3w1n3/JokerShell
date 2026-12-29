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
            mcp_http: McpHttpSettings::default(),
        }
    }
}

impl AppSettings {
    /// 从 store 读取（缺失/损坏时返回默认值）。
    pub fn load(store: Option<&AppStore>) -> Self {
        let Some(s) = store else {
            return Self::default();
        };
        match s.get_raw(SETTINGS_KEY) {
            Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            None => Self::default(),
        }
    }

    /// 保存到 store。
    pub fn save(&self, store: Option<&AppStore>) -> Result<(), String> {
        let Some(s) = store else {
            return Err("未启用持久化存储".into());
        };
        let raw = serde_json::to_string(self).map_err(|e| e.to_string())?;
        s.set_raw(SETTINGS_KEY, &raw).map_err(|e| e.to_string())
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
}
