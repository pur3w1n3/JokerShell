//! Shared-service backend for the native desktop preview.
//!
//! Wraps `jsh_app_service::AppService`:
//! - owns the tokio multi-thread runtime and keeps it alive for the process;
//! - pumps `jsh_protocol::Event` from the service broadcast bus into a bounded,
//!   thread-safe `UiEvent` queue drained by the Slint UI thread timer;
//! - maps service DTOs (`ProfileDto`, `AppSettings`, `VaultStatusDto`) to the
//!   desktop view model (`model::Connection`, `presets::Settings`);
//! - persists native UI preferences (`native-preferences.json`) via `jsh-prefs`;
//! - provides demo seeding, legacy preference import and helper wrappers for
//!   async operations (connect / close / list_dir / vault).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsh_ai::{
    AiAccessPolicy, AiAction, AiProviderConfig, AnthropicConfig, OllamaConfig, OpenAiConfig,
    ThinkingEffort,
};
use jsh_app_service::mcp_http::McpHttpStatus;
use jsh_app_service::{
    AgentIdentityDto, AiSettings, AppService, AppSettings, CleanupSettings, FileInspectDto,
    GraphicsSettings, HostContainer, LoggingSettings, McpHttpSettings, McpServerConfig,
    NewConnection, PrivateKeyInput, ProfileDto, ServiceOptions, TestConnectionInput,
    VaultStatusDto,
};
use jsh_core::{InputEvent, SessionState};
use jsh_prefs::{
    combine_groups, inspect_native_prefs, load_native_prefs, migrate_file_with_options,
    save_native_prefs_atomic, NativePrefsGuard, NativePrefsRead, ImportOptions, MigrationReport,
    NativePreferences, Platform,
};
use jsh_protocol::Event;
use tokio::sync::{broadcast, mpsc};

use crate::model::{AuthMethod, Connection, OsKind, Protocol};
use crate::presets::{
    clamp_scrollback, clamp_term_font_size, clamp_term_line_height, clamp_ui_font, clamp_ui_scale,
    clamp_window_opacity, get_background, Settings, ACCENTS, BACKGROUNDS, TERM_THEMES,
};

pub const PREFS_FILE_NAME: &str = "native-preferences.json";
/// Demo-only master passphrase used when seeding a brand-new temporary demo
/// data directory (`--selftest`, `--screenshot`, explicit `--seed-demo`).
pub const DEMO_VAULT_PASSPHRASE: &str = "jokershell-demo";
const MAX_EVENT_QUEUE: usize = 16384;
const COALESCE_OUTPUT_LIMIT: usize = 8192;

/// Directory entries converted from `Event::DirListing` / local fs listing.
#[derive(Debug, Clone)]
pub struct DirEntryItem {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

/// File content returned by an async read (editor / preview).
#[derive(Debug, Clone)]
pub struct FileContentData {
    pub content: String,
    pub binary: bool,
    pub size: u64,
}

/// User action on a unified transfer-center task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferAction {
    Pause,
    Resume,
    Cancel,
    Retry,
}

impl TransferAction {
    pub fn label(self) -> &'static str {
        match self {
            TransferAction::Pause => "暂停传输",
            TransferAction::Resume => "继续传输",
            TransferAction::Cancel => "取消传输",
            TransferAction::Retry => "重试传输",
        }
    }
}

/// Asynchronous file / transfer job dispatched to the tokio runtime.
#[derive(Debug, Clone)]
pub enum FileJob {
    Mkdir {
        proto: Protocol,
        sid: Option<String>,
        path: String,
    },
    Rename {
        proto: Protocol,
        sid: Option<String>,
        from: String,
        to: String,
    },
    Remove {
        proto: Protocol,
        sid: Option<String>,
        path: String,
        is_dir: bool,
    },
    Upload {
        proto: Protocol,
        sid: Option<String>,
        remote_dir: String,
        local_path: String,
    },
    Download {
        proto: Protocol,
        sid: Option<String>,
        remote_path: String,
        local_path: String,
        /// FTP 续传策略：Some(true)=已有本地文件续传，Some(false)=覆盖全量，None=默认全量。
        resume: Option<bool>,
    },
    /// 旧文本读取路径（编辑器已统一改用 `Inspect`；保留兼容旧调用/测试夹具）。
    #[allow(dead_code)]
    ReadFile {
        proto: Protocol,
        sid: Option<String>,
        path: String,
    },
    /// 多模态文件查看（inspector）：文本/图片/压缩包/HEX（含嵌套压缩包路径）。
    Inspect {
        proto: Protocol,
        sid: Option<String>,
        path: String,
        nested: Option<Vec<String>>,
    },
    WriteFile {
        proto: Protocol,
        sid: Option<String>,
        path: String,
        content: String,
    },
    /// FTP / SMB 目录递归上传（本机目录树 → 远端目录）。
    UploadDir {
        proto: Protocol,
        sid: Option<String>,
        local_path: String,
        remote_dir: String,
    },
    /// FTP / SMB 目录递归下载（远端目录树 → 本机目录）。
    DownloadDir {
        proto: Protocol,
        sid: Option<String>,
        remote_path: String,
        local_dir: String,
    },
    /// SFTP 压缩上传（本地目录 tar.gz 打包上传并远端解压）。
    UploadCompressed {
        proto: Protocol,
        sid: Option<String>,
        local_path: String,
        remote_dir: String,
    },
    /// SFTP 压缩下载（远端文件/目录 tar.gz 下载并本地解压）。
    DownloadCompressed {
        proto: Protocol,
        sid: Option<String>,
        remote_path: String,
        local_dir: String,
    },
    TransferAction {
        action: TransferAction,
        task_id: u64,
    },
    /// 修改远端 SFTP 文件/目录权限（POSIX 八进制模式，如 0o755）。
    Chmod {
        proto: Protocol,
        sid: Option<String>,
        path: String,
        mode: u32,
    },
    ClearTransfers,
}

impl FileJob {
    pub fn label(&self) -> &'static str {
        match self {
            FileJob::Mkdir { .. } => "新建文件夹",
            FileJob::Rename { .. } => "重命名",
            FileJob::Remove { .. } => "删除",
            FileJob::Chmod { .. } => "修改权限",
            FileJob::Upload { proto, .. } if *proto == Protocol::Local => "本地复制",
            FileJob::Upload { .. } => "上传",
            FileJob::Download { proto, .. } if *proto == Protocol::Local => "本地复制",
            FileJob::Download { .. } => "下载",
            FileJob::ReadFile { .. } => "读取文件",
            FileJob::Inspect { .. } => "查看文件",
            FileJob::WriteFile { .. } => "保存文件",
            FileJob::UploadDir { proto, .. } if *proto == Protocol::Local => "本地复制目录",
            FileJob::UploadDir { .. } => "目录上传",
            FileJob::DownloadDir { .. } => "目录下载",
            FileJob::UploadCompressed { .. } => "压缩上传",
            FileJob::DownloadCompressed { .. } => "压缩下载",
            FileJob::TransferAction { action, .. } => action.label(),
            FileJob::ClearTransfers => "清除传输记录",
        }
    }
}

/// Async AI probe request kind (`test_ai` / `list_ai_models`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiProbeKind {
    Test,
    Models,
}

/// UI-side AI settings draft (API key is never loaded back into the form).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiFormState {
    pub enabled: bool,
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub has_key: bool,
    /// Newly typed API key (empty = keep existing unless `key_clear`).
    pub key_input: String,
    pub key_clear: bool,
    pub max_tokens: String,
    pub system_prompt: String,
    pub prompt_preset: String,
    pub thinking: String,
    pub allowed_hosts: String,
    pub allow_read_terminal: bool,
    pub allow_write_terminal: bool,
    pub allow_list_sessions: bool,
    pub allow_list_profiles: bool,
    pub allow_file_list: bool,
    pub allow_file_read: bool,
    /// 允许调用的 MCP 工具名（逗号分隔；`*` = 全部；受限策略下留空 = 不调用 MCP）。
    pub mcp_tool_names: String,
    pub require_confirm_write: bool,
    pub auto_tools_enabled: bool,
    pub max_rounds: String,
    pub max_calls: String,
}

/// UI-side draft for graphics / logging / cleanup / external MCP / MCP HTTP settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtraFormState {
    pub gfx_resolution: String,
    pub gfx_fps: String,
    pub gfx_decode: String,
    pub rdp_share_enabled: bool,
    pub rdp_share_directory: String,
    pub rdp_share_read_only: bool,
    pub logging_enabled: bool,
    pub logging_transfer: bool,
    pub logging_command: bool,
    pub cleanup_enabled: bool,
    pub cleanup_purge_audit: bool,
    pub cleanup_server: bool,
    pub mcp_servers: Vec<McpServerConfig>,
    pub mcp_http_enabled: bool,
    pub mcp_http_host: String,
    pub mcp_http_port: String,
    pub mcp_http_grant_level: String,
    pub mcp_http_allow_local_fs: bool,
    pub mcp_allowed_tags: String,
    pub mcp_allowed_hosts: String,
    /// MCP 本机文件工具的显式工作目录（空 = 默认系统临时目录下 `JokerShell_TmpData`）。
    pub mcp_local_root: String,
}

/// Plain-data snapshot of `McpHttpStatus` sent through `UiEvent`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpHttpStatusView {
    pub running: bool,
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub bind_addr: String,
    pub url: String,
    pub has_token: bool,
    pub token_mask: String,
    pub last_error: Option<String>,
    pub grant_level: String,
    pub allow_local_fs: bool,
    pub allowed_tags: Vec<String>,
    pub allowed_hosts: Vec<String>,
    pub auth_requires_vault_passphrase: bool,
    pub token_locked: bool,
    pub token_error: Option<String>,
}

impl From<&McpHttpStatus> for McpHttpStatusView {
    fn from(s: &McpHttpStatus) -> Self {
        Self {
            running: s.running,
            enabled: s.enabled,
            host: s.host.clone(),
            port: s.port,
            bind_addr: s.bind_addr.clone(),
            url: s.url.clone(),
            has_token: s.has_token,
            token_mask: s.token_mask.clone(),
            last_error: s.last_error.clone(),
            grant_level: s.grant_level.clone(),
            allow_local_fs: s.allow_local_fs,
            allowed_tags: s.allowed_tags.clone(),
            allowed_hosts: s.allowed_hosts.clone(),
            auth_requires_vault_passphrase: s.auth_requires_vault_passphrase,
            token_locked: s.token_locked,
            token_error: s.token_error.clone(),
        }
    }
}

/// Async settings-center operation results returned to the UI thread.
#[derive(Debug, Clone)]
pub enum SettingsAsync {
    McpStatus(Result<Vec<(String, String)>, String>),
    McpConnect {
        id: String,
        result: Result<String, String>,
    },
    McpDisconnect {
        id: String,
        result: Result<(), String>,
    },
    McpTools {
        id: String,
        result: Result<Vec<(String, String)>, String>,
    },
    McpCall {
        token: u64,
        server: String,
        tool: String,
        confirmed: bool,
        result: Result<jsh_app_service::McpToolCallOutcome, String>,
    },
    SmbRamStatus(Result<(String, String), String>),
    SmbRamEnable(Result<(bool, String, String), String>),
    McpHttpApply(Result<(McpHttpStatusView, Option<String>), String>),
    McpHttpRotate(Result<(McpHttpStatusView, Option<String>), String>),
    VaultChange(Result<(), String>),
    VaultExport(Result<(u64, String), String>),
}

/// Correlation record for an in-flight remote directory listing.
#[derive(Debug, Clone)]
struct DirRequest {
    session_id: String,
    client_token: u64,
    path: String,
}

/// 事件总线滞后的会话快照条目（用于 UI 状态对账）。
#[derive(Debug, Clone)]
pub struct SessionSnapshotEntry {
    pub session_id: String,
    pub profile_id: String,
    /// connecting / authenticating / ready / active / failed / disconnected …
    pub state: String,
}

/// Events handed from the service bus / async worker tasks to the UI thread.
#[allow(dead_code)] // request_id / token / SUDO / transfer payloads are consumed in later rounds
#[derive(Debug, Clone)]
pub enum UiEvent {
    /// Profile list changed (`Event::ProfileList` or lagged bus).
    ProfilesChanged,
    /// Settings changed outside the UI thread (`Event::SettingsChanged`).
    SettingsChanged,
    SessionReady {
        session_id: String,
        profile_id: Option<String>,
        /// Service-side tab id retained for diagnostics/correlation (not the UI tab id).
        service_tab_id: Option<u64>,
    },
    /// Normalized `SessionState` string: connecting / authenticating / ready /
    /// active / suspended / failed / disconnecting / disconnected.
    SessionState {
        session_id: String,
        state: String,
    },
    TerminalOutput {
        session_id: String,
        bytes: Vec<u8>,
    },
    ShellCwd {
        session_id: String,
        path: String,
    },
    DirListing {
        session_id: Option<String>,
        request_id: u64,
        /// Client-side request token used to drop stale responses.
        client_token: u64,
        path: Option<String>,
        entries: Vec<DirEntryItem>,
    },
    DirListFailed {
        session_id: String,
        client_token: u64,
        path: String,
        message: String,
    },
    /// Result of an async file operation (`mkdir` / rename / remove / upload / download / write).
    FileDone {
        token: u64,
        job: FileJob,
        result: Result<String, String>,
    },
    /// Result of an async file read (editor / preview).
    FileContent {
        token: u64,
        job: FileJob,
        result: Result<FileContentData, String>,
    },
    /// Result of a multimodal file inspect (text / image / archive / hex).
    FileInspected {
        token: u64,
        result: Result<FileInspectDto, String>,
    },
    SudoState {
        session_id: String,
        state: String,
        detail: String,
    },
    /// Result of auto-discovering containers / hidden shell sessions on an SSH host.
    HostTargets {
        token: u64,
        session_id: String,
        result: Result<jsh_app_service::HostTargets, String>,
    },
    /// Result of a start / stop / restart action on an auto-discovered container.
    HostTargetsAction {
        token: u64,
        session_id: String,
        action_label: String,
        container_name: String,
        result: Result<(), String>,
    },
    /// Per-session authentication report published by the service runtime.
    AuthReport {
        session_id: String,
        method: String,
        detail: String,
    },
    /// Remote RDP clipboard text (`Event::RdpClipboard`), filtered by active session in app.
    RdpClipboard {
        session_id: String,
        text: String,
    },
    /// Remote RDP files written to a restricted local directory (`Event::RdpFilesReceived`).
    RdpFiles {
        session_id: String,
        dir: String,
        files: Vec<String>,
        copied: u32,
        error: Option<String>,
    },
    Transfer {
        task_id: u64,
        done: u64,
        total: u64,
        state: String,
        name: String,
        error: Option<String>,
    },
    /// Session metrics payload from the service metrics sink (`metrics.rs`).
    Metrics {
        sid: String,
        payload: serde_json::Value,
    },
    AiThinking {
        request_id: u64,
        session_id: Option<String>,
        text: String,
    },
    AiToken {
        request_id: u64,
        session_id: Option<String>,
        token: String,
    },
    AiToolCall {
        request_id: u64,
        session_id: Option<String>,
        call_id: String,
        server: String,
        tool: String,
        args_summary: String,
        risk: String,
        status: String,
        result_summary: String,
    },
    AiDone {
        request_id: u64,
        session_id: Option<String>,
        reason: String,
    },
    AiProbeDone {
        token: u64,
        kind: AiProbeKind,
        result: Result<String, String>,
        models: Vec<String>,
    },
    AiConfirmDone {
        request_id: u64,
        call_id: String,
        allow: bool,
        result: Result<(), String>,
    },
    /// 事件总线 Lagged 后的权威会话快照（补齐丢失的 SessionReady/SessionState）。
    SessionSnapshot {
        sessions: Vec<SessionSnapshotEntry>,
    },
    /// Result of an async `connect` / `new_local_session` request.
    ConnectDone {
        token: u64,
        result: Result<(), String>,
    },
    /// 连接编辑器「测试连接」结果（含握手/认证逐步日志）。
    ConnectionTestDone {
        token: u64,
        result: Result<jsh_app_service::TestConnectionResult, String>,
    },
    /// SSH 服务端登录审计面状态（服务端修改对话框）。
    ServerAudit {
        token: u64,
        result: Result<jsh_app_service::server_mod::SshAuditStatusDto, String>,
    },
    /// SSH 服务端审计面修改结果（动作名 + 回读说明）。
    ServerModifyDone {
        token: u64,
        action: String,
        result: Result<String, String>,
    },
    /// ssh-agent 身份列表（连接编辑器 Agent 身份多选）。
    AgentIdentities {
        token: u64,
        result: Result<Vec<AgentIdentityDto>, String>,
    },
    /// SSH 就地重连结果（保留同一 sid / 标签 / 终端回滚缓冲）。
    ReconnectDone {
        token: u64,
        tab_id: i32,
        result: Result<String, String>,
    },
    /// Result of an async MCP / vault-extra settings operation.
    SettingsAsync(SettingsAsync),
    /// Result of an async vault operation (Argon2 runs off the UI thread).
    VaultDone {
        token: u64,
        op: VaultOp,
        result: Result<(), String>,
    },
    Error {
        message: String,
    },
    Info {
        message: String,
    },
    /// 在线更新：检查结果 / 下载进度 / 下载完成 / 启动安装程序结果。
    UpdateCheck(Result<crate::updater::UpdateCheckResult, String>),
    UpdateProgress(crate::updater::UpdateProgressEvent),
    UpdateDownloadDone {
        token: u64,
        result: Result<String, String>,
    },
    UpdateInstallDone(Result<(), String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultOp {
    Initialize,
    Unlock,
    Lock,
    Reset { delete_profiles: bool },
}

impl VaultOp {
    pub fn label(self) -> &'static str {
        match self {
            VaultOp::Initialize => "初始化",
            VaultOp::Unlock => "解锁",
            VaultOp::Lock => "锁定",
            VaultOp::Reset { .. } => "重置",
        }
    }
}

/// Options for starting the backend service.
#[derive(Debug, Clone)]
pub struct BackendOptions {
    pub data_dir: PathBuf,
    pub init_logging: bool,
    /// Explicit demo seeding (`--seed-demo`, `--selftest`, `--screenshot` temp dirs).
    pub seed_demo: bool,
    /// Copy legacy WebView app data into a fresh database (explicitly enabled
    /// only with `--legacy-data-dir`; ordinary startup never auto-copies).
    pub migrate_legacy_app_data: bool,
    /// Force local-only mode (legacy `--local`).
    pub local_only: bool,
}

/// Shared backend handle: service + runtime + UI event queue.
pub struct Backend {
    service: Arc<AppService>,
    handle: tokio::runtime::Handle,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    events: Arc<Mutex<VecDeque<UiEvent>>>,
    /// Bounded binary frame inbox (service GfxHub FrameSink → UI pump).
    gfx_inbox: Arc<crate::graphics::GfxInbox>,
    /// Ordered per-session graphics input channels (UI thread → tokio → service.send_input).
    gfx_inputs: Mutex<HashMap<String, mpsc::Sender<InputEvent>>>,
    /// Remote directory listing correlation: service request_id → request metadata.
    dir_pending: Arc<Mutex<HashMap<u64, DirRequest>>>,
    /// Last requested listing per session (fallback when the service publishes
    /// `DirListing` before `list_dir` returns its request_id, e.g. SMB).
    dir_sessions: Arc<Mutex<HashMap<String, (u64, String)>>>,
    data_dir: PathBuf,
    prefs_path: PathBuf,
    /// Non-empty when the existing native preferences file could not be read
    /// (corrupt / unsupported schema / unreadable). Saving is refused so the
    /// original bytes are never overwritten.
    prefs_protection: Mutex<Option<String>>,
    next_token: AtomicU64,
}

/// 无窗口 stdio MCP 服务模式：使用 `ServiceOptions::headless_mcp`，不自动迁移、
/// 不启动 MCP HTTP、不写日志、不创建默认连接/响应 DSR；授权由 `--mcp-allow` 参数决定。
pub fn run_headless_mcp(
    data_dir: &Path,
    grants: jsh_app_service::McpGrants,
) -> Result<(), String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("创建数据目录失败 ({}): {e}", data_dir.display()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("jsh-mcp-headless")
        .build()
        .map_err(|e| format!("创建 tokio runtime 失败: {e}"))?;
    let service = AppService::new(ServiceOptions::headless_mcp(data_dir))
        .map_err(|e| format!("初始化无窗口 MCP 服务失败: {e}"))?;
    runtime.block_on(service.run_stdio_mcp_with_grants(grants))
}

impl Backend {
    /// Create the tokio runtime, open/initialize `AppService` on `data_dir`,
    /// start background tasks and the UI event pump. Optionally seeds demo data.
    pub fn start(opts: BackendOptions) -> Result<Arc<Backend>, String> {
        Self::start_with_legacy_dir(opts, None)
    }

    /// 启动并可选显式指定旧版数据目录（传给 ServiceOptions::legacy_data_dir；
    /// 迁移失败时 ServiceOptions::new 返回初始化错误，不会以空库静默继续）。
    pub fn start_with_legacy_dir(
        opts: BackendOptions,
        legacy_dir: Option<PathBuf>,
    ) -> Result<Arc<Backend>, String> {
        std::fs::create_dir_all(&opts.data_dir)
            .map_err(|e| format!("创建数据目录失败 ({}): {e}", opts.data_dir.display()))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("jsh-desktop-svc")
            .build()
            .map_err(|e| format!("创建 tokio runtime 失败: {e}"))?;
        let handle = runtime.handle().clone();

        let mut sopts = ServiceOptions::new(&opts.data_dir);
        sopts.ensure_default_local_profile = true;
        sopts.respond_to_dsr = false;
        sopts.local_only = opts.local_only;
        sopts.migrate_legacy_app_data = opts.migrate_legacy_app_data;
        if let Some(dir) = legacy_dir {
            sopts.legacy_data_dir = Some(dir);
            sopts.migrate_legacy_app_data = true;
        }
        sopts.run_legacy_migrations = true;
        sopts.init_logging = opts.init_logging;
        // Built-in MCP HTTP service (reconciles saved settings when enabled).
        sopts.start_mcp_http = true;

        let service =
            Arc::new(AppService::new(sopts).map_err(|e| format!("初始化共享服务失败: {e}"))?);
        // Install the metrics sink before `start_with_handle` so sessions created
        // during startup (and opened later) can push their metric payloads.
        // The service's sink is process-global (OnceLock), so fan out through a
        // process-wide list of Weak queue pointers. Multiple Backends can exist
        // in one process (selftest); dead queues are pruned as they drop.
        let events: Arc<Mutex<VecDeque<UiEvent>>> = Arc::new(Mutex::new(VecDeque::new()));
        {
            let mut list = lock(metrics_route());
            list.retain(|w| w.strong_count() > 0);
            list.push(Arc::downgrade(&events));
        }
        let routes = metrics_route().clone();
        service.install_metrics_sink(Arc::new(move |sid, payload| {
            let sid_str = sid.get().to_string();
            let mut list = lock(&routes);
            list.retain(|w| w.strong_count() > 0);
            for q in list.iter().filter_map(Weak::upgrade) {
                push_ui_event(
                    &q,
                    UiEvent::Metrics {
                        sid: sid_str.clone(),
                        payload: payload.clone(),
                    },
                );
            }
        }));
        service
            .start_with_handle(&handle)
            .map_err(|e| format!("启动共享服务后台任务失败: {e}"))?;

        let prefs_path = opts.data_dir.join(PREFS_FILE_NAME);
        // Protect an existing preferences file that cannot be parsed (corrupt
        // JSON, newer schemaVersion, permission denied, non-regular path) from
        // being replaced by defaults on startup/exit/settings changes.
        let prefs_protection = match inspect_native_prefs(&prefs_path) {
            NativePrefsRead::Protected { reason, .. } => Some(reason.to_string()),
            NativePrefsRead::Missing | NativePrefsRead::Loaded(_) => None,
        };
        let backend = Arc::new(Backend {
            service,
            handle,
            runtime: Mutex::new(Some(runtime)),
            events,
            gfx_inbox: Arc::new(crate::graphics::GfxInbox::new()),
            gfx_inputs: Mutex::new(HashMap::new()),
            dir_pending: Arc::new(Mutex::new(HashMap::new())),
            dir_sessions: Arc::new(Mutex::new(HashMap::new())),
            data_dir: opts.data_dir.clone(),
            prefs_path,
            prefs_protection: Mutex::new(prefs_protection),
            next_token: AtomicU64::new(1),
        });
        backend.spawn_event_pump();

        if opts.seed_demo {
            match seed_demo_profiles(&backend.service) {
                Ok(true) => eprintln!("[seed] 已在 {} 写入演示连接", opts.data_dir.display()),
                Ok(false) => eprintln!("[seed] 数据目录已有连接，跳过演示种子"),
                Err(e) => {
                    backend.shutdown(&[]);
                    return Err(format!("写入演示数据失败: {e}"));
                }
            }
        }
        Ok(backend)
    }

    pub fn service(&self) -> &Arc<AppService> {
        &self.service
    }

    #[allow(dead_code)] // reserved for future async workers / tests
    pub fn handle(&self) -> &tokio::runtime::Handle {
        &self.handle
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Bounded binary graphics frame inbox shared with the desktop `FrameSink`.
    pub fn gfx_inbox(&self) -> &Arc<crate::graphics::GfxInbox> {
        &self.gfx_inbox
    }

    /// Queue one graphics input event on a per-session ordered channel. Events
    /// are delivered to `AppService::send_input` sequentially by a dedicated tokio
    /// task so key/mouse/clipboard ordering is preserved. Mouse moves are dropped
    /// when the channel is congested; other events wait for capacity.
    pub fn spawn_gfx_input(&self, sid: String, target: String, event: InputEvent) {
        let mut map = lock(&self.gfx_inputs);
        let tx = map
            .entry(sid.clone())
            .or_insert_with(|| {
                let (tx, mut rx) = mpsc::channel::<InputEvent>(512);
                let service = self.service.clone();
                let sid_task = sid.clone();
                let target_task = target.clone();
                self.handle.spawn(async move {
                    while let Some(ev) = rx.recv().await {
                        let _ = service.send_input(&sid_task, ev, &target_task).await;
                    }
                });
                tx
            })
            .clone();
        match tx.try_send(event) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(ev)) => {
                if matches!(ev, InputEvent::MouseMove { .. }) {
                    // High-frequency motion: dropping a coalesced move is safe (the next
                    // move carries the new coordinate); clicks/keys/clipboard are not dropped.
                    return;
                }
                let handle = self.handle.clone();
                handle.spawn(async move {
                    let _ = tx.send(ev).await;
                });
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    /// Drop the ordered input channel for a closed session (task exits).
    pub fn close_gfx_input(&self, sid: &str) {
        lock(&self.gfx_inputs).remove(sid);
    }

    #[allow(dead_code)]
    pub fn prefs_path(&self) -> &Path {
        &self.prefs_path
    }

    pub fn next_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::SeqCst)
    }

    /// Push an event from an async worker into the UI queue.
    pub fn push(&self, event: UiEvent) {
        push_ui_event(&self.events, event);
    }

    /// Drain all queued events (called on the UI thread).
    pub fn drain_events(&self) -> Vec<UiEvent> {
        let mut q = lock(&self.events);
        q.drain(..).collect()
    }

    /// Number of pending UI events (coalescing assertions in selftest).
    pub fn queued_event_count(&self) -> usize {
        lock(&self.events).len()
    }

    // ── async worker wrappers ─────────────────────────────────────────────

    /// Connect to a profile by service id. The result arrives as `ConnectDone`.
    pub fn spawn_connect(&self, token: u64, profile_id: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = service.connect(&profile_id).await;
            push_ui_event(&events, UiEvent::ConnectDone { token, result });
        });
    }

    /// Connect to an SSH profile and run a startup command (enter container / attach mux session).
    pub fn spawn_connect_command(&self, token: u64, profile_id: String, command: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = service.connect_with_command(&profile_id, &command).await;
            push_ui_event(&events, UiEvent::ConnectDone { token, result });
        });
    }

    /// Connect to an SSH profile, enter the given container, and bind the
    /// container file channel (files panel accesses container files, not host).
    pub fn spawn_connect_container(
        &self,
        token: u64,
        profile_id: String,
        command: String,
        container: HostContainer,
    ) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = service
                .connect_with_container(&profile_id, &command, container)
                .await;
            push_ui_event(&events, UiEvent::ConnectDone { token, result });
        });
    }

    /// Auto-discover containers / hidden shell sessions on the given SSH session.
    pub fn spawn_discover_host_targets(&self, token: u64, session_id: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = service.discover_host_targets(&session_id).await;
            push_ui_event(
                &events,
                UiEvent::HostTargets {
                    token,
                    session_id,
                    result,
                },
            );
        });
    }

    /// Execute a validated container lifecycle command on an SSH session.
    pub fn spawn_host_container_action(
        &self,
        token: u64,
        session_id: String,
        action_label: String,
        container_name: String,
        command: String,
    ) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = service.run_host_container_action(&session_id, &command).await;
            push_ui_event(
                &events,
                UiEvent::HostTargetsAction {
                    token,
                    session_id,
                    action_label,
                    container_name,
                    result,
                },
            );
        });
    }

    /// Open the default local shell session. `new_local_session` only enqueues
    /// the OpenSession command; `SessionReady` arrives via the event pump.
    pub fn spawn_new_local(&self, token: u64) {
        let result = self.service.new_local_session();
        if let Err(e) = result {
            self.push(UiEvent::ConnectDone {
                token,
                result: Err(e),
            });
        }
    }

    /// Request closing a session (non-blocking; FTP/SMB/SSH cleanup runs async).
    pub fn spawn_close_session(&self, session_id: String) {
        let service = self.service.clone();
        self.handle.spawn(async move {
            let _ =
                tokio::time::timeout(Duration::from_secs(3), service.close_session(&session_id))
                    .await;
        });
    }

    /// Tell the service which session is active.
    pub fn spawn_set_active(&self, session_id: Option<String>) {
        let service = self.service.clone();
        self.handle.spawn(async move {
            let _ = service.set_active_session(session_id.as_deref()).await;
        });
    }

    /// Request a remote directory listing with a client-side correlation token.
    /// SSH/SMB call `service.list_dir` and map the resulting `DirListing` event;
    /// FTP uses the protocol-specific `ftp_list_dir` (the generic command routes
    /// only SFTP/SMB). Errors are reported as `DirListFailed` for the same token.
    pub fn spawn_list_dir(
        &self,
        session_id: String,
        path: String,
        client_token: u64,
        proto: Protocol,
    ) {
        let service = self.service.clone();
        let events = self.events.clone();
        let dir_pending = self.dir_pending.clone();
        let dir_sessions = self.dir_sessions.clone();
        self.handle.spawn(async move {
            if proto == Protocol::Ftp {
                match service.ftp_list_dir(&session_id, Some(path.as_str())).await {
                    Ok(dto) => {
                        let entries = dto
                            .entries
                            .into_iter()
                            .map(|e| DirEntryItem {
                                name: e.name,
                                path: e.path,
                                is_dir: e.is_dir,
                                size: e.size,
                            })
                            .collect();
                        lock(&dir_sessions).remove(&session_id);
                        push_ui_event(
                            &events,
                            UiEvent::DirListing {
                                session_id: Some(session_id),
                                request_id: 0,
                                client_token,
                                path: Some(path),
                                entries,
                            },
                        );
                    }
                    Err(e) => {
                        lock(&dir_sessions).remove(&session_id);
                        push_ui_event(
                            &events,
                            UiEvent::DirListFailed {
                                session_id,
                                client_token,
                                path,
                                message: e,
                            },
                        );
                    }
                }
                return;
            }
            lock(&dir_sessions).insert(session_id.clone(), (client_token, path.clone()));
            match service.list_dir(&session_id, &path).await {
                Ok(request_id) => {
                    // The event may already have been consumed (SMB publishes before
                    // returning); only register the pending mapping while still current.
                    let still_current = lock(&dir_sessions)
                        .get(&session_id)
                        .is_some_and(|(t, _)| *t == client_token);
                    if still_current {
                        lock(&dir_pending).insert(
                            request_id,
                            DirRequest {
                                session_id,
                                client_token,
                                path,
                            },
                        );
                    }
                }
                Err(e) => {
                    let still_current = lock(&dir_sessions)
                        .get(&session_id)
                        .is_some_and(|(t, _)| *t == client_token);
                    if still_current {
                        lock(&dir_sessions).remove(&session_id);
                        push_ui_event(
                            &events,
                            UiEvent::DirListFailed {
                                session_id,
                                client_token,
                                path,
                                message: e,
                            },
                        );
                    }
                }
            }
        });
    }

    /// 查询 SSH 服务端登录审计面（服务端修改对话框打开时）。
    pub fn spawn_server_audit_status(&self, token: u64, sid: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(15),
                service.ssh_server_audit_status(&sid),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err("查询超时（15 秒）".to_string()),
            };
            events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(UiEvent::ServerAudit { token, result });
        });
    }

    /// 执行 SSH 服务端审计面修改动作（remove_current_login 等）。
    pub fn spawn_server_modify(&self, token: u64, sid: String, action: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let act = action.clone();
            // 去除本次登录在超大 wtmp/btmp 目标上可能需十余秒；给足 90 秒并避免误报超时。
            let result = match tokio::time::timeout(
                Duration::from_secs(90),
                service.ssh_server_modify(&sid, &act),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err("修改超时（90 秒）".to_string()),
            };
            events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(UiEvent::ServerModifyDone {
                    token,
                    action,
                    result,
                });
        });
    }

    /// 保存本次登录到本机日志（无条件 mandatory 写入 commands.log）。
    pub fn spawn_server_save_login(&self, token: u64, sid: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(10),
                service.ssh_save_login_audit(&sid),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err("保存本次登录超时（10 秒）".to_string()),
            };
            events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(UiEvent::ServerModifyDone {
                    token,
                    action: "save_login".into(),
                    result,
                });
        });
    }

    /// 读取本机 ssh-agent 身份列表（连接编辑器 Agent 多选；失败展示原因）。
    pub fn spawn_agent_identities(&self, token: u64) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result =
                match tokio::time::timeout(Duration::from_secs(8), service.list_agent_identities())
                    .await
                {
                    Ok(r) => r,
                    Err(_) => Err("查询 ssh-agent 超时（8 秒）".to_string()),
                };
            events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(UiEvent::AgentIdentities { token, result });
        });
    }

    /// SSH 就地重连（同一 sid）：失败时保留标签与终端缓冲，可继续退避重试。
    pub fn spawn_reconnect_session(
        &self,
        token: u64,
        tab_id: i32,
        sid: String,
        profile_id: String,
    ) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let tab = tab_id.to_string();
            let result = match tokio::time::timeout(
                Duration::from_secs(30),
                service.reconnect_session(&sid, &profile_id, &tab),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err("重连超时（30 秒）".to_string()),
            };
            events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(UiEvent::ReconnectDone {
                    token,
                    tab_id,
                    result,
                });
        });
    }

    /// 连接编辑器「测试连接」：在 tokio runtime 上执行真实握手/认证并回传逐步日志。
    pub fn spawn_connection_test(&self, token: u64, input: TestConnectionInput) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result =
                match tokio::time::timeout(Duration::from_secs(25), service.test_connection(input))
                    .await
                {
                    Ok(r) => r,
                    Err(_) => Err("测试连接超时（25 秒）".to_string()),
                };
            events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(UiEvent::ConnectionTestDone { token, result });
        });
    }

    /// Run a file / transfer job on the tokio runtime; results arrive as
    /// `FileDone` (or `FileContent` for reads).
    pub fn spawn_file_job(&self, token: u64, job: FileJob) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            if let FileJob::Inspect {
                proto,
                sid,
                path,
                nested,
            } = &job
            {
                let kind = match proto {
                    Protocol::Local => "local",
                    Protocol::Ftp => "ftp",
                    Protocol::Smb => "smb",
                    _ => "sftp",
                };
                let result = service
                    .inspect_file(kind, sid.as_deref().unwrap_or(""), path, nested.clone())
                    .await;
                push_ui_event(&events, UiEvent::FileInspected { token, result });
                return;
            }
            if matches!(job, FileJob::ReadFile { .. }) {
                let result = match &job {
                    FileJob::ReadFile { proto, sid, path } => {
                        read_file_job(&service, *proto, sid.as_deref(), path).await
                    }
                    _ => unreachable!(),
                };
                push_ui_event(&events, UiEvent::FileContent { token, job, result });
                return;
            }
            let result = run_file_job(&service, &job).await;
            push_ui_event(&events, UiEvent::FileDone { token, job, result });
        });
    }

    /// Run `AppService::test_ai` / `list_ai_models` off the UI thread.
    pub fn spawn_ai_probe(&self, token: u64, kind: AiProbeKind, settings: AppSettings) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let (result, models) = match kind {
                AiProbeKind::Test => (service.test_ai(settings).await, Vec::new()),
                AiProbeKind::Models => match service.list_ai_models(settings).await {
                    Ok(list) if list.is_empty() => (Err("端点返回了空的模型列表".into()), list),
                    Ok(list) => (
                        Ok(format!("共 {} 个模型：{}", list.len(), list.join(", "))),
                        list,
                    ),
                    Err(e) => (Err(e), Vec::new()),
                },
            };
            push_ui_event(
                &events,
                UiEvent::AiProbeDone {
                    token,
                    kind,
                    result,
                    models,
                },
            );
        });
    }

    /// Answer a pending AI tool confirmation (`ai_confirm_tool`) off the UI thread.
    pub fn spawn_ai_confirm(&self, request_id: u64, call_id: String, allow: bool) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = service.ai_confirm_tool(request_id, &call_id, allow).await;
            push_ui_event(
                &events,
                UiEvent::AiConfirmDone {
                    request_id,
                    call_id,
                    allow,
                    result,
                },
            );
        });
    }

    /// Async MCP status refresh (`service.mcp_status`).
    // ── 在线更新（GitHub Releases）异步任务 ─────────────────────────────
    /// 异步检查更新（30 秒超时）。
    pub fn spawn_update_check(&self) {
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(30),
                crate::updater::check_for_update(),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err("检查更新超时（30 秒）".into()),
            };
            push_ui_event(&events, UiEvent::UpdateCheck(result));
        });
    }

    /// 异步下载更新包并上报进度；成功后回传本地路径。
    pub fn spawn_update_download(
        &self,
        token: u64,
        asset_url: String,
        asset_name: String,
        checksums_url: Option<String>,
    ) {
        let events = self.events.clone();
        let events_for_progress = self.events.clone();
        self.handle.spawn(async move {
            let emit = move |ev: crate::updater::UpdateProgressEvent| {
                push_ui_event(&events_for_progress, UiEvent::UpdateProgress(ev));
            };
            let result = crate::updater::download_update(
                &asset_url,
                &asset_name,
                checksums_url.as_deref(),
                emit,
            )
            .await;
            push_ui_event(&events, UiEvent::UpdateDownloadDone { token, result });
        });
    }

    /// 启动已校验的安装包；调用方收到成功事件后退出应用。
    pub fn spawn_update_install(&self, file_path: String) {
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = crate::updater::install_downloaded_update(&file_path);
            push_ui_event(&events, UiEvent::UpdateInstallDone(result));
        });
    }

    /// SMB 受限管理员状态查询（15 秒超时）。
    pub fn spawn_smb_ram_status(&self, sid: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(15),
                service.smb_restricted_admin_status(&sid),
            )
            .await
            {
                Ok(Ok(dto)) => Ok((dto.status, dto.label)),
                Ok(Err(e)) => Err(e),
                Err(_) => Err("查询受限管理员状态超时（15 秒）".into()),
            };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::SmbRamStatus(result)),
            );
        });
    }

    /// SMB 受限管理员写入启用并回读验证。
    pub fn spawn_smb_ram_enable(&self, sid: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(20),
                service.smb_enable_restricted_admin(&sid),
            )
            .await
            {
                Ok(Ok(dto)) => Ok((dto.changed, dto.before_label, dto.after_label)),
                Ok(Err(e)) => Err(e),
                Err(_) => Err("启用受限管理员超时（20 秒）".into()),
            };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::SmbRamEnable(result)),
            );
        });
    }

    pub fn spawn_mcp_status(&self) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result =
                match tokio::time::timeout(Duration::from_secs(10), service.mcp_status()).await {
                    Ok(Ok(list)) => Ok(list
                        .into_iter()
                        .filter_map(|v| {
                            let id = v.get("id")?.as_str()?.to_string();
                            let info = match v.get("serverInfo") {
                                Some(serde_json::Value::String(s)) => s.clone(),
                                Some(serde_json::Value::Null) | None => String::new(),
                                Some(other) => other.to_string(),
                            };
                            Some((id, info))
                        })
                        .collect()),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err("获取 MCP 状态超时（10 秒）".into()),
                };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::McpStatus(result)),
            );
        });
    }

    /// Async MCP connect (`service.mcp_connect`, 15s timeout).
    pub fn spawn_mcp_connect(&self, id: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result =
                match tokio::time::timeout(Duration::from_secs(15), service.mcp_connect(&id)).await
                {
                    Ok(r) => r,
                    Err(_) => Err("连接 MCP 服务器超时（15 秒）".into()),
                };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::McpConnect { id, result }),
            );
        });
    }

    /// Async MCP disconnect.
    pub fn spawn_mcp_disconnect(&self, id: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result =
                match tokio::time::timeout(Duration::from_secs(10), service.mcp_disconnect(&id))
                    .await
                {
                    Ok(r) => r,
                    Err(_) => Err("断开 MCP 服务器超时（10 秒）".into()),
                };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::McpDisconnect { id, result }),
            );
        });
    }

    /// Async MCP tool list (`service.mcp_list_tools`).
    pub fn spawn_mcp_tools(&self, id: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result =
                match tokio::time::timeout(Duration::from_secs(10), service.mcp_list_tools(&id))
                    .await
                {
                    Ok(Ok(tools)) => {
                        Ok(tools.into_iter().map(|t| (t.name, t.description)).collect())
                    }
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err("读取 MCP 工具列表超时（10 秒）".into()),
                };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::McpTools { id, result }),
            );
        });
    }

    /// Async manual MCP tool call (`service.mcp_call_tool`, 30s timeout).
    pub fn spawn_mcp_call_tool(
        &self,
        token: u64,
        server: String,
        tool: String,
        args: serde_json::Value,
        confirmed: bool,
    ) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(30),
                service.mcp_call_tool(&server, &tool, args, confirmed),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err("MCP 工具调用超时（30 秒）".into()),
            };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::McpCall {
                    token,
                    server,
                    tool,
                    confirmed,
                    result,
                }),
            );
        });
    }

    /// Async real-time apply for built-in MCP HTTP service.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_mcp_http_apply(
        &self,
        enabled: bool,
        host: String,
        port: u16,
        grant_level: String,
        allow_local_fs: bool,
        allowed_tags: Vec<String>,
        allowed_hosts: Vec<String>,
        local_root: String,
    ) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(10),
                service.mcp_http_apply(
                    enabled,
                    &host,
                    port,
                    &grant_level,
                    allow_local_fs,
                    allowed_tags,
                    allowed_hosts,
                    &local_root,
                ),
            )
            .await
            {
                Ok(Ok(res)) => Ok((
                    McpHttpStatusView::from(&res.status),
                    res.newly_generated_token,
                )),
                Ok(Err(e)) => Err(e),
                Err(_) => Err("应用 MCP HTTP 服务配置超时（10 秒）".into()),
            };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::McpHttpApply(result)),
            );
        });
    }

    /// Async rotate MCP HTTP bearer token.
    pub fn spawn_mcp_http_rotate_token(&self) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(10),
                service.mcp_http_rotate_token(),
            )
            .await
            {
                Ok(Ok(res)) => Ok((
                    McpHttpStatusView::from(&res.status),
                    res.newly_generated_token,
                )),
                Ok(Err(e)) => Err(e),
                Err(_) => Err("轮换 MCP Auth Token 超时（10 秒）".into()),
            };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::McpHttpRotate(result)),
            );
        });
    }

    /// Change vault master passphrase on the blocking pool (Argon2).
    pub fn spawn_vault_change_passphrase(&self, old_pass: String, new_pass: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let svc = service.clone();
            let joined = tokio::task::spawn_blocking(move || {
                svc.vault_change_passphrase(&old_pass, &new_pass)
            })
            .await;
            let result = match joined {
                Ok(r) => r,
                Err(e) => Err(format!("修改主口令任务失败: {e}")),
            };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::VaultChange(result)),
            );
        });
    }

    /// Export encrypted-credentials JSON to `path` on the blocking pool.
    /// The JSON content never enters the UI event queue or logs.
    pub fn spawn_vault_export(&self, passphrase: String, path: PathBuf) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let svc = service.clone();
            let joined = tokio::task::spawn_blocking(move || -> Result<(u64, String), String> {
                let json = svc.vault_export(&passphrase)?;
                write_vault_export_file(&path, &json)?;
                let bytes = json.len() as u64;
                Ok((bytes, path.display().to_string()))
            })
            .await;
            let result = match joined {
                Ok(r) => r,
                Err(e) => Err(format!("导出凭证任务失败: {e}")),
            };
            push_ui_event(
                &events,
                UiEvent::SettingsAsync(SettingsAsync::VaultExport(result)),
            );
        });
    }

    /// Run a vault operation on the blocking pool (Argon2 is CPU heavy).
    pub fn spawn_vault_op(&self, token: u64, op: VaultOp, passphrase: String) {
        let service = self.service.clone();
        let events = self.events.clone();
        self.handle.spawn(async move {
            let svc = service.clone();
            let joined = tokio::task::spawn_blocking(move || match op {
                VaultOp::Initialize => svc.vault_initialize(&passphrase),
                VaultOp::Unlock => svc.vault_unlock(&passphrase),
                VaultOp::Lock => svc.vault_lock(),
                VaultOp::Reset { delete_profiles } => svc.vault_reset(delete_profiles),
            })
            .await;
            let result = match joined {
                Ok(r) => r,
                Err(e) => Err(format!("保险库任务异常: {e}")),
            };
            push_ui_event(&events, UiEvent::VaultDone { token, op, result });
        });
    }

    // ── preferences ───────────────────────────────────────────────────────

    /// Description of a protected/unreadable native preferences file, if any.
    /// A cached protection is re-inspected against the current path so moving /
    /// repairing the original file allows an explicit retry to save again.
    pub fn prefs_protection(&self) -> Option<String> {
        let cached = lock(&self.prefs_protection).clone();
        cached.as_ref()?;
        match inspect_native_prefs(&self.prefs_path) {
            NativePrefsRead::Protected { reason, .. } => {
                let fresh = reason.to_string();
                *lock(&self.prefs_protection) = Some(fresh.clone());
                Some(fresh)
            }
            NativePrefsRead::Missing | NativePrefsRead::Loaded(_) => {
                *lock(&self.prefs_protection) = None;
                None
            }
        }
    }

    /// Load `native-preferences.json`; missing files fall back to defaults. A
    /// corrupt / too-new file is protected (see `prefs_protection`) and the UI
    /// starts with defaults without writing anything back.
    pub fn load_prefs(&self) -> NativePreferences {
        if let Some(err) = self.prefs_protection() {
            eprintln!("warning: 读取原生偏好失败，已保护原文件不被覆盖 ({err})");
            return NativePreferences::default();
        }
        match inspect_native_prefs(&self.prefs_path) {
            NativePrefsRead::Missing => NativePreferences::default(),
            NativePrefsRead::Loaded(p) => p,
            NativePrefsRead::Protected { reason, .. } => {
                let err = reason.to_string();
                *lock(&self.prefs_protection) = Some(err.clone());
                eprintln!("warning: 读取原生偏好失败，已保护原文件不被覆盖 ({err})");
                NativePreferences::default()
            }
        }
    }

    /// Atomically persist native preferences (refused while the original file
    /// is protected after a read error).
    pub fn save_prefs(&self, prefs: &NativePreferences) -> Result<(), String> {
        if let Some(err) = self.prefs_protection() {
            return Err(format!(
                "原生偏好文件读取失败，已保护原文件不被覆盖；请修复/移走原文件或明确重置后再保存（{err}）"
            ));
        }
        let guard = NativePrefsGuard::open(&self.prefs_path);
        match guard.save(prefs) {
            Ok(()) => Ok(()),
            Err(e) => {
                if let NativePrefsRead::Protected { reason, .. } = guard.state() {
                    *lock(&self.prefs_protection) = Some(reason.to_string());
                }
                Err(format!("保存原生偏好失败: {e}"))
            }
        }
    }

    /// User-confirmed recovery for a protected preferences file: copy the
    /// original bytes to a sibling backup file first, then atomically replace
    /// the destination with defaults via `NativePrefsGuard::reset_explicitly`.
    /// Never called automatically.
    pub fn backup_and_reset_prefs_explicitly(
        &self,
    ) -> Result<(Option<PathBuf>, NativePreferences), String> {
        let backup = if self.prefs_path.exists() {
            let meta = std::fs::metadata(&self.prefs_path)
                .map_err(|e| format!("读取受保护偏好文件信息失败：{e}"))?;
            if !meta.is_file() {
                return Err("偏好路径不是普通文件，无法备份（未改动原路径）".into());
            }
            let bytes = std::fs::read(&self.prefs_path)
                .map_err(|e| format!("读取受保护偏好文件失败（未改动原文件）：{e}"))?;
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let parent = self
                .prefs_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let mut written = None;
            for attempt in 0..32u32 {
                let candidate = parent.join(format!(
                    "{}.backup-{nanos}-{}-{attempt}.bak",
                    PREFS_FILE_NAME,
                    std::process::id()
                ));
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(mut f) => {
                        if let Err(e) = f.write_all(&bytes).and_then(|_| f.sync_all()) {
                            let _ = std::fs::remove_file(&candidate);
                            return Err(format!("写入偏好备份失败（未改动原文件）：{e}"));
                        }
                        written = Some(candidate);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        return Err(format!("创建偏好备份失败（未改动原文件）：{e}"));
                    }
                }
            }
            match written {
                Some(p) => Some(p),
                None => return Err("无法创建唯一偏好备份文件（未改动原文件）".into()),
            }
        } else {
            None
        };
        let defaults = NativePreferences::default();
        let guard = NativePrefsGuard::open(&self.prefs_path);
        guard.reset_explicitly(&defaults).map_err(|e| {
            format!(
                "显式重置原生偏好失败（备份已保留{}）：{e}",
                backup
                    .as_ref()
                    .map(|p| format!("：{}", p.display()))
                    .unwrap_or_default()
            )
        })?;
        *lock(&self.prefs_protection) = None;
        Ok((backup, defaults))
    }

    /// Import a legacy WebView preferences export into `native-preferences.json`
    /// (idempotent merge via `jsh-prefs`).
    pub fn import_legacy_preferences(&self, source: &Path) -> Result<MigrationReport, String> {
        if let Some(err) = self.prefs_protection() {
            return Err(format!(
                "原生偏好文件受保护，未导入以保留原文件不被覆盖（{err}）；请先备份并显式重置"
            ));
        }
        let prefs = self.load_prefs();
        let mut associated = self.service.list_groups();
        for g in &prefs.groups {
            if !associated.iter().any(|x| x == g) {
                associated.push(g.clone());
            }
        }
        let options = ImportOptions {
            platform: Platform::current(),
            associated_groups: associated,
            workspace_size: Some((1440.0, 900.0)),
        };
        migrate_file_with_options(source, &self.prefs_path, &options)
            .map_err(|e| format!("导入旧端偏好失败: {e}"))
    }

    // ── shutdown ──────────────────────────────────────────────────────────

    /// Best-effort close of active sessions, stop background tasks and shut the
    /// tokio runtime down. Idempotent.
    pub fn shutdown(&self, session_ids: &[String]) {
        if !session_ids.is_empty() {
            let service = self.service.clone();
            let sids: Vec<String> = session_ids.to_vec();
            self.handle.block_on(async move {
                for sid in sids {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(700),
                        service.close_session(&sid),
                    )
                    .await;
                }
            });
        }
        self.service.shutdown();
        lock(&self.gfx_inputs).clear();
        let rt = lock(&self.runtime).take();
        if let Some(rt) = rt {
            rt.shutdown_timeout(Duration::from_millis(400));
        }
    }

    fn spawn_event_pump(self: &Arc<Self>) {
        let mut rx = self.service.subscribe_events();
        let events = self.events.clone();
        let service = self.service.clone();
        let dir_pending = self.dir_pending.clone();
        let dir_sessions = self.dir_sessions.clone();
        self.handle.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        let mapped = map_event(&service, ev, &dir_pending, &dir_sessions);
                        if let Some(ue) = mapped {
                            push_ui_event(&events, ue);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        eprintln!("[backend] event bus lagged by {n}; requesting resync");
                        // 旧版 sessionReconcile：用运行时权威快照补齐可能丢失的会话事件。
                        let runtime = service.runtime();
                        let sessions = runtime
                            .sessions_snapshot()
                            .into_iter()
                            .filter(|s| !runtime.is_headless_session(s.id))
                            .map(|s| SessionSnapshotEntry {
                                session_id: s.id.get().to_string(),
                                profile_id: s.profile_id.get().to_string(),
                                state: state_name(&s.state).to_string(),
                            })
                            .collect();
                        push_ui_event(&events, UiEvent::SessionSnapshot { sessions });
                        push_ui_event(&events, UiEvent::ProfilesChanged);
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        // Normal shutdown happens through `Backend::shutdown`; this is only a
        // safety net (service tasks aborted, layout persisted).
        self.service.shutdown();
        if let Some(rt) = self
            .runtime
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            rt.shutdown_timeout(Duration::from_millis(200));
        }
    }
}

/// Process-wide fan-out from the service metrics sink to all live Backend queues.
fn metrics_route() -> &'static Arc<Mutex<Vec<Weak<Mutex<VecDeque<UiEvent>>>>>> {
    static ROUTE: OnceLock<Arc<Mutex<Vec<Weak<Mutex<VecDeque<UiEvent>>>>>>> = OnceLock::new();
    ROUTE.get_or_init(|| Arc::new(Mutex::new(Vec::new())))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn push_ui_event(events: &Arc<Mutex<VecDeque<UiEvent>>>, event: UiEvent) {
    let mut q = lock(events);
    if let UiEvent::TerminalOutput { session_id, bytes } = &event {
        // Coalesce consecutive output chunks for the same session.
        if let Some(UiEvent::TerminalOutput {
            session_id: last_sid,
            bytes: last_bytes,
        }) = q.back_mut()
        {
            if last_sid == session_id && last_bytes.len() + bytes.len() <= COALESCE_OUTPUT_LIMIT {
                last_bytes.extend_from_slice(bytes);
                return;
            }
        }
    }
    // Metrics: keep only the latest payload per session (coalesce in place so a
    // slow UI pump never accumulates stale samples).
    if let UiEvent::Metrics { sid, payload } = &event {
        if let Some(UiEvent::Metrics {
            payload: existing_payload,
            ..
        }) = q
            .iter_mut()
            .rev()
            .find(|e| matches!(e, UiEvent::Metrics { sid: s, .. } if s == sid))
        {
            *existing_payload = payload.clone();
            return;
        }
    }
    // Coalesce consecutive AI token deltas for the same request/session.
    if let UiEvent::AiToken {
        request_id,
        session_id,
        token,
    } = &event
    {
        if let Some(UiEvent::AiToken {
            request_id: last_req,
            session_id: last_sid,
            token: last_token,
        }) = q.back_mut()
        {
            if last_req == request_id
                && last_sid == session_id
                && last_token.len() + token.len() <= COALESCE_OUTPUT_LIMIT
            {
                last_token.push_str(token);
                return;
            }
        }
    }
    if q.len() >= MAX_EVENT_QUEUE {
        // 优先丢弃高频可恢复事件（终端流 / 监控指标），保护 SessionReady / SessionState / FileDone 等关键状态事件。
        if let Some(pos) = q
            .iter()
            .position(|e| matches!(e, UiEvent::TerminalOutput { .. } | UiEvent::Metrics { .. }))
        {
            q.remove(pos);
        } else {
            q.pop_front();
        }
    }
    q.push_back(event);
}

fn state_name(state: &SessionState) -> &'static str {
    match state {
        SessionState::Disconnected => "disconnected",
        SessionState::Connecting => "connecting",
        SessionState::Authenticating => "authenticating",
        SessionState::Ready => "ready",
        SessionState::Active => "active",
        SessionState::Suspended => "suspended",
        SessionState::Failed => "failed",
        SessionState::Disconnecting => "disconnecting",
    }
}

fn map_event(
    service: &Arc<AppService>,
    ev: Event,
    dir_pending: &Arc<Mutex<HashMap<u64, DirRequest>>>,
    dir_sessions: &Arc<Mutex<HashMap<String, (u64, String)>>>,
) -> Option<UiEvent> {
    let rt = service.runtime();
    match ev {
        Event::SessionReady {
            session_id,
            tab_id,
        } => {
            if rt.is_headless_session(session_id) || rt.is_headless_tab(tab_id) {
                return None;
            }
            let sid = session_id.get().to_string();
            let profile_id = rt
                .sessions_snapshot()
                .into_iter()
                .find(|s| s.id == session_id)
                .map(|s| s.profile_id.get().to_string());
            Some(UiEvent::SessionReady {
                session_id: sid,
                profile_id,
                service_tab_id: Some(tab_id.get()),
            })
        }
        Event::SessionStateChanged { session_id, state } => {
            if rt.is_headless_session(session_id) {
                return None;
            }
            Some(UiEvent::SessionState {
                session_id: session_id.get().to_string(),
                state: state_name(&state).to_string(),
            })
        }
        Event::TerminalOutput { session_id, chunk } => {
            if rt.is_headless_session(session_id) {
                return None;
            }
            Some(UiEvent::TerminalOutput {
                session_id: session_id.get().to_string(),
                bytes: chunk,
            })
        }
        Event::ShellCwdChanged { session_id, path } => {
            if rt.is_headless_session(session_id) {
                return None;
            }
            Some(UiEvent::ShellCwd {
                session_id: session_id.get().to_string(),
                path,
            })
        }
        Event::DirListing {
            request_id,
            entries,
            session_id,
        } => {
            if session_id.is_some_and(|s| rt.is_headless_session(s)) {
                return None;
            }
            let mut sid = session_id.map(|s| s.get().to_string());
            let mut client_token = 0u64;
            let mut path = None;
            if let Some(req) = lock(dir_pending).remove(&request_id) {
                if sid.is_none() {
                    sid = Some(req.session_id.clone());
                }
                client_token = req.client_token;
                path = Some(req.path);
                let mut sess = lock(dir_sessions);
                if sess
                    .get(&req.session_id)
                    .is_some_and(|(t, _)| *t == req.client_token)
                {
                    sess.remove(&req.session_id);
                }
            } else if let Some(s) = sid.as_deref() {
                let mut sess = lock(dir_sessions);
                if let Some((tok, p)) = sess.get(s).cloned() {
                    client_token = tok;
                    path = Some(p);
                    sess.remove(s);
                }
            }
            Some(UiEvent::DirListing {
                session_id: sid,
                request_id,
                client_token,
                path,
                entries: entries
                    .into_iter()
                    .map(|e| DirEntryItem {
                        name: e.name,
                        path: e.path,
                        is_dir: e.is_dir,
                        size: e.size,
                    })
                    .collect(),
            })
        }
        Event::SudoStateChanged {
            session_id,
            state,
            detail,
        } => {
            if rt.is_headless_session(session_id) {
                return None;
            }
            Some(UiEvent::SudoState {
                session_id: session_id.get().to_string(),
                state: format!("{state:?}"),
                detail,
            })
        }
        Event::AuthReport {
            session_id,
            method,
            detail,
        } => {
            if rt.is_headless_session(session_id) {
                return None;
            }
            Some(UiEvent::AuthReport {
                session_id: session_id.get().to_string(),
                method,
                detail,
            })
        }
        Event::TransferEvent {
            task_id,
            done,
            total,
            state,
            name,
            error,
            ..
        } => Some(UiEvent::Transfer {
            task_id: task_id.get(),
            done,
            total,
            state,
            name,
            error,
        }),
        Event::TransferProgress {
            id,
            bytes_done,
            bytes_total,
            state,
        } => Some(UiEvent::Transfer {
            task_id: id.get(),
            done: bytes_done,
            total: bytes_total,
            state,
            name: String::new(),
            error: None,
        }),
        Event::ProfileList { .. } => Some(UiEvent::ProfilesChanged),
        Event::SettingsChanged => Some(UiEvent::SettingsChanged),
        Event::RdpClipboard { session_id, text } => {
            if rt.is_headless_session(session_id) {
                return None;
            }
            Some(UiEvent::RdpClipboard {
                session_id: session_id.get().to_string(),
                text,
            })
        }
        Event::RdpFilesReceived {
            session_id,
            dir,
            files,
            copied,
            error,
        } => {
            if rt.is_headless_session(session_id) {
                return None;
            }
            Some(UiEvent::RdpFiles {
                session_id: session_id.get().to_string(),
                dir,
                files,
                copied,
                error,
            })
        }
        Event::Error { error, request_id } => {
            if let Some(req) = lock(dir_pending).remove(&request_id) {
                let mut sess = lock(dir_sessions);
                if sess
                    .get(&req.session_id)
                    .is_some_and(|(t, _)| *t == req.client_token)
                {
                    sess.remove(&req.session_id);
                }
                Some(UiEvent::DirListFailed {
                    session_id: req.session_id,
                    client_token: req.client_token,
                    path: req.path,
                    message: error.to_string(),
                })
            } else {
                // Fallback for the rare race where the runtime publishes the error
                // before `list_dir` returns its request_id: if exactly one listing
                // is pending, attribute the error to it.
                let fallback = {
                    let mut sess = lock(dir_sessions);
                    if sess.len() == 1 {
                        let sid = sess.keys().next().cloned().unwrap_or_default();
                        sess.remove(&sid).map(|(tok, p)| (sid, tok, p))
                    } else {
                        None
                    }
                };
                if let Some((session_id, client_token, path)) = fallback {
                    Some(UiEvent::DirListFailed {
                        session_id,
                        client_token,
                        path,
                        message: error.to_string(),
                    })
                } else {
                    Some(UiEvent::Error {
                        message: error.to_string(),
                    })
                }
            }
        }
        Event::AiThinking {
            request_id,
            session_id,
            text,
        } => Some(UiEvent::AiThinking {
            request_id,
            session_id: session_id.map(|s| s.get().to_string()),
            text,
        }),
        Event::AiToken {
            request_id,
            session_id,
            token,
        } => Some(UiEvent::AiToken {
            request_id,
            session_id: session_id.map(|s| s.get().to_string()),
            token,
        }),
        Event::AiToolCall {
            request_id,
            session_id,
            call_id,
            server,
            tool,
            args_summary,
            risk,
            status,
            result_summary,
        } => Some(UiEvent::AiToolCall {
            request_id,
            session_id: session_id.map(|s| s.get().to_string()),
            call_id,
            server,
            tool,
            args_summary,
            risk,
            status,
            result_summary,
        }),
        Event::AiDone {
            request_id,
            session_id,
            reason,
        } => Some(UiEvent::AiDone {
            request_id,
            session_id: session_id.map(|s| s.get().to_string()),
            reason,
        }),
        Event::Info { message } => Some(UiEvent::Info { message }),
        // FrameUpdated is consumed by the AppService frame bridge (GfxHub/JGF1) and
        // delivered via `gfx_inbox` (UIFrame packets; not the generic UiEvent queue).
        Event::FrameUpdated { .. } | Event::CommandBlock { .. } => None,
    }
}

fn require_sid(sid: Option<&str>) -> Result<&str, String> {
    sid.filter(|s| !s.is_empty())
        .ok_or_else(|| "会话尚未就绪".to_string())
}

fn join_service_path(proto: Protocol, dir: &str, name: &str) -> String {
    match proto {
        Protocol::Local => {
            if dir.is_empty() || dir == "@drives" {
                name.to_string()
            } else {
                Path::new(dir).join(name).to_string_lossy().to_string()
            }
        }
        Protocol::Smb => {
            let d = dir.trim_matches('/');
            if d.is_empty() {
                name.to_string()
            } else {
                format!("{d}/{name}")
            }
        }
        _ => {
            let d = dir.trim_end_matches('/');
            if d.is_empty() {
                format!("/{name}")
            } else {
                format!("{d}/{name}")
            }
        }
    }
}

fn local_file_name(path: &str) -> Result<String, String> {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("无效的本地文件路径: {path}"))
}

/// 本地复制/粘贴到同一目录时自动生成「名称 (副本).ext」避免覆盖自身。
fn unique_local_copy_dest(src_path: &str, dest_dir: &str, name: &str) -> String {
    let base_dest = join_service_path(Protocol::Local, dest_dir, name);
    let src_canon = std::fs::canonicalize(src_path).ok();
    let dst_canon = std::fs::canonicalize(&base_dest).ok();
    let same_file = src_canon.is_some() && src_canon == dst_canon;
    if !same_file && !Path::new(&base_dest).exists() {
        return base_dest;
    }
    let p = Path::new(name);
    let is_dir = Path::new(src_path).is_dir();
    let (stem, ext) = if is_dir {
        (name.to_string(), String::new())
    } else {
        match (
            p.file_stem().and_then(|s| s.to_str()),
            p.extension().and_then(|e| e.to_str()),
        ) {
            (Some(s), Some(e)) if !s.is_empty() && !e.is_empty() => {
                (s.to_string(), format!(".{e}"))
            }
            _ => (name.to_string(), String::new()),
        }
    };
    for n in 1..=999 {
        let candidate_name = if n == 1 {
            format!("{stem} (副本){ext}")
        } else {
            format!("{stem} (副本 {n}){ext}")
        };
        let candidate = join_service_path(Protocol::Local, dest_dir, &candidate_name);
        if !Path::new(&candidate).exists() {
            return candidate;
        }
    }
    base_dest
}

/// 递归复制本地目录（防止把目录复制到自身子目录导致死循环）。
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(usize, usize), String> {
    if !src.is_dir() {
        return Err(format!("源路径不是目录: {}", src.display()));
    }
    let src_canon = std::fs::canonicalize(src).map_err(|e| format!("无法访问源目录: {e}"))?;
    if let Some(parent) = dst.parent() {
        if let Ok(parent_canon) = std::fs::canonicalize(parent) {
            if parent_canon.starts_with(&src_canon) {
                return Err("不能将目录复制到其自身或子目录中".into());
            }
        }
    }
    std::fs::create_dir_all(dst).map_err(|e| format!("创建目标目录失败: {e}"))?;
    let mut files = 0usize;
    let mut dirs = 1usize;
    let entries = std::fs::read_dir(src).map_err(|e| format!("读取目录失败: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("遍历目录项失败: {e}"))?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        let ty = entry
            .file_type()
            .map_err(|e| format!("读取文件类型失败: {e}"))?;
        if ty.is_dir() {
            let (f, d) = copy_dir_recursive(&path, &target)?;
            files += f;
            dirs += d;
        } else if ty.is_file() {
            std::fs::copy(&path, &target).map_err(|e| format!("复制文件失败: {e}"))?;
            files += 1;
        }
    }
    Ok((files, dirs))
}

async fn read_file_job(
    service: &Arc<AppService>,
    proto: Protocol,
    sid: Option<&str>,
    path: &str,
) -> Result<FileContentData, String> {
    let dto = match proto {
        Protocol::Local => service.read_local_file(path)?,
        Protocol::Ssh => service.read_remote_file(require_sid(sid)?, path).await?,
        Protocol::Ftp => service.ftp_read_file(require_sid(sid)?, path).await?,
        Protocol::Smb => service.smb_read_file(require_sid(sid)?, path).await?,
        _ => return Err("当前协议不支持文件编辑".into()),
    };
    Ok(FileContentData {
        content: dto.content,
        binary: dto.binary,
        size: dto.size,
    })
}

async fn run_file_job(service: &Arc<AppService>, job: &FileJob) -> Result<String, String> {
    match job {
        FileJob::Mkdir { proto, sid, path } => match proto {
            Protocol::Local => service.local_mkdir(path),
            Protocol::Ssh => {
                let sid = require_sid(sid.as_deref())?;
                service.file_mkdir(sid, path).await
            }
            Protocol::Ftp => {
                let sid = require_sid(sid.as_deref())?;
                service.ftp_mkdir(sid, path).await
            }
            Protocol::Smb => {
                let sid = require_sid(sid.as_deref())?;
                service.smb_mkdir(sid, path).await
            }
            _ => Err("当前协议不支持新建文件夹".into()),
        }
        .map(|_| String::new()),
        FileJob::Rename {
            proto,
            sid,
            from,
            to,
        } => match proto {
            Protocol::Local => service.local_rename(from, to),
            Protocol::Ssh => {
                let sid = require_sid(sid.as_deref())?;
                service.file_rename(sid, from, to).await
            }
            Protocol::Ftp => {
                let sid = require_sid(sid.as_deref())?;
                service.ftp_rename(sid, from, to).await
            }
            Protocol::Smb => {
                let sid = require_sid(sid.as_deref())?;
                service.smb_rename(sid, from, to).await
            }
            _ => Err("当前协议不支持重命名".into()),
        }
        .map(|_| String::new()),
        FileJob::Chmod {
            proto,
            sid,
            path,
            mode,
        } => match proto {
            Protocol::Ssh => {
                let sid = require_sid(sid.as_deref())?;
                service
                    .file_chmod(sid, path, *mode)
                    .await
                    .map(|_| format!("{:04o}", mode & 0o7777))
            }
            _ => Err("当前协议不支持修改文件权限".into()),
        },
        FileJob::Remove {
            proto,
            sid,
            path,
            is_dir,
        } => match proto {
            Protocol::Local => service
                .local_remove(path)
                .await
                .map(|r| format!("{} 个文件 / {} 个目录", r.files, r.directories)),
            Protocol::Ssh => {
                let sid = require_sid(sid.as_deref())?;
                service.file_remove(sid, path).await.map(|_| String::new())
            }
            Protocol::Ftp => {
                let sid = require_sid(sid.as_deref())?;
                if *is_dir {
                    service
                        .ftp_remove_tree(sid, path)
                        .await
                        .map(|r| format!("{} 个文件 / {} 个目录", r.files, r.directories))
                } else {
                    service.ftp_remove(sid, path).await.map(|_| String::new())
                }
            }
            Protocol::Smb => {
                let sid = require_sid(sid.as_deref())?;
                service.smb_remove(sid, path).await.map(|_| String::new())
            }
            _ => Err("当前协议不支持删除".into()),
        },
        FileJob::Upload {
            proto,
            sid,
            remote_dir,
            local_path,
        } => match proto {
            // FTP 单文件上传使用续传实现并回报实际策略（追加/断点/已完整/全量）。
            Protocol::Ftp => {
                let sid = require_sid(sid.as_deref())?;
                let name = local_file_name(local_path)?;
                let remote = join_service_path(Protocol::Ftp, remote_dir, &name);
                let out = service
                    .ftp_upload_resume(sid, local_path, &remote, Some(false))
                    .await?;
                Ok(if out.already_complete || out.mode == "complete" {
                    format!(
                        "远端文件已完整（{}），无需重传",
                        fmt_bytes(if out.resumed_from > 0 {
                            out.resumed_from
                        } else {
                            out.bytes
                        })
                    )
                } else {
                    match out.mode.as_str() {
                        "append" => format!(
                            "已追加续传（从 {} 起，本次 {} 字节）",
                            fmt_bytes(out.resumed_from),
                            out.bytes
                        ),
                        "rest" => format!(
                            "断点续传成功（REST，从 {} 起，本次 {} 字节）",
                            fmt_bytes(out.resumed_from),
                            out.bytes
                        ),
                        _ => format!("全量上传完成（{} 字节）", out.bytes),
                    }
                })
            }
            Protocol::Local => {
                let name = local_file_name(local_path)?;
                let to = unique_local_copy_dest(local_path, remote_dir, &name);
                service
                    .local_copy(local_path, &to)
                    .await
                    .map(|_| {
                        std::path::Path::new(&to)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(&name)
                            .to_string()
                    })
            }
            Protocol::Ssh => {
                let sid = require_sid(sid.as_deref())?;
                let id = service.start_upload(sid, remote_dir, local_path).await?;
                Ok(format!("任务 #{id} 已加入传输中心"))
            }

            Protocol::Smb => {
                let sid = require_sid(sid.as_deref())?;
                let name = local_file_name(local_path)?;
                let remote = join_service_path(Protocol::Smb, remote_dir, &name);
                let dto = service.smb_upload_file(sid, local_path, &remote).await?;
                Ok(format!("{} 个文件", dto.files))
            }
            _ => Err("当前协议不支持上传".into()),
        },
        FileJob::Download {
            proto,
            sid,
            remote_path,
            local_path,
            resume,
        } => match proto {
            Protocol::Local => service
                .local_copy(remote_path, local_path)
                .await
                .map(|_| String::new()),
            Protocol::Ssh => {
                let sid = require_sid(sid.as_deref())?;
                let id = service.start_download(sid, remote_path, local_path).await?;
                Ok(format!("任务 #{id} 已加入传输中心"))
            }
            Protocol::Ftp => {
                let sid = require_sid(sid.as_deref())?;
                let want_resume = resume.unwrap_or(false);
                let out = service
                    .ftp_download_resume(sid, remote_path, local_path, Some(want_resume))
                    .await?;
                Ok(if out.already_complete || out.mode == "complete" {
                    format!(
                        "本地文件已完整（{}），无需下载",
                        fmt_bytes(if out.resumed_from > 0 {
                            out.resumed_from
                        } else {
                            out.bytes
                        })
                    )
                } else if out.rest_fallback {
                    format!(
                        "下载完成（服务器不支持 REST，已回退全量，{} 字节）",
                        out.bytes
                    )
                } else if out.resumed_from > 0 {
                    format!(
                        "下载完成（从 {} 续传，本次 {} 字节）",
                        fmt_bytes(out.resumed_from),
                        out.bytes
                    )
                } else if want_resume {
                    "下载完成（全量；本地无可续传内容）".to_string()
                } else {
                    format!("下载完成（全量覆盖，{} 字节）", out.bytes)
                })
            }
            Protocol::Smb => {
                let sid = require_sid(sid.as_deref())?;
                let dto = service
                    .smb_download_file(sid, remote_path, local_path)
                    .await?;
                Ok(format!("{} 个文件", dto.files))
            }
            _ => Err("当前协议不支持下载".into()),
        },
        FileJob::WriteFile {
            proto,
            sid,
            path,
            content,
        } => match proto {
            Protocol::Local => service.write_local_file(path, content).await,
            Protocol::Ssh => {
                let sid = require_sid(sid.as_deref())?;
                service.write_remote_file(sid, path, content).await
            }
            Protocol::Ftp => {
                let sid = require_sid(sid.as_deref())?;
                service.ftp_write_file(sid, path, content).await
            }
            Protocol::Smb => {
                let sid = require_sid(sid.as_deref())?;
                service.smb_write_file(sid, path, content).await
            }
            _ => Err("当前协议不支持保存文件".into()),
        }
        .map(|_| String::new()),
        FileJob::UploadDir {
            proto,
            sid,
            local_path,
            remote_dir,
        } => match proto {
            Protocol::Local => {
                let src = std::path::PathBuf::from(local_path);
                let base = src
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "源目录路径无效".to_string())?
                    .to_string();
                let dst = std::path::PathBuf::from(unique_local_copy_dest(
                    local_path, remote_dir, &base,
                ));
                let (files, dirs) = tokio::task::spawn_blocking(move || copy_dir_recursive(&src, &dst))
                    .await
                    .map_err(|e| format!("复制目录任务异常: {e}"))??;
                Ok(format!("{base}（{files} 个文件，{dirs} 个目录）"))
            }
            Protocol::Ssh => {
                let sid = require_sid(sid.as_deref())?;
                let (files, dirs) = service
                    .sftp_upload_dir(sid, local_path, remote_dir)
                    .await?;
                Ok(format!("SFTP 目录上传完成（{files} 个文件，{dirs} 个目录）"))
            }
            Protocol::Ftp => {
                let sid = require_sid(sid.as_deref())?;
                let base = std::path::Path::new(local_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("upload")
                    .to_string();
                let r = service
                    .ftp_upload_tree_to_parent(sid, local_path, remote_dir)
                    .await?;
                tree_report_message("目录上传完成", &base, &r)
            }
            Protocol::Smb => {
                let sid = require_sid(sid.as_deref())?;
                let base = std::path::Path::new(local_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("upload")
                    .to_string();
                let r = service
                    .smb_upload_tree(sid, local_path, remote_dir)
                    .await?;
                tree_report_message("目录上传完成", &base, &r)
            }
            _ => Err("目录递归上传仅支持 FTP / SMB 会话".into()),
        },
        FileJob::DownloadDir {
            proto,
            sid,
            remote_path,
            local_dir,
        } => match proto {
            Protocol::Ssh => {
                let sid = require_sid(sid.as_deref())?;
                let (files, dirs) = service
                    .sftp_download_dir(sid, remote_path, local_dir)
                    .await?;
                Ok(format!("SFTP 目录下载完成（{files} 个文件，{dirs} 个目录）"))
            }
            Protocol::Ftp => {
                let sid = require_sid(sid.as_deref())?;
                let base = remote_path
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("download")
                    .to_string();
                let r = service
                    .ftp_download_tree_into_parent(sid, remote_path, local_dir)
                    .await?;
                tree_report_message("目录下载完成", &base, &r)
            }
            Protocol::Smb => {
                let sid = require_sid(sid.as_deref())?;
                let r = service
                    .smb_download_tree(sid, remote_path, local_dir)
                    .await?;
                tree_report_message("目录下载完成", "SMB", &r)
            }
            _ => Err("目录递归下载仅支持 FTP / SMB 会话".into()),
        },
        FileJob::UploadCompressed {
            proto,
            sid,
            local_path,
            remote_dir,
        } => {
            if *proto != Protocol::Ssh {
                Err("压缩上传仅支持 SFTP（FTP 远端无法保证解包能力）".into())
            } else {
                let sid = require_sid(sid.as_deref())?;
                service.upload_compressed(sid, local_path, remote_dir).await
            }
        }
        FileJob::DownloadCompressed {
            proto,
            sid,
            remote_path,
            local_dir,
        } => {
            if *proto != Protocol::Ssh {
                Err("压缩下载仅支持 SFTP（FTP 不支持压缩传输：远端无法解压）".into())
            } else {
                let sid = require_sid(sid.as_deref())?;
                service
                    .download_compressed(sid, remote_path, local_dir)
                    .await
            }
        }
        FileJob::TransferAction { action, task_id } => {
            let id = *task_id;
            match action {
                TransferAction::Pause => service.pause_transfer(id).await,
                TransferAction::Resume => service.resume_transfer(id).await,
                TransferAction::Cancel => service.cancel_transfer(id).await,
                TransferAction::Retry => service.retry_transfer(id).await,
            }
            .map(|_| String::new())
        }
        FileJob::ClearTransfers => {
            let n = service.clear_transfers();
            Ok(format!("已清除 {n} 个已结束任务"))
        }
        FileJob::ReadFile { .. } => Err("内部错误：ReadFile 由独立路径处理".into()),
        FileJob::Inspect { .. } => Err("内部错误：Inspect 由独立路径处理".into()),
    }
}

/// FTP 目录递归上传：创建远端目录并逐个文件上传，跳过符号链接。
pub(crate) async fn upload_dir_ftp(
    service: std::sync::Arc<AppService>,
    sid: &str,
    local_root: &str,
    remote_root: &str,
) -> Result<String, String> {
    let root = std::path::Path::new(local_root);
    if !root.is_dir() {
        return Err(format!("本地目录不存在：{local_root}"));
    }
    let base_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload");
    let remote_base = join_service_path(Protocol::Ftp, remote_root, base_name);
    let mut stack = vec![(root.to_path_buf(), remote_base)];
    let mut files = 0u64;
    let mut skipped = 0u64;
    while let Some((local_dir, remote_dir)) = stack.pop() {
        let _ = service.ftp_mkdir(sid, &remote_dir).await;
        let rd = std::fs::read_dir(&local_dir)
            .map_err(|e| format!("读取本地目录失败 {}: {e}", local_dir.display()))?;
        for entry in rd.flatten() {
            let path = entry.path();
            let ft = entry
                .file_type()
                .map_err(|e| format!("读取文件类型失败: {e}"))?;
            if ft.is_symlink() {
                skipped += 1;
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let remote = join_service_path(Protocol::Ftp, &remote_dir, &name);
            if ft.is_dir() {
                let _ = service.ftp_mkdir(sid, &remote).await;
                stack.push((path, remote));
            } else if ft.is_file() {
                let local = path.to_string_lossy().to_string();
                service.ftp_upload(sid, &local, &remote).await?;
                files += 1;
            }
        }
    }
    Ok(format!(
        "目录上传完成：{base_name}（{files} 个文件{}）",
        if skipped > 0 {
            format!("，跳过 {skipped} 个链接")
        } else {
            String::new()
        }
    ))
}

/// SMB 目录递归上传。
pub(crate) async fn upload_dir_smb(
    service: std::sync::Arc<AppService>,
    sid: &str,
    local_root: &str,
    remote_root: &str,
) -> Result<String, String> {
    let root = std::path::Path::new(local_root);
    if !root.is_dir() {
        return Err(format!("本地目录不存在：{local_root}"));
    }
    let base_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload");
    let remote_base = join_service_path(Protocol::Smb, remote_root, base_name);
    let mut stack = vec![(root.to_path_buf(), remote_base)];
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut skipped = 0u64;
    while let Some((local_dir, remote_dir)) = stack.pop() {
        let _ = service.smb_mkdir(sid, &remote_dir).await;
        let rd = std::fs::read_dir(&local_dir)
            .map_err(|e| format!("读取本地目录失败 {}: {e}", local_dir.display()))?;
        for entry in rd.flatten() {
            let path = entry.path();
            let ft = entry
                .file_type()
                .map_err(|e| format!("读取文件类型失败: {e}"))?;
            if ft.is_symlink() {
                skipped += 1;
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let remote = join_service_path(Protocol::Smb, &remote_dir, &name);
            if ft.is_dir() {
                let _ = service.smb_mkdir(sid, &remote).await;
                stack.push((path, remote));
            } else if ft.is_file() {
                let local = path.to_string_lossy().to_string();
                let dto = service.smb_upload_file(sid, &local, &remote).await?;
                files += dto.files as u64;
                bytes += dto.bytes;
            }
        }
    }
    Ok(format!(
        "目录上传完成：{base_name}（{files} 个文件，{}{}）",
        fmt_bytes(bytes),
        if skipped > 0 {
            format!("，跳过 {skipped} 个链接")
        } else {
            String::new()
        }
    ))
}

/// 目录传输报告摘要；failed 非空返回 Err，使任务终态标记为失败并展示首个失败原因。
fn tree_report_message(
    prefix: &str,
    label: &str,
    r: &jsh_app_service::transfers::TreeTransferReportDto,
) -> Result<String, String> {
    let mut msg = format!(
        "{prefix}：{label}（{} 个文件 / {} 个目录，{}",
        r.files,
        r.directories,
        fmt_bytes(r.bytes)
    );
    if r.already_complete > 0 {
        msg.push_str(&format!("，{} 个已完整跳过", r.already_complete));
    }
    if r.skipped_links > 0 || r.skipped_other > 0 {
        msg.push_str(&format!(
            "，跳过 {} 个链接 / {} 个其它项",
            r.skipped_links, r.skipped_other
        ));
    }
    if r.rest_fallbacks > 0 {
        msg.push_str(&format!("，{} 个文件回退全量", r.rest_fallbacks));
    }
    msg.push('）');
    if !r.failed.is_empty() {
        let first = &r.failed[0];
        return Err(format!(
            "{} 项失败（{} 项成功）：{} — {}",
            r.failed.len(),
            r.files,
            first.path,
            first.reason
        ));
    }
    Ok(msg)
}

fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// 安全写入本地导出文件：同目录临时文件（create_new + Unix 0600）→ write_all →
/// sync_all → rename 覆盖目标；失败时清理临时文件，避免明文/半成品暴露。
fn write_vault_export_file(path: &std::path::Path, json: &str) -> Result<(), String> {
    use std::io::Write as _;

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    std::fs::create_dir_all(&parent)
        .map_err(|e| format!("创建导出目录失败 ({}): {e}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("导出文件路径无效: {}", path.display()))?;
    let mut temp_path: Option<std::path::PathBuf> = None;
    let mut last_err: Option<std::io::Error> = None;
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..8 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{file_name}.tmp-{}-{nanos:032x}-{seq}",
            std::process::id()
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(mut file) => {
                let write_res = file
                    .write_all(json.as_bytes())
                    .and_then(|_| file.sync_all());
                drop(file);
                if let Err(e) = write_res {
                    let _ = std::fs::remove_file(&candidate);
                    return Err(format!("写入导出文件失败 ({}): {e}", path.display()));
                }
                temp_path = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => {
                return Err(format!(
                    "创建临时导出文件失败 ({}): {e}",
                    path.display()
                ));
            }
        }
    }
    let temp_path = temp_path.ok_or_else(|| {
        format!(
            "创建临时导出文件失败 ({}): {}",
            path.display(),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "无法生成唯一临时文件名".into())
        )
    })?;
    if let Err(e) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!("写入导出文件失败 ({}): {e}", path.display()));
    }
    Ok(())
}

fn safe_remote_dir_base(remote_root: &str, separators: &[char]) -> Result<String, String> {
    let raw = remote_root
        .trim_end_matches(separators)
        .rsplit(separators)
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("download");
    jsh_app_service::safe_local_entry_name(raw)
        .map(str::to_string)
        .map_err(|e| format!("远端目录名非法（{raw:?}）：{e}"))
}

fn safe_remote_download_target(
    local_dir: &std::path::Path,
    entry_name: &str,
) -> Result<std::path::PathBuf, String> {
    let name = jsh_app_service::safe_local_entry_name(entry_name)
        .map_err(|e| format!("远端条目名非法（{entry_name:?}）：{e}"))?;
    let target = local_dir.join(name);
    if !target.starts_with(local_dir) || target.parent() != Some(local_dir) {
        return Err(format!("远端条目路径越界，已拒绝：{entry_name:?}"));
    }
    Ok(target)
}

/// 去掉 Windows canonicalize 产生的 `\\?\` verbatim 前缀，避免路径泄漏到 UI / 传输目标。
fn strip_verbatim_path(path: &std::path::Path) -> std::path::PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return std::path::PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return std::path::PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// FTP 目录递归下载：递归列目录并在本机创建目录树，逐个文件下载。
pub(crate) async fn download_dir_ftp(
    service: std::sync::Arc<AppService>,
    sid: &str,
    remote_root: &str,
    local_dir: &str,
) -> Result<String, String> {
    let base_name = safe_remote_dir_base(remote_root, &['/'])?;
    std::fs::create_dir_all(local_dir)
        .map_err(|e| format!("创建本地目录失败 {local_dir}: {e}"))?;
    let canon_local = strip_verbatim_path(
        &std::fs::canonicalize(local_dir)
            .map_err(|e| format!("本地目录不可访问 {local_dir}: {e}"))?,
    );
    let local_root = canon_local.join(&base_name);
    let mut stack = vec![(remote_root.to_string(), local_root)];
    let mut files = 0u64;
    while let Some((remote_dir, local_path)) = stack.pop() {
        std::fs::create_dir_all(&local_path)
            .map_err(|e| format!("创建本地目录失败 {}: {e}", local_path.display()))?;
        let listing = service.ftp_list_dir(sid, Some(&remote_dir)).await?;
        for entry in listing.entries {
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let target = safe_remote_download_target(&local_path, &entry.name)?;
            if entry.is_dir {
                stack.push((entry.path, target));
            } else {
                let local = target.to_string_lossy().to_string();
                service.ftp_download(sid, &entry.path, &local).await?;
                files += 1;
            }
        }
    }
    Ok(format!("目录下载完成：{base_name}（{files} 个文件）"))
}

/// SMB 目录递归下载。
pub(crate) async fn download_dir_smb(
    service: std::sync::Arc<AppService>,
    sid: &str,
    remote_root: &str,
    local_dir: &str,
) -> Result<String, String> {
    let base_name = safe_remote_dir_base(remote_root, &['/', '\\'])?;
    std::fs::create_dir_all(local_dir)
        .map_err(|e| format!("创建本地目录失败 {local_dir}: {e}"))?;
    let canon_local = strip_verbatim_path(
        &std::fs::canonicalize(local_dir)
            .map_err(|e| format!("本地目录不可访问 {local_dir}: {e}"))?,
    );
    let local_root = canon_local.join(&base_name);
    let mut stack = vec![(remote_root.to_string(), local_root)];
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut skipped = 0u64;
    while let Some((remote_dir, local_path)) = stack.pop() {
        std::fs::create_dir_all(&local_path)
            .map_err(|e| format!("创建本地目录失败 {}: {e}", local_path.display()))?;
        let listing = service.smb_list_dir(sid, &remote_dir).await?;
        for entry in listing.entries {
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let target = safe_remote_download_target(&local_path, &entry.name)?;
            if entry.is_dir {
                stack.push((entry.path, target));
            } else {
                let local = target.to_string_lossy().to_string();
                match service.smb_download_file(sid, &entry.path, &local).await {
                    Ok(dto) => {
                        files += dto.files as u64;
                        bytes += dto.bytes;
                        skipped += dto.skipped as u64;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok(format!(
        "目录下载完成：{base_name}（{files} 个文件，{}{}）",
        fmt_bytes(bytes),
        if skipped > 0 {
            format!("，跳过 {skipped} 个链接")
        } else {
            String::new()
        }
    ))
}

// ── demo seeding ──────────────────────────────────────────────────────────

fn demo_key(index: u32) -> PrivateKeyInput {
    PrivateKeyInput {
        content: format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nDEMO-PLACEHOLDER-KEY-{index}-NOT-A-REAL-KEY\n-----END OPENSSH PRIVATE KEY-----\n"
        ),
        passphrase: String::new(),
        certificate: String::new(),
    }
}

/// Seed the three connections from the reference screenshots into an empty
/// (pristine) data directory via `AppService` APIs only.
///
/// Returns `Ok(true)` when data was seeded, `Ok(false)` when the directory
/// already contains user data. When the vault is still uninitialized it is
/// initialized with [`DEMO_VAULT_PASSPHRASE`] (demo directories only).
pub fn seed_demo_profiles(service: &AppService) -> Result<bool, String> {
    let profiles = service.list_profiles();
    let pristine = profiles.is_empty()
        || (profiles.len() == 1
            && profiles[0].protocol == "LOCAL"
            && profiles[0].name == "Local Shell");
    if !pristine {
        return Ok(false);
    }

    let status = service.vault_status();
    if status.mode == "vault" {
        if !status.initialized {
            service.vault_initialize(DEMO_VAULT_PASSPHRASE)?;
        } else if !status.unlocked {
            service
                .vault_unlock(DEMO_VAULT_PASSPHRASE)
                .map_err(|e| format!("凭证保险库已初始化但未解锁: {e}"))?;
        }
    }

    // 3) Local Shell (LOCAL, 127.0.0.1, local, no group). The service creates a
    // built-in Local Shell on an empty database; normalise it to the demo data.
    let local_req = NewConnection {
        name: "Local Shell".into(),
        kind: 7,
        host: "127.0.0.1".into(),
        port: String::new(),
        username: "local".into(),
        password: String::new(),
        auth_method: 1,
        group: None,
        ..Default::default()
    };
    if let Some(local) = profiles
        .iter()
        .find(|p| p.protocol == "LOCAL" && p.name == "Local Shell")
    {
        service.update_profile(&local.id, local_req)?;
    } else {
        service.create_profile(local_req)?;
    }

    // 1) prod-web-01 (SSH, 密钥×2 placeholder credentials, favorite + recent).
    let prod = service.create_profile(NewConnection {
        name: "prod-web-01".into(),
        kind: 0,
        host: "192.168.31.20".into(),
        port: "22".into(),
        username: "deploy".into(),
        password: String::new(),
        auth_method: 2,
        keys: vec![demo_key(1), demo_key(2)],
        group: Some("生产环境".into()),
        ..Default::default()
    })?;
    let _ = service.toggle_fav(&prod.id);
    let _ = service.mark_profile_used(&prod.id);

    // 2) win-dc01 (RDP, CORP\admin, password, 生产环境).
    service.create_profile(NewConnection {
        name: "win-dc01".into(),
        kind: 1,
        host: "10.0.0.5".into(),
        port: "3389".into(),
        username: "admin".into(),
        password: "demo-password".into(),
        domain: "CORP".into(),
        auth_method: 1,
        group: Some("生产环境".into()),
        ..Default::default()
    })?;
    Ok(true)
}

// ── preferences files ─────────────────────────────────────────────────────

#[allow(dead_code)]
pub fn load_prefs_file(path: &Path) -> NativePreferences {
    match load_native_prefs(path) {
        Ok(p) => p,
        Err(e) => {
            if path.exists() {
                eprintln!("warning: 读取原生偏好失败，使用默认值 ({e})");
            }
            NativePreferences::default()
        }
    }
}

#[allow(dead_code)]
pub fn save_prefs_file(path: &Path, prefs: &NativePreferences) -> Result<(), String> {
    save_native_prefs_atomic(path, prefs).map_err(|e| format!("保存原生偏好失败: {e}"))
}

/// Human-readable lines describing a legacy preferences import report.
pub fn describe_migration_report(report: &MigrationReport) -> Vec<String> {
    let imp = &report.import;
    let mut lines = Vec::new();
    lines.push(format!(
        "旧端偏好导入{}：已接受 {} 项，缺失 {} 项，无效回退 {} 项，丢弃 {} 项，忽略未知键 {} 项",
        if report.wrote_destination {
            "成功"
        } else {
            "完成（无变化）"
        },
        imp.imported_keys.len(),
        imp.missing_keys.len(),
        imp.defaulted_keys.len(),
        imp.discarded.len(),
        imp.ignored_unknown_keys.len()
    ));
    if !imp.missing_keys.is_empty() {
        lines.push(format!(
            "  缺失键（使用默认值）: {}",
            imp.missing_keys.join(", ")
        ));
    }
    if !imp.defaulted_keys.is_empty() {
        lines.push(format!(
            "  无效并回退默认: {}",
            imp.defaulted_keys.join(", ")
        ));
    }
    for d in &imp.discarded {
        lines.push(format!(
            "  丢弃 {}: {} ({})",
            d.key,
            d.item.clone().unwrap_or_default(),
            d.reason
        ));
    }
    for w in &imp.warnings {
        lines.push(format!("  提示: {w}"));
    }
    for d in &imp.explained_differences {
        lines.push(format!("  差异 {}: {}", d.key, d.reason));
    }
    if let Some(merge) = &report.merge {
        lines.push(format!(
            "  与现有偏好合并：变化={} 新增分组={} 保留既有字段={}",
            merge.changed,
            merge.added_groups.len(),
            merge.preserved_fields.len()
        ));
    }
    lines
}

// ── DTO ↔ view-model mapping ──────────────────────────────────────────────

/// Split `ProfileDto.address` into host + port. LOCAL / SERIAL keep the host
/// only (the service stores port 0 for them).
pub fn parse_service_address(protocol: Protocol, address: &str) -> (String, Option<u16>) {
    let raw = address.trim();
    let (host, port) = if let Some(rest) = raw.strip_prefix('[') {
        match rest.split_once("]:") {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()),
            None => (raw.to_string(), None),
        }
    } else {
        match raw.rsplit_once(':') {
            Some((h, p)) => match p.parse::<u16>() {
                Ok(port) => (h.to_string(), Some(port)),
                Err(_) => (raw.to_string(), None),
            },
            None => (raw.to_string(), None),
        }
    };
    match protocol {
        Protocol::Local | Protocol::Serial => (host, None),
        _ => (host, port),
    }
}

fn os_from_dto(os_kind: &str, protocol: Protocol) -> OsKind {
    match os_kind.trim().to_ascii_lowercase().as_str() {
        "linux" => OsKind::Linux,
        "windows" | "win" => OsKind::Windows,
        "macos" | "mac" | "darwin" => OsKind::Mac,
        "local" => OsKind::Local,
        _ => OsKind::guess(protocol),
    }
}

/// Convert a service `ProfileDto` to the desktop view model.
pub fn connection_from_profile(p: &ProfileDto) -> Connection {
    let protocol = Protocol::from_form(&p.protocol).unwrap_or(Protocol::Ssh);
    let (host, port) = parse_service_address(protocol, &p.address);
    let group = p.group.clone().filter(|g| !g.trim().is_empty());
    let domain = Some(p.domain.trim().to_string()).filter(|d| !d.is_empty());
    Connection {
        id: p.id.parse::<i32>().unwrap_or_else(|_| {
            p.id.bytes()
                .fold(0i32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as i32))
                & 0x7fff_ffff
        }),
        service_id: p.id.clone(),
        name: p.name.clone(),
        protocol,
        host,
        port,
        username: p.username.clone(),
        auth: AuthMethod::from_form(&p.auth_method),
        extra_keys: p.extra_keys as u32,
        group,
        domain,
        os: os_from_dto(&p.os_kind, protocol),
        fav: p.fav,
        recent: p.recent,
        last_used: p.last_used,
    }
}

/// Form kind for `NewConnection::kind` (0 SSH, 1 RDP, 2 VNC, 3 Telnet, 4 FTP,
/// 5 SMB, 6 Serial, 7 Local).
pub fn kind_for_protocol(protocol: Protocol) -> i32 {
    match protocol {
        Protocol::Ssh => 0,
        Protocol::Rdp => 1,
        Protocol::Vnc => 2,
        Protocol::Telnet => 3,
        Protocol::Ftp => 4,
        Protocol::Smb => 5,
        Protocol::Serial => 6,
        Protocol::Local => 7,
    }
}

/// Map the editor's auth id to `NewConnection::auth_method`.
/// SSH: 1 password / 3 agent; RDP & SMB: 1 password / 2 NT hash; others: 1.
pub fn auth_method_for(protocol: Protocol, auth: &str) -> i32 {
    match (protocol, auth) {
        (Protocol::Ssh, "auto") => 0,
        (Protocol::Ssh, "publickey") => 2,
        (Protocol::Ssh, "agent") => 3,
        (Protocol::Rdp | Protocol::Smb, "nthash") => 2,
        _ => 1,
    }
}

/// Normalized auth ids accepted by the editor for a protocol.
pub fn auth_allowed(protocol: Protocol, auth: &str) -> bool {
    match protocol {
        Protocol::Ssh => matches!(auth, "auto" | "password" | "publickey" | "agent"),
        Protocol::Rdp | Protocol::Smb => matches!(auth, "password" | "nthash"),
        _ => auth == "password",
    }
}

impl AiFormState {
    pub fn from_ai(ai: &AiSettings) -> Self {
        let (provider, base_url, model, max_tokens, provider_key) = match &ai.provider {
            Some(AiProviderConfig::OpenAI(c)) => (
                "OpenAI",
                c.base_url.clone(),
                c.model.clone(),
                4096,
                c.api_key.clone(),
            ),
            Some(AiProviderConfig::Anthropic(c)) => (
                "Anthropic",
                c.base_url.clone(),
                c.model.clone(),
                c.max_tokens.max(1),
                c.api_key.clone(),
            ),
            Some(AiProviderConfig::Ollama(c)) => (
                "Ollama",
                c.base_url.clone(),
                c.model.clone(),
                4096,
                String::new(),
            ),
            Some(AiProviderConfig::Echo) => {
                ("Echo", String::new(), String::new(), 4096, String::new())
            }
            None => (
                "OpenAI",
                ai.base_url.clone(),
                ai.model.clone(),
                4096,
                ai.api_key.clone(),
            ),
        };
        let has_key = !ai.api_key.trim().is_empty() || !provider_key.trim().is_empty();
        let actions = &ai.access_policy.allowed_actions;
        let has = |a: AiAction| actions.contains(&a);
        // MCP 工具白名单：去重保序；出现 `*`（全部）时置顶。
        let mut mcp_names: Vec<String> = Vec::new();
        let mut has_wildcard = false;
        for a in actions {
            if let AiAction::CallTool(name) = a {
                let t = name.trim();
                if t.is_empty() {
                    continue;
                }
                if t == "*" {
                    has_wildcard = true;
                } else if !mcp_names.iter().any(|x| x == t) {
                    mcp_names.push(t.to_string());
                }
            }
        }
        if has_wildcard {
            mcp_names.insert(0, "*".to_string());
        }
        let mcp_tool_names = mcp_names.join(", ");
        let preset = if ai.prompt_preset.is_empty()
            || matches!(
                ai.prompt_preset.as_str(),
                "ops" | "security" | "script" | "windows" | "concise"
            ) {
            ai.prompt_preset.clone()
        } else {
            "ops".to_string()
        };
        AiFormState {
            enabled: ai.enabled,
            provider: provider.into(),
            base_url,
            model,
            has_key,
            key_input: String::new(),
            key_clear: false,
            max_tokens: max_tokens.to_string(),
            system_prompt: ai.system_prompt.clone(),
            prompt_preset: preset,
            thinking: ai.thinking_effort.as_str().to_string(),
            allowed_hosts: ai.access_policy.allowed_hosts.join(", "),
            allow_read_terminal: has(AiAction::ReadTerminal),
            allow_write_terminal: has(AiAction::WriteTerminal),
            allow_list_sessions: has(AiAction::ListSessions),
            allow_list_profiles: has(AiAction::ListProfiles),
            allow_file_list: has(AiAction::FileList),
            allow_file_read: has(AiAction::FileRead),
            mcp_tool_names,
            require_confirm_write: ai.access_policy.require_confirm_for_write,
            auto_tools_enabled: ai.auto_tools.enabled,
            max_rounds: ai.auto_tools.max_rounds.max(1).to_string(),
            max_calls: ai.auto_tools.max_calls.max(1).to_string(),
        }
    }

    /// Overlay this draft onto the latest `AiSettings`, preserving fields not
    /// edited here and resolving the API key (new input > clear > existing).
    pub fn apply_to(&self, base: &AiSettings) -> Result<AiSettings, String> {
        let existing_key = {
            let top = base.api_key.trim();
            if !top.is_empty() {
                top.to_string()
            } else {
                match &base.provider {
                    Some(AiProviderConfig::OpenAI(c)) => c.api_key.clone(),
                    Some(AiProviderConfig::Anthropic(c)) => c.api_key.clone(),
                    _ => String::new(),
                }
            }
        };
        let resolved_key = if !self.key_input.trim().is_empty() {
            self.key_input.trim().to_string()
        } else if self.key_clear {
            String::new()
        } else {
            existing_key
        };
        let max_tokens = self
            .max_tokens
            .trim()
            .parse::<u32>()
            .unwrap_or(4096)
            .clamp(1, 200_000);
        let base_url = self.base_url.trim().to_string();
        let model = self.model.trim().to_string();
        let provider = match self.provider.as_str() {
            "Anthropic" => AiProviderConfig::Anthropic(AnthropicConfig {
                base_url: base_url.clone(),
                api_key: resolved_key.clone(),
                model: model.clone(),
                max_tokens,
            }),
            "Ollama" => AiProviderConfig::Ollama(OllamaConfig {
                base_url: base_url.clone(),
                model: model.clone(),
            }),
            "Echo" => AiProviderConfig::Echo,
            _ => AiProviderConfig::OpenAI(OpenAiConfig {
                base_url: base_url.clone(),
                api_key: resolved_key.clone(),
                model: model.clone(),
            }),
        };
        let top_key = match self.provider.as_str() {
            "OpenAI" | "Anthropic" => resolved_key,
            _ => String::new(),
        };
        let (top_base_url, top_model) = match self.provider.as_str() {
            "Echo" => (String::new(), String::new()),
            _ => (base_url, model),
        };
        let mut out = base.clone();
        out.enabled = self.enabled;
        out.base_url = top_base_url;
        out.model = top_model;
        out.api_key = top_key;
        out.provider = Some(provider);
        out.system_prompt = self.system_prompt.clone();
        out.prompt_preset = if self.prompt_preset.is_empty()
            || matches!(
                self.prompt_preset.as_str(),
                "ops" | "security" | "script" | "windows" | "concise"
            ) {
            self.prompt_preset.clone()
        } else {
            String::new()
        };
        out.thinking_effort = match self.thinking.as_str() {
            "low" => ThinkingEffort::Low,
            "medium" => ThinkingEffort::Medium,
            "high" => ThinkingEffort::High,
            _ => ThinkingEffort::Off,
        };
        let mut allowed_hosts: Vec<String> = Vec::new();
        for part in self.allowed_hosts.split(',') {
            let t = part.trim();
            if !t.is_empty() && !allowed_hosts.iter().any(|x| x == t) {
                allowed_hosts.push(t.to_string());
            }
        }
        // 受限动作完全由表单决定（不再从 base 隐式保留隐藏的 CallTool 条目）：
        // 全部动作复选框未勾选且 MCP 工具名为空 = 不限（空列表 = 全部允许）。
        let mcp_tokens: Vec<String> = self
            .mcp_tool_names
            .split([',', '，', '\n', ';'])
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        let mut allowed_actions: Vec<AiAction> = Vec::new();
        if self.allow_read_terminal
            || self.allow_write_terminal
            || self.allow_list_sessions
            || self.allow_list_profiles
            || self.allow_file_list
            || self.allow_file_read
            || !mcp_tokens.is_empty()
        {
            if self.allow_read_terminal {
                allowed_actions.push(AiAction::ReadTerminal);
            }
            if self.allow_write_terminal {
                allowed_actions.push(AiAction::WriteTerminal);
            }
            if self.allow_list_sessions {
                allowed_actions.push(AiAction::ListSessions);
            }
            if self.allow_list_profiles {
                allowed_actions.push(AiAction::ListProfiles);
            }
            if self.allow_file_list {
                allowed_actions.push(AiAction::FileList);
            }
            if self.allow_file_read {
                allowed_actions.push(AiAction::FileRead);
            }
            let mut seen: Vec<String> = Vec::new();
            for t in mcp_tokens {
                if !seen.iter().any(|x| x == &t) {
                    seen.push(t.clone());
                    allowed_actions.push(AiAction::CallTool(t));
                }
            }
        }
        out.access_policy = AiAccessPolicy {
            allowed_hosts,
            allowed_actions,
            require_confirm_for_write: self.require_confirm_write,
        };
        out.auto_tools.enabled = self.auto_tools_enabled;
        out.auto_tools.max_rounds = self
            .max_rounds
            .trim()
            .parse::<u32>()
            .unwrap_or(8)
            .clamp(1, 32);
        out.auto_tools.max_calls = self
            .max_calls
            .trim()
            .parse::<u32>()
            .unwrap_or(16)
            .clamp(1, 64);
        Ok(out)
    }
}

/// Overlay the graphics/logging/cleanup/MCP draft onto `base`, preserving all
/// unrelated AppSettings fields.
pub fn apply_extra_form_to_app(
    base: &AppSettings,
    form: &ExtraFormState,
    data_dir: &Path,
) -> Result<AppSettings, String> {
    form.apply_to(base, data_dir)
}

/// Overlay the AI settings form onto `base.ai` while preserving all other settings.
pub fn apply_ai_form_to_app(base: &AppSettings, form: &AiFormState) -> Result<AppSettings, String> {
    let mut out = base.clone();
    out.ai = form.apply_to(&base.ai)?;
    Ok(out)
}

/// 保险库锁定期间读取到的设置可能不含（或被脱敏的）AI 密钥字段；在用户未显式
/// 修改/清除 Key 时，保留先前快照中的密钥占位/值，避免把空密钥保存成“清除密钥”。
pub fn preserve_ai_secret_keys(target: &mut AiSettings, previous: &AiSettings) {
    if target.api_key.trim().is_empty() && !previous.api_key.trim().is_empty() {
        target.api_key = previous.api_key.clone();
    }
    match (&mut target.provider, &previous.provider) {
        (
            Some(AiProviderConfig::OpenAI(c)),
            Some(AiProviderConfig::OpenAI(p)),
        ) if c.api_key.trim().is_empty() && !p.api_key.trim().is_empty() => {
            c.api_key = p.api_key.clone();
        }
        (
            Some(AiProviderConfig::Anthropic(c)),
            Some(AiProviderConfig::Anthropic(p)),
        ) if c.api_key.trim().is_empty() && !p.api_key.trim().is_empty() => {
            c.api_key = p.api_key.clone();
        }
        _ => {}
    }
}

/// Validate that AI is enabled and the selected provider has the required fields.
pub fn ai_ready_check(ai: &AiSettings) -> Result<(), String> {
    if !ai.enabled {
        return Err("AI 助手未启用：请到 设置 → AI 助手 启用并配置供应商".into());
    }
    let missing = |field: &str| format!("AI 的 {field} 未配置：请到 设置 → AI 助手 完成配置后重试");
    match &ai.provider {
        Some(AiProviderConfig::Echo) => Ok(()),
        Some(AiProviderConfig::OpenAI(c)) => {
            if c.base_url.trim().is_empty() {
                return Err(missing("Base URL"));
            }
            if c.model.trim().is_empty() {
                return Err(missing("模型"));
            }
            Ok(())
        }
        Some(AiProviderConfig::Anthropic(c)) => {
            if c.base_url.trim().is_empty() {
                return Err(missing("Base URL"));
            }
            if c.model.trim().is_empty() {
                return Err(missing("模型"));
            }
            Ok(())
        }
        Some(AiProviderConfig::Ollama(c)) => {
            if c.base_url.trim().is_empty() {
                return Err(missing("Base URL"));
            }
            if c.model.trim().is_empty() {
                return Err(missing("模型"));
            }
            Ok(())
        }
        None => {
            if ai.base_url.trim().is_empty() {
                return Err(missing("Base URL"));
            }
            if ai.model.trim().is_empty() {
                return Err(missing("模型"));
            }
            Ok(())
        }
    }
}

/// Compact status line for the AI panel header.
pub fn ai_status_label(ai: &AiSettings) -> String {
    if ai_ready_check(ai).is_err() {
        if !ai.enabled {
            return "未启用 · 请到 设置 → AI 助手 配置".into();
        }
        return "配置不完整 · 请到 设置 → AI 助手".into();
    }
    let (provider, model) = match &ai.provider {
        Some(AiProviderConfig::OpenAI(c)) => ("OpenAI", c.model.clone()),
        Some(AiProviderConfig::Anthropic(c)) => ("Anthropic", c.model.clone()),
        Some(AiProviderConfig::Ollama(c)) => ("Ollama", c.model.clone()),
        Some(AiProviderConfig::Echo) => ("Echo", "本地自测".to_string()),
        None => ("OpenAI", ai.model.clone()),
    };
    if model.is_empty() {
        format!("已启用 · {provider}")
    } else {
        format!("已启用 · {provider} · {model}")
    }
}

/// Split an args string: whitespace separates arguments; double quotes (`"`)
/// group spaces (no escape sequences; mirrors the web settings UI).
pub fn split_args_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut touched = false;
    for ch in text.chars() {
        if ch == '"' {
            quoted = !quoted;
            touched = true;
            continue;
        }
        if !quoted && ch.is_whitespace() {
            if touched || !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            touched = false;
            continue;
        }
        cur.push(ch);
        touched = true;
    }
    if touched || !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn args_to_text(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.chars().any(|c| c.is_whitespace()) || a.contains('"') {
                format!("\"{}\"", a.replace('"', ""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn env_to_text(env: &BTreeMap<String, String>) -> String {
    env.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parse `KEY=VALUE` lines; blank lines ignored, malformed lines rejected.
pub fn parse_env_text(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut env = BTreeMap::new();
    for (idx, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("环境变量格式应为 KEY=VALUE（第 {} 行）", idx + 1));
        };
        let key = k.trim();
        if key.is_empty() {
            return Err(format!("环境变量 KEY 不能为空（第 {} 行）", idx + 1));
        }
        if key.contains('\0') || key.contains('\n') || key.contains('\r') {
            return Err(format!("环境变量 KEY 含非法字符（第 {} 行）", idx + 1));
        }
        env.insert(key.to_string(), v.to_string());
    }
    Ok(env)
}

/// Parse comma / semicolon / newline separated list (trimmed, de-duplicated
/// case-insensitively while preserving first-seen spelling).
pub fn parse_list_text(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in text.split([',', ';', '\n', '\r']) {
        let t = part.trim();
        if t.is_empty() {
            continue;
        }
        if !out.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    out
}

/// Validate a single MCP server config (required fields + control chars).
pub fn validate_mcp_server_config(id: &str, name: &str, command: &str) -> Result<(), String> {
    let id = id.trim();
    let name = name.trim();
    let command = command.trim();
    if id.is_empty() {
        return Err("MCP 服务器 ID 不能为空".into());
    }
    if name.is_empty() {
        return Err("MCP 服务器名称不能为空".into());
    }
    if command.is_empty() {
        return Err("MCP 启动命令不能为空".into());
    }
    for (label, value) in [("ID", id), ("名称", name), ("命令", command)] {
        if value.contains('\r') || value.contains('\n') || value.as_bytes().contains(&0) {
            return Err(format!("MCP 服务器{label}不能包含换行或 NUL 字节"));
        }
    }
    Ok(())
}

/// Validate a list of MCP servers (required fields + duplicate id/name).
pub fn validate_mcp_servers(servers: &[McpServerConfig]) -> Result<(), String> {
    let mut ids: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for (idx, s) in servers.iter().enumerate() {
        validate_mcp_server_config(&s.id, &s.name, &s.command)
            .map_err(|e| format!("第 {} 个服务器：{e}", idx + 1))?;
        let id_key = s.id.trim().to_ascii_lowercase();
        if ids.contains(&id_key) {
            return Err(format!("MCP 服务器 ID 重复：{}", s.id.trim()));
        }
        ids.push(id_key);
        let name_key = s.name.trim().to_ascii_lowercase();
        if names.contains(&name_key) {
            return Err(format!("MCP 服务器名称重复：{}", s.name.trim()));
        }
        names.push(name_key);
        for key in s.env.keys() {
            if key.trim().is_empty()
                || key.contains('\r')
                || key.contains('\n')
                || key.as_bytes().contains(&0)
            {
                return Err(format!("MCP 服务器 {} 的环境变量 KEY 非法", s.name.trim()));
            }
        }
    }
    Ok(())
}

/// Validate RDP shared directory against the service safety boundary
/// (dedicated absolute/relative directory, no `..`/UNC/volume root/data dir/home).
pub fn validate_rdp_share_dir(data_dir: &Path, raw: &str) -> Result<(), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(());
    }
    if raw.contains('\0') || raw.contains('\n') || raw.contains('\r') {
        return Err("RDP 共享：目录路径包含非法控制字符".into());
    }
    let p = Path::new(raw);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        data_dir.parent().unwrap_or(data_dir).join(p)
    };
    for comp in candidate.components() {
        match comp {
            std::path::Component::ParentDir => return Err("RDP 共享：目录路径不能包含 `..`".into()),
            std::path::Component::Prefix(pre) => {
                #[cfg(windows)]
                if !matches!(pre.kind(), std::path::Prefix::Disk(_)) {
                    return Err("RDP 共享：仅支持本地盘符路径，不支持 UNC/设备路径".into());
                }
                #[cfg(not(windows))]
                let _ = pre;
            }
            _ => {}
        }
    }
    let ncomponents = candidate.components().count();
    #[cfg(windows)]
    if ncomponents <= 2 {
        return Err("RDP 共享：不能使用盘符根目录，请选择专用小目录".into());
    }
    #[cfg(not(windows))]
    if !candidate.is_absolute() || ncomponents <= 1 {
        return Err("RDP 共享：目录必须为绝对路径且不能是文件系统根".into());
    }
    // Lexical absolute path for boundary comparisons.
    let abs = if candidate.is_absolute() {
        candidate
    } else {
        std::env::current_dir()
            .map_err(|e| format!("RDP 共享：无法解析当前目录: {e}"))?
            .join(candidate)
    };
    let norm = |p: &Path| -> String {
        #[cfg(windows)]
        {
            p.to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_lowercase()
        }
        #[cfg(not(windows))]
        {
            p.to_string_lossy().trim_end_matches('/').to_string()
        }
    };
    let sep = std::path::MAIN_SEPARATOR;
    let is_same_or_ancestor = |root: &str, target: &str| {
        !root.is_empty() && (target == root || target.starts_with(&format!("{root}{sep}")))
    };
    let data_abs = if data_dir.is_absolute() {
        data_dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("RDP 共享：无法解析数据目录: {e}"))?
            .join(data_dir)
    };
    let abs_s = norm(&abs);
    let data_s = norm(&data_abs);
    if is_same_or_ancestor(&abs_s, &data_s) {
        return Err("RDP 共享：目录不能是数据目录或其上级（会暴露凭证库、数据库与日志）".into());
    }
    let home_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    if let Some(home) = std::env::var_os(home_key) {
        let home_abs = if Path::new(&home).is_absolute() {
            PathBuf::from(&home)
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&home))
                .unwrap_or_else(|_| PathBuf::from(&home))
        };
        let home_s = norm(&home_abs);
        if is_same_or_ancestor(&abs_s, &home_s) || abs_s == home_s {
            return Err("RDP 共享：目录不能是用户主目录或其上级，请选择专用小目录".into());
        }
    }
    Ok(())
}

impl ExtraFormState {
    pub fn from_app(a: &AppSettings) -> Self {
        let resolution = match a.graphics.resolution.as_str() {
            "1280x720" | "1600x900" | "1920x1080" | "window" => a.graphics.resolution.clone(),
            _ => "1600x900".to_string(),
        };
        let decode = match a.graphics.decode.as_str() {
            "auto" | "gpu" | "cpu" => a.graphics.decode.clone(),
            _ => "auto".to_string(),
        };
        let grant = match a.mcp_http.grant_level.as_str() {
            "write" | "dangerous" | "read" => a.mcp_http.grant_level.clone(),
            _ => "read".to_string(),
        };
        Self {
            gfx_resolution: resolution,
            gfx_fps: a.graphics.fps.to_string(),
            gfx_decode: decode,
            rdp_share_enabled: a.graphics.rdp_share.enabled,
            rdp_share_directory: a.graphics.rdp_share.directory.clone(),
            rdp_share_read_only: a.graphics.rdp_share.read_only,
            logging_enabled: a.logging.enabled,
            logging_transfer: a.logging.transfer_log,
            logging_command: a.logging.command_log,
            cleanup_enabled: a.cleanup.enabled,
            cleanup_purge_audit: a.cleanup.purge_audit,
            cleanup_server: a.cleanup.server,
            mcp_servers: a.mcp_servers.clone(),
            mcp_http_enabled: a.mcp_http.enabled,
            mcp_http_host: a.mcp_http.host.clone(),
            mcp_http_port: a.mcp_http.port.to_string(),
            mcp_http_grant_level: grant,
            mcp_http_allow_local_fs: a.mcp_http.allow_local_fs,
            mcp_allowed_tags: a.mcp_allowed_tags.join(", "),
            mcp_allowed_hosts: a.mcp_allowed_hosts.join(", "),
            mcp_local_root: a.mcp_local_root.clone(),
        }
    }

    /// Overlay this draft onto `base`, preserving unrelated AppSettings fields.
    pub fn apply_to(&self, base: &AppSettings, data_dir: &Path) -> Result<AppSettings, String> {
        let resolution = self.gfx_resolution.trim();
        if !matches!(resolution, "1280x720" | "1600x900" | "1920x1080" | "window") {
            return Err(
                "图形：不支持的远程桌面分辨率（仅支持 1280x720 / 1600x900 / 1920x1080 / window）"
                    .into(),
            );
        }
        let fps: u32 = self
            .gfx_fps
            .trim()
            .parse()
            .map_err(|_| "图形：帧率上限需为 1–120 的整数".to_string())?;
        if !(1..=120).contains(&fps) {
            return Err("图形：帧率上限需为 1–120 的整数".into());
        }
        let decode = self.gfx_decode.trim();
        if !matches!(decode, "auto" | "gpu" | "cpu") {
            return Err("图形：解码偏好仅支持 auto / gpu / cpu".into());
        }
        validate_rdp_share_dir(data_dir, &self.rdp_share_directory)?;

        let mut out = base.clone();
        let mut gfx = GraphicsSettings {
            resolution: resolution.to_string(),
            fps,
            decode: decode.to_string(),
            ..Default::default()
        };
        gfx.rdp_share.enabled = self.rdp_share_enabled;
        gfx.rdp_share.directory = self.rdp_share_directory.trim().to_string();
        gfx.rdp_share.read_only = self.rdp_share_read_only;
        out.graphics = gfx;
        out.logging = LoggingSettings {
            enabled: self.logging_enabled,
            transfer_log: self.logging_transfer,
            command_log: self.logging_command,
        };
        out.cleanup = CleanupSettings {
            enabled: self.cleanup_enabled,
            purge_audit: self.cleanup_purge_audit,
            server: self.cleanup_server,
        };

        let mut servers = self.mcp_servers.clone();
        for s in &mut servers {
            s.id = s.id.trim().to_string();
            s.name = s.name.trim().to_string();
            s.command = s.command.trim().to_string();
        }
        validate_mcp_servers(&servers)?;
        out.mcp_servers = servers;

        let host = self.mcp_http_host.trim();
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("MCP HTTP：监听地址不能为空且不能包含空白或控制字符".into());
        }
        let port: u16 = self
            .mcp_http_port
            .trim()
            .parse()
            .map_err(|_| "MCP HTTP：监听端口必须为 1024–65535 的整数".to_string())?;
        if port < 1024 {
            return Err("MCP HTTP：监听端口必须为 1024–65535 的整数".into());
        }
        let grant = match self
            .mcp_http_grant_level
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "write" => "write",
            "dangerous" => "dangerous",
            _ => "read",
        };
        out.mcp_http = McpHttpSettings {
            enabled: self.mcp_http_enabled,
            host: host.to_string(),
            port,
            grant_level: grant.to_string(),
            allow_local_fs: self.mcp_http_allow_local_fs,
        };
        out.mcp_allowed_tags = parse_list_text(&self.mcp_allowed_tags);
        out.mcp_allowed_hosts = parse_list_text(&self.mcp_allowed_hosts);
        out.mcp_local_root =
            jsh_app_service::mcp_caps::validate_mcp_local_root(&self.mcp_local_root, Some(data_dir))?;
        Ok(out)
    }
}

pub fn settings_from_app(a: &AppSettings) -> Settings {
    let background = if BACKGROUNDS.iter().any(|b| b.id == a.background) {
        a.background.clone()
    } else {
        "joker".to_string()
    };
    let bg = get_background(&background);
    let accent = if ACCENTS
        .iter()
        .any(|x| x.id == a.accent && x.light == bg.light)
    {
        a.accent.clone()
    } else {
        bg.accent.to_string()
    };
    let term_theme =
        if a.terminal.theme == "auto" || TERM_THEMES.iter().any(|t| t.id == a.terminal.theme) {
            a.terminal.theme.clone()
        } else {
            "joker-dark".to_string()
        };
    let cursor = match a.terminal.cursor_style.as_str() {
        "bar" | "underline" | "block" => a.terminal.cursor_style.clone(),
        _ => "block".to_string(),
    };
    let line_height = ((a.terminal.line_height * 100.0).round() as i64).clamp(100, 200) as u32;
    Settings {
        background,
        accent,
        term_theme,
        ui_scale: clamp_ui_scale(a.ui_scale),
        ui_font: clamp_ui_font(a.ui_font_size),
        compact: a.ui_density == "compact",
        window_opacity: clamp_window_opacity(a.window_opacity),
        term_font_size: clamp_term_font_size(a.terminal.font_size),
        term_line_height: clamp_term_line_height(line_height),
        term_cursor: cursor,
        term_scrollback: clamp_scrollback(a.terminal.scrollback),
        term_font: a.terminal.font_family.clone(),
        confirm_multiline_paste: a.terminal.confirm_multiline_paste,
    }
}

/// Overlay only the desktop-controlled UI fields onto the latest AppSettings
/// (keeps AI / MCP / graphics / logging / cleanup etc. untouched).
pub fn apply_settings_to_app(base: &AppSettings, s: &Settings) -> AppSettings {
    let mut out = base.clone();
    out.background = s.background.clone();
    out.accent = s.accent.clone();
    out.ui_scale = clamp_ui_scale(s.ui_scale);
    out.ui_font_size = clamp_ui_font(s.ui_font);
    out.ui_density = if s.compact {
        "compact".to_string()
    } else {
        "comfortable".to_string()
    };
    out.window_opacity = clamp_window_opacity(s.window_opacity);
    out.terminal.font_size = clamp_term_font_size(s.term_font_size);
    out.terminal.scrollback = clamp_scrollback(s.term_scrollback);
    out.terminal.theme = s.term_theme.clone();
    out.terminal.font_family = s.term_font.clone();
    out.terminal.line_height = clamp_term_line_height(s.term_line_height) as f64 / 100.0;
    out.terminal.cursor_style = s.term_cursor.clone();
    out.terminal.confirm_multiline_paste = s.confirm_multiline_paste;
    out
}

/// Merge explicit preference groups with service groups (associated with profiles).
pub fn combined_groups(prefs: &NativePreferences, service_groups: &[String]) -> Vec<String> {
    combine_groups(&prefs.groups, service_groups)
}

/// Convenience: current vault status snapshot for the settings page.
pub fn vault_snapshot(service: &AppService) -> VaultStatusDto {
    service.vault_status()
}

#[cfg(test)]
mod local_copy_tests {
    use super::*;

    #[test]
    fn unique_local_copy_dest_generates_copy_suffix_in_same_dir() {
        let root = std::env::temp_dir().join(format!("jsh_copy_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let f = root.join("hello.txt");
        std::fs::write(&f, b"abc").unwrap();

        let d1 = unique_local_copy_dest(
            &f.to_string_lossy(),
            &root.to_string_lossy(),
            "hello.txt",
        );
        assert!(d1.ends_with("hello (副本).txt"), "got {d1}");
        std::fs::write(&d1, b"abc").unwrap();

        let d2 = unique_local_copy_dest(
            &f.to_string_lossy(),
            &root.to_string_lossy(),
            "hello.txt",
        );
        assert!(d2.ends_with("hello (副本 2).txt"), "got {d2}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_dir_recursive_copies_tree_and_blocks_self_descendant() {
        let root = std::env::temp_dir().join(format!("jsh_dir_copy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src_dir");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), b"1").unwrap();
        std::fs::write(src.join("sub").join("b.txt"), b"22").unwrap();

        let dst = root.join("dst_dir");
        let (files, dirs) = copy_dir_recursive(&src, &dst).unwrap();
        assert_eq!(files, 2);
        assert_eq!(dirs, 2);
        assert_eq!(std::fs::read(dst.join("sub").join("b.txt")).unwrap(), b"22");

        // Self-descendant guard
        let bad = src.join("sub").join("nested");
        assert!(copy_dir_recursive(&src, &bad).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vault_export_writes_atomically_with_restrictive_mode() {
        let root = std::env::temp_dir().join(format!("jsh_vault_export_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let target = root.join("nested").join("vault-export.json");
        write_vault_export_file(&target, "{\"secret\":true}").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"secret\":true}");
        // 覆盖已有文件也必须经过临时文件替换并保持 0600。
        write_vault_export_file(&target, "{\"secret\":false}").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"secret\":false}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftovers: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remote_download_target_rejects_traversal_names() {
        let root = std::env::temp_dir().join(format!("jsh_remote_name_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(safe_remote_download_target(&root, "ok.txt").is_ok());
        for bad in ["", ".", "..", "../evil", "a/b", "a\\b", "bad\nname"] {
            assert!(
                safe_remote_download_target(&root, bad).is_err(),
                "should reject {bad:?}"
            );
        }
        #[cfg(windows)]
        assert!(safe_remote_download_target(&root, "NUL").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod ai_policy_form_tests {
    use super::*;

    #[test]
    fn ai_form_policy_roundtrip_list_profiles_and_mcp_tools() {
        let base = AiSettings::default();
        let mut form = AiFormState::from_ai(&base);
        assert!(!form.allow_list_profiles);
        assert!(form.mcp_tool_names.is_empty());
        assert!(!form.allow_read_terminal && !form.allow_list_sessions);

        form.allow_read_terminal = true;
        form.allow_list_profiles = true;
        form.mcp_tool_names = "mcp:search, lookup , mcp:search, *".into();
        let out = form.apply_to(&base).unwrap();
        let actions = &out.access_policy.allowed_actions;
        assert!(actions.contains(&AiAction::ReadTerminal));
        assert!(actions.contains(&AiAction::ListProfiles));
        assert!(actions.contains(&AiAction::CallTool("mcp:search".into())));
        assert!(actions.contains(&AiAction::CallTool("lookup".into())));
        assert!(actions.contains(&AiAction::CallTool("*".into())));
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a, AiAction::CallTool(_)))
                .count(),
            3
        );

        let back = AiFormState::from_ai(&out);
        assert!(back.allow_list_profiles && back.allow_read_terminal);
        assert_eq!(back.mcp_tool_names, "*, mcp:search, lookup");

        // All checkboxes unchecked + empty MCP names = unrestricted (empty action list).
        let mut unrestricted_form = form.clone();
        unrestricted_form.allow_read_terminal = false;
        unrestricted_form.allow_list_profiles = false;
        unrestricted_form.mcp_tool_names = "  ".into();
        let unrestricted = unrestricted_form.apply_to(&base).unwrap();
        assert!(unrestricted.access_policy.allowed_actions.is_empty());
        let back_unrestricted = AiFormState::from_ai(&unrestricted);
        assert!(!back_unrestricted.allow_read_terminal);
        assert!(!back_unrestricted.allow_list_profiles);
        assert!(back_unrestricted.mcp_tool_names.is_empty());
    }

    #[test]
    fn locked_secret_key_preservation_keeps_previous_placeholder() {
        let mut previous = AiSettings::default();
        previous.api_key = jsh_app_service::LOCKED_SECRET_PLACEHOLDER.to_string();
        previous.provider = Some(AiProviderConfig::OpenAI(OpenAiConfig {
            base_url: "https://example.test/v1".into(),
            api_key: jsh_app_service::LOCKED_SECRET_PLACEHOLDER.to_string(),
            model: "m".into(),
        }));
        let mut target = AiSettings::default();
        target.provider = previous.provider.clone();
        preserve_ai_secret_keys(&mut target, &previous);
        assert_eq!(target.api_key, jsh_app_service::LOCKED_SECRET_PLACEHOLDER);
        match target.provider {
            Some(AiProviderConfig::OpenAI(c)) => {
                assert_eq!(c.api_key, jsh_app_service::LOCKED_SECRET_PLACEHOLDER)
            }
            _ => panic!("expected OpenAI provider"),
        }
        let mut cleared = AiSettings::default();
        preserve_ai_secret_keys(&mut cleared, &AiSettings::default());
        assert!(cleared.api_key.is_empty());
    }
}
