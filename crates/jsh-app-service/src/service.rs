//! 共享应用服务入口：`AppService` / `ServiceOptions` / `ServiceError`。
//!
//! 原生桌面入口（Slint 等）与测试/无 UI 模式通过这里初始化 JokerShell 全部业务核心：
//! 数据目录、SQLite、凭证保险库、known_hosts、审计日志、EventBus、AppState、AppRuntime
//! 以及必要的后台任务（runtime.run / 本地 PTY 输出泵 / DSR 应答 / 内置 MCP HTTP 服务）。
//!
//! - 初始化不依赖 Tauri 或任何 UI 框架；测试/无 UI 模式传临时目录即可。
//! - 事件统一经 `jsh_protocol::EventBus` 广播；用 [`AppService::subscribe_events`] 订阅
//!   [`Event`]（TerminalOutput / SessionStateChanged / FrameUpdated / TransferEvent / AI 事件等）。
//! - 二进制图形帧用 [`AppService::subscribe_gfx`] 或 [`AppService::subscribe_gfx_mpsc`] 订阅
//!   [`gfx_hub::GfxHub`]（JGF1 帧包）。
//! - 业务方法沿用核心层的 `Result<T, String>`（错误文本可直接展示）；初始化/启动返回
//!   [`ServiceError`]。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dashmap::DashMap;
use jsh_core::SessionId;
use jsh_protocol::{Command, Event, EventBus};
use jsh_session::SessionManager;
use jsh_store::{
    AppStore, InMemoryCredentialStore, KeyringCredentialStore, KnownHostsStore, SqliteStore, Vault,
};
use tokio::sync::broadcast;

use crate::commands::{
    self, AgentIdentityDto, FileContentDto, GfxSpecDto, JumpCandidateDto, KnownHostsImportDto,
    LocalPathInfoDto, LocalRemoveReport, NewConnection, ProfileDto, SerialConfigJson,
    TestConnectionInput, TestConnectionResult, VaultStatusDto,
};
use crate::gfx_hub::{FrameSink, GfxHub};
use crate::host_targets::HostTargets;
use crate::metrics::MetricsSink;
use crate::runtime::AppRuntime;
use crate::settings::AppSettings;
use crate::state::AppState;
use crate::transfers::TransferRecord;

/// 凭证后端选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CredentialsBackend {
    /// 自动：`JSH_CREDENTIAL_BACKEND=keyring` 且系统 keyring 可用时走 keyring，否则主口令保险库。
    #[default]
    Auto,
    /// 主口令保险库（Argon2id + AES-GCM，SQLite 落盘，本地 `vault.key` 懒加载）。
    Vault,
    /// 系统 keyring（不可用时初始化报错）。
    Keyring,
    /// 仅内存凭证（自检/临时会话，进程退出即丢）。
    Memory,
}

/// 服务初始化选项。
#[derive(Debug, Clone)]
pub struct ServiceOptions {
    /// 数据目录（调用者传入；SQLite `jokershell.db`、`known_hosts`、`vault.key`、日志等落在此）。
    pub data_dir: PathBuf,
    /// 审计日志目录；`None` = `<data_dir>/logs`。
    pub audit_dir: Option<PathBuf>,
    /// 本地终端 shell；`None` = Windows `cmd.exe` / 其它 `/bin/sh`。
    pub shell: Option<String>,
    /// 本地模式（不降级 SSH；对应原 `--local`）。
    pub local_only: bool,
    /// 凭证后端。
    pub credential_backend: CredentialsBackend,
    /// 禁用 `vault.key` 自动加载（必须显式主口令解锁）。
    pub no_vault_auto_unlock: bool,
    /// 初始化时用于解锁保险库的主口令（可选；不落盘；也可用环境变量 `JSH_VAULT_PASS`）。
    pub vault_passphrase: Option<String>,
    /// 执行一次性凭证迁移（旧命名引用 / 明文代理密码 / keyring → 保险库）。
    pub run_legacy_migrations: bool,
    /// 在打开数据库前复制旧目录数据（仅新库时生效；默认 false）。
    pub migrate_legacy_app_data: bool,
    /// 显式指定旧数据目录（仅 `migrate_legacy_app_data=true` 时使用；`None` = 自动发现）。
    /// 桌面端应让用户明确选择旧目录，而不是依赖隐式扫描。
    pub legacy_data_dir: Option<PathBuf>,
    /// 空库时自动插入内置 Local Shell 连接（默认 true）。
    pub ensure_default_local_profile: bool,
    /// 初始化全局 tracing 日志文件（`logging::init`；默认 false，由调用方决定）。
    pub init_logging: bool,
    /// `EventBus` 容量（命令队列与事件广播，默认 256）。
    pub event_capacity: usize,
    /// `start()` 时若设置启用了内置 MCP HTTP 服务则自动拉起（默认 true）。
    pub start_mcp_http: bool,
    /// `start()` 时启动 DSR（`ESC[6n`）自动应答；原生终端没有 xterm.js 时必须开启（默认 true）。
    pub respond_to_dsr: bool,
}

impl Default for ServiceOptions {
    fn default() -> Self {
        Self {
            data_dir: std::env::temp_dir().join("jokershell-service"),
            audit_dir: None,
            shell: None,
            local_only: false,
            credential_backend: CredentialsBackend::Auto,
            no_vault_auto_unlock: false,
            vault_passphrase: None,
            run_legacy_migrations: false,
            migrate_legacy_app_data: false,
            legacy_data_dir: None,
            ensure_default_local_profile: true,
            init_logging: false,
            event_capacity: 256,
            start_mcp_http: true,
            respond_to_dsr: true,
        }
    }
}

impl ServiceOptions {
    /// 以给定数据目录创建默认选项（临时目录测试可直接用）。
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            ..Self::default()
        }
    }

    /// 设置为纯内存凭证（测试/无持久凭证场景）。
    pub fn with_memory_credentials(mut self) -> Self {
        self.credential_backend = CredentialsBackend::Memory;
        self
    }

    /// 设置凭证后端。
    pub fn with_credentials(mut self, backend: CredentialsBackend) -> Self {
        self.credential_backend = backend;
        self
    }

    /// 设置本地终端 shell。
    pub fn with_shell(mut self, shell: impl Into<String>) -> Self {
        self.shell = Some(shell.into());
        self
    }

    /// 显式指定旧数据目录（配合 `migrate_legacy_app_data=true`）。
    pub fn with_legacy_data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.legacy_data_dir = Some(dir.into());
        self
    }

    /// 无窗口 MCP stdio 服务端初始化选项：不自动迁移旧数据、不执行凭证迁移、
    /// 不绑定内置 MCP HTTP 端口、不写日志文件、不自动补建默认连接。
    /// 供 `--mcp-server` 等无窗口入口显式使用，避免隐式改写用户数据或监听端口。
    pub fn headless_mcp(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            audit_dir: None,
            shell: None,
            local_only: false,
            credential_backend: CredentialsBackend::Auto,
            no_vault_auto_unlock: false,
            vault_passphrase: None,
            run_legacy_migrations: false,
            migrate_legacy_app_data: false,
            legacy_data_dir: None,
            ensure_default_local_profile: false,
            init_logging: false,
            event_capacity: 256,
            start_mcp_http: false,
            respond_to_dsr: false,
        }
    }
}

/// 将已存在的目录路径 canonicalize 为绝对规范路径；Windows 下去掉 `\\\\?\\C:` 扩展前缀，
/// 保持路径展示与已有配置一致。
fn normalize_existing_dir(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        if let Some(text) = canonical.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                if rest.as_bytes().get(1) == Some(&b':') {
                    return Ok(PathBuf::from(rest));
                }
            }
        }
    }
    Ok(canonical)
}

/// 服务初始化/启动错误。
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("文件系统错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("打开数据库失败: {0}")]
    Database(String),
    #[error("打开凭证保险库失败: {0}")]
    Vault(String),
    #[error("配置错误: {0}")]
    Config(String),
    #[error("打开 known_hosts 失败: {0}")]
    KnownHosts(String),
    #[error("后台任务启动失败: {0}")]
    Runtime(String),
}

/// 服务状态快照（供桌面状态栏/诊断使用）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    pub data_dir: String,
    pub started: bool,
    /// "vault" | "keyring" | "memory"
    pub credential_mode: String,
    pub vault_initialized: bool,
    pub vault_ready: bool,
    pub profile_count: usize,
    pub session_count: usize,
}

/// 共享应用服务实例：持有 `AppState` 与后台任务句柄。
///
/// 典型用法：
/// ```no_run
/// use std::sync::Arc;
/// use jsh_app_service::{AppService, ServiceOptions};
///
/// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let service = Arc::new(AppService::new(ServiceOptions::new("./data"))?);
/// service.start()?; // 需在 tokio runtime 上下文中；也可用 start_with_handle
/// let mut events = service.subscribe_events();
/// # let _ = &mut events;
/// # Ok(())
/// # }
/// ```
pub struct AppService {
    state: AppState,
    bus: Arc<EventBus>,
    runtime: Arc<AppRuntime>,
    options: ServiceOptions,
    started: AtomicBool,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    runtime_handle: Mutex<Option<tokio::runtime::Handle>>,
}

impl std::fmt::Debug for AppService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppService")
            .field("data_dir", &self.options.data_dir)
            .field("started", &self.is_started())
            .field("credential_mode", &self.credential_mode())
            .finish()
    }
}

impl AppService {
    /// 按选项初始化全部核心（不启动后台任务；后台任务由 [`start`](Self::start) /
    /// [`start_with_handle`](Self::start_with_handle) 启动）。
    ///
    /// 初始化内容：数据目录、SQLite `jokershell.db`、凭证保险库 / keyring / 内存凭证、
    /// 可选旧数据迁移、`known_hosts`、审计日志、默认 Local Shell 连接、EventBus、
    /// SessionManager、`AppRuntime`（restore_layout + 载入设置并热更新 AI/图形配置）、`AppState`。
    pub fn new(mut options: ServiceOptions) -> Result<Self, ServiceError> {
        if options.data_dir.as_os_str().is_empty() {
            return Err(ServiceError::Config("data_dir 不能为空".into()));
        }
        // 先规范化为绝对路径并收紧目录权限（Unix 0700），供 MCP 保护路径比较等使用。
        let data_dir = std::path::absolute(&options.data_dir)?;
        crate::logging::secure_dir_all(&data_dir)?;
        let data_dir = normalize_existing_dir(&data_dir)?;
        options.data_dir = data_dir.clone();
        // 环境变量/选项必须传入 AppState：不仅启动时不加载，运行期也不得写回 vault.key。
        let no_auto_unlock =
            options.no_vault_auto_unlock || std::env::var("JSH_VAULT_NO_AUTOUNLOCK").is_ok();
        // RDP 剪贴板文件默认落地目录（通过进程内状态设置，避免修改全局环境变量）。
        jsh_rdp::set_default_drop_dir(data_dir.join("rdp-drop"));

        // 全局日志（可选）：默认 ERROR 级别，写 <data_dir>/logs。
        if options.init_logging {
            let _ = crate::logging::init(&data_dir);
        }

        let audit_dir = options
            .audit_dir
            .clone()
            .unwrap_or_else(|| data_dir.join("logs"));
        let audit_dir = std::path::absolute(&audit_dir)?;
        crate::logging::secure_dir_all(&audit_dir)?;
        let audit_dir = normalize_existing_dir(&audit_dir)?;
        options.audit_dir = Some(audit_dir.clone());

        let db_path = data_dir.join("jokershell.db");
        let db_existed = db_path.exists();
        if options.migrate_legacy_app_data && !db_existed {
            let migration = if let Some(src) = options.legacy_data_dir.as_deref() {
                crate::data_migration::execute_data_migration(
                    src,
                    &data_dir,
                    crate::data_migration::DataMigrationOptions::default(),
                )
                .map(Some)
            } else {
                crate::migrations::copy_legacy_files_report(&data_dir, &db_path)
            };
            match migration {
                Ok(Some(report)) => tracing::info!(
                    "旧数据迁移完成: status={} items={} skipped={} marker={}",
                    report.status,
                    report.items.len(),
                    report.skipped.len(),
                    report.marker_path
                ),
                Ok(None) => {}
                Err(e) => {
                    return Err(ServiceError::Config(format!(
                        "迁移旧数据失败（源数据保持不变，目标未写入部分迁移）: {e}"
                    )));
                }
            }
        }

        // ── 凭证后端：内存 / keyring / 主口令保险库 ──────────────────────
        let env_keyring = std::env::var("JSH_CREDENTIAL_BACKEND")
            .map(|v| v.eq_ignore_ascii_case("keyring"))
            .unwrap_or(false);
        let backend = match options.credential_backend {
            CredentialsBackend::Auto if env_keyring => CredentialsBackend::Keyring,
            CredentialsBackend::Auto => CredentialsBackend::Vault,
            other => other,
        };

        let sqlite = Arc::new(
            SqliteStore::open(&db_path).map_err(|e| ServiceError::Database(e.to_string()))?,
        );

        let (store, vault): (Arc<AppStore>, Option<Arc<Vault>>) = match backend {
            CredentialsBackend::Memory => {
                let creds: Arc<dyn jsh_core::CredentialStore> =
                    Arc::new(InMemoryCredentialStore::default());
                (
                    Arc::new(AppStore::new(sqlite.clone(), sqlite.clone(), creds)),
                    None,
                )
            }
            CredentialsBackend::Keyring => {
                if !KeyringCredentialStore::available() {
                    return Err(ServiceError::Config(
                        "系统凭据库（keyring）不可用，无法使用 keyring 凭证后端".into(),
                    ));
                }
                let creds: Arc<dyn jsh_core::CredentialStore> =
                    Arc::new(KeyringCredentialStore::new());
                let store = Arc::new(AppStore::new(sqlite.clone(), sqlite.clone(), creds));
                // 从 Vault 后端切到 keyring：旧保险库仍存在且可用时，把凭证（含设置密钥）
                // 两阶段迁移到系统 keyring，避免切换后端后连接密码/API key 丢失。
                let old_vault = if no_auto_unlock {
                    Vault::open(&db_path)
                } else {
                    Vault::open_with_dk_file(&db_path, data_dir.join("vault.key"))
                };
                if let Ok(v) = old_vault {
                    if !v.is_ready() && v.is_initialized() {
                        // 若启动时显式提供了主口令，先解锁旧保险库以便完成一次性迁移。
                        if let Some(pass) = options
                            .vault_passphrase
                            .clone()
                            .or_else(|| std::env::var("JSH_VAULT_PASS").ok())
                        {
                            let _ = v.unlock(&pass);
                        }
                    }
                    if v.is_ready() {
                        let copied =
                            crate::migrations::migrate_vault_credentials_to_keyring(&store, &v);
                        if copied > 0 {
                            tracing::info!("已从保险库迁移 {copied} 条凭证到系统 keyring");
                        }
                    } else if v.is_initialized() {
                        tracing::warn!(
                            "检测到旧凭证保险库但当前锁定，暂无法迁移到 keyring；请先解锁保险库或使用 vault 后端"
                        );
                    }
                }
                (store, None)
            }
            CredentialsBackend::Vault | CredentialsBackend::Auto => {
                let opened = if no_auto_unlock {
                    Vault::open(&db_path)
                } else {
                    Vault::open_with_dk_file(&db_path, data_dir.join("vault.key"))
                };
                let vault = Arc::new(opened.map_err(|e| ServiceError::Vault(e.to_string()))?);
                if no_auto_unlock {
                    // 禁用自动解锁：清除历史残留的 vault.key，且不加载/采纳它。
                    if let Err(e) = jsh_store::local_key::clear_dk(&data_dir) {
                        tracing::warn!("清除本地自动解锁密钥失败: {e}");
                    }
                }
                if !vault.is_initialized() {
                    tracing::warn!("凭证保险库尚未设置主口令：请通过 vault_initialize 初始化");
                } else if !vault.is_ready() && !no_auto_unlock {
                    // 一次性迁移：老版本把自动解锁 DK 存在 OS keyring，本地 vault.key 还不存在时
                    // 尝试采纳旧 DK（校验通过后写入本地密钥文件）。
                    if let Some(old_key) = jsh_store::keyring_store::load_auto_unlock_key() {
                        match vault.try_adopt_key(old_key) {
                            Ok(true) => {
                                tracing::info!("已从系统凭据库迁移保险库密钥到本地 vault.key")
                            }
                            Ok(false) => {
                                tracing::warn!("系统凭据库中的旧密钥与保险库不匹配，已忽略")
                            }
                            Err(e) => tracing::warn!("迁移旧密钥失败: {e}"),
                        }
                    }
                }
                let explicit_pass = options.vault_passphrase.clone();
                let pass = explicit_pass
                    .clone()
                    .or_else(|| std::env::var("JSH_VAULT_PASS").ok());
                if let Some(pass) = pass {
                    if let Err(e) = vault.unlock(&pass) {
                        if explicit_pass.is_some() && vault.is_initialized() {
                            return Err(ServiceError::Vault(format!("解锁凭证保险库失败: {e}")));
                        }
                        tracing::warn!("解锁凭证保险库失败: {e}");
                    }
                }
                let creds: Arc<dyn jsh_core::CredentialStore> = vault.clone();
                (
                    Arc::new(AppStore::new(sqlite.clone(), sqlite.clone(), creds)),
                    Some(vault),
                )
            }
        };

        // ── 一次性迁移（可选）──────────────────────────────────────────
        if options.run_legacy_migrations {
            crate::migrations::migrate_credential_refs(&store);
            crate::migrations::migrate_plaintext_proxy_passwords(&store);
            if let Err(e) = crate::migrations::migrate_legacy_settings_secrets(&store) {
                tracing::warn!("迁移旧设置明文密钥失败: {e}");
            }
            if let Some(v) = &vault {
                if v.is_ready() {
                    crate::migrations::migrate_keyring_credentials_to_vault(&store, v);
                }
            }
        }

        // ── 已知主机指纹持久化 ─────────────────────────────────────────
        // KnownHostsStore::open 自身会隔离超大/损坏文件；若仍因目录/权限等失败，
        // 这里备份损坏文件后重建，避免单个损坏文件阻断整个应用启动。
        let known_hosts_path = data_dir.join("known_hosts");
        let verifier = match KnownHostsStore::open(&known_hosts_path) {
            Ok(v) => Arc::new(v),
            Err(e) => {
                tracing::warn!("加载 known_hosts 失败，尝试备份后重建: {e}");
                let backup = data_dir.join(format!(
                    "known_hosts.corrupt-{}",
                    chrono::Utc::now().timestamp_millis()
                ));
                if known_hosts_path.exists() {
                    if let Err(rename_err) = std::fs::rename(&known_hosts_path, &backup) {
                        tracing::warn!("备份损坏 known_hosts 失败: {rename_err}");
                    }
                }
                match KnownHostsStore::open(&known_hosts_path) {
                    Ok(v) => Arc::new(v),
                    Err(e2) => {
                        tracing::warn!("重建 known_hosts 失败，改用备用路径: {e2}");
                        let fallback = data_dir.join("known_hosts.recovered");
                        Arc::new(
                            KnownHostsStore::open(&fallback)
                                .map_err(|e3| ServiceError::KnownHosts(e3.to_string()))?,
                        )
                    }
                }
            }
        };

        // ── 空库默认本地 shell 连接 ─────────────────────────────────────
        if options.ensure_default_local_profile && store.profiles().is_empty() {
            let mut p = jsh_core::ConnectionProfile::new(
                "Local Shell",
                jsh_core::Protocol::Local,
                "localhost",
                0,
            );
            if let Ok(id) = store.allocate_profile_id() {
                p.id = id;
            }
            p.credential_ref = jsh_core::CredentialRef::new("jokershell:local");
            let _ = store.upsert_profile(&p);
            // 保险库未初始化/锁定时凭证写入会失败：profile 仍保留，初始化/解锁后由
            // commands::ensure_local_shell_credential 补建默认空密码凭证。
            if let Err(e) = store.put_credential(
                &p.credential_ref,
                &jsh_core::Credential {
                    username: "local".into(),
                    secret: jsh_core::Secret::Password(String::new()),
                },
            ) {
                tracing::warn!("创建 Local Shell 默认凭证失败（将在解锁/初始化后重试）: {e}");
            }
        }

        // ── 审计 ───────────────────────────────────────────────────────
        let audit = Arc::new(crate::audit::AuditLogger::new(audit_dir));

        // ── EventBus / SessionManager / AppRuntime ─────────────────────
        let bus = Arc::new(EventBus::new(options.event_capacity.max(16)));
        let sessions = Arc::new(SessionManager::new());
        let shell = options
            .shell
            .clone()
            .unwrap_or_else(|| default_shell().to_string());
        let active_sid: Arc<Mutex<Option<SessionId>>> = Arc::new(Mutex::new(None));
        let mut runtime = AppRuntime::new(
            bus.clone(),
            Some(store.clone()),
            verifier.clone(),
            sessions,
            shell,
            options.local_only,
            data_dir.clone(),
            audit.clone(),
        );
        // 运行时与命令层/MCP 共用同一个活动会话句柄，杜绝两套状态漂移。
        runtime.attach_active_state(active_sid.clone());
        let runtime = Arc::new(runtime);
        runtime.restore_layout();

        // 加载设置并热更新 AI / 图形配置 / 审计过滤。
        // 锁定时设置里的密钥是占位符：传给运行时前剥离，绝不把占位符当真实密钥使用。
        let settings_report = AppSettings::load_report(Some(&store));
        let app_settings = settings_report
            .settings
            .clone()
            .without_locked_placeholders();
        audit.configure(&app_settings.logging);
        audit.configure_cleanup(&app_settings.cleanup);
        runtime.reload_ai(&app_settings.ai);
        runtime.reload_graphics(&app_settings.graphics);

        let state = AppState {
            bus: bus.clone(),
            runtime: runtime.clone(),
            store: Some(store),
            vault,
            data_dir: data_dir.clone(),
            no_vault_auto_unlock: no_auto_unlock,
            active_sid,
            audit,
            ftp_sessions: Arc::new(DashMap::new()),
            smb_sessions: Arc::new(DashMap::new()),
            gfx_hub: Arc::new(GfxHub::default()),
            known_hosts: verifier,
            transfers: runtime.transfers(),
            mcp_http: Arc::new(crate::mcp_http::McpHttpManager::default()),
        };
        // 凭证后端就绪时补建可能因首次启动失败而缺失的 Local Shell 默认凭证。
        let secrets_ready = state
            .vault
            .as_ref()
            .map(|v| v.is_ready())
            .unwrap_or(true);
        if secrets_ready {
            if let Err(e) = commands::ensure_local_shell_credential(&state) {
                tracing::warn!("{e}");
            }
        }

        Ok(Self {
            state,
            bus,
            runtime,
            options,
            started: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
            runtime_handle: Mutex::new(tokio::runtime::Handle::try_current().ok()),
        })
    }

    /// 启动后台任务（必须在 tokio runtime 上下文中调用）：
    /// `runtime.run()` 命令消费循环、本地 PTY 输出泵（20ms）、DSR 自动应答、
    /// 图形帧桥（EventBus `FrameUpdated` → `GfxHub` JGF1 二进制包）、
    /// 以及设置里启用的内置 MCP HTTP 服务。重复调用幂等。
    pub fn start(self: &Arc<Self>) -> Result<(), ServiceError> {
        let handle = tokio::runtime::Handle::try_current().map_err(|e| {
            ServiceError::Runtime(format!(
                "start() 需要在 tokio runtime 上下文中调用（或使用 start_with_handle）: {e}"
            ))
        })?;
        self.start_with_handle(&handle)
    }

    /// 用显式 tokio Handle 启动后台任务（可在非 async 上下文调用）。
    pub fn start_with_handle(
        self: &Arc<Self>,
        handle: &tokio::runtime::Handle,
    ) -> Result<(), ServiceError> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        *self
            .runtime_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());

        // 1) 命令消费循环：EventBus(Command) → AppRuntime。
        {
            let runtime = self.runtime.clone();
            tasks.push(handle.spawn(async move {
                runtime.run().await;
            }));
        }
        // 2) 本地 PTY 输出泵：read_terminal 读取的网格文本依赖它持续填充。
        {
            let runtime = self.runtime.clone();
            tasks.push(handle.spawn(async move {
                loop {
                    if runtime.has_sessions() {
                        runtime.pump_local().await;
                        runtime.reap_dead_sessions().await;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    } else {
                        // 无活动会话时降频至 200ms，避免后台 50 Hz 空转唤醒 CPU。
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }));
        }
        // 3) 无 xterm.js 环境模拟前端 DSR（ESC[6n）应答，否则本地 shell 卡在等光标位置。
        if self.options.respond_to_dsr {
            let bus = self.bus.clone();
            // Subscribe before spawning so an early TerminalOutput cannot be
            // missed between start() returning and the task being polled.
            let mut rx = bus.subscribe();
            tasks.push(handle.spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(Event::TerminalOutput { session_id, chunk }) => {
                            if let Some(resp) = jsh_pty::dsr_response(&chunk) {
                                let _ = bus.try_send_command(Command::WritePty {
                                    session_id,
                                    data: resp,
                                });
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }));
        }
        // 4) 图形二进制帧桥：EventBus(FrameUpdated) → GfxHub(JGF1)。
        //    仅当该会话存在二进制订阅者时才编码/推送（无订阅者零开销，不影响其它事件）；
        //    整帧矩形（left=0/top=0/width>=fb_width/height>=fb_height）按前端 bridge
        //    同样规则置 FLAG_FULL_REFRESH。seq 由 GfxHub 每会话从 0 递增。
        {
            let bus = self.bus.clone();
            let gfx_hub = self.state.gfx_hub.clone();
            // Subscribe synchronously: a FrameUpdated published immediately
            // after start() must not race the scheduled task and be lost.
            let mut rx = bus.subscribe();
            tasks.push(handle.spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(Event::FrameUpdated {
                            session_id,
                            left,
                            top,
                            width,
                            height,
                            stride,
                            fb_width,
                            fb_height,
                            rgba,
                            at_ms,
                        }) => {
                            if !gfx_hub.has_subscriber(session_id) {
                                continue;
                            }
                            let flags = if left == 0
                                && top == 0
                                && width >= fb_width
                                && height >= fb_height
                            {
                                crate::gfx_hub::FLAG_FULL_REFRESH
                            } else {
                                0
                            };
                            gfx_hub.send_frame(
                                session_id,
                                (left, top, width, height),
                                (fb_width, fb_height),
                                u32::from(stride),
                                &rgba,
                                flags,
                                at_ms,
                            );
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }));
        }
        // 5) 设置里启用了内置 MCP HTTP 服务时自动拉起（复用当前进程状态）。
        if self.options.start_mcp_http {
            let report = AppSettings::load_report(self.state.store.as_deref());
            let settings = report.settings.clone().without_locked_placeholders();
            if settings.mcp_http.enabled {
                let state_for_mcp = Arc::new(self.state.clone());
                let settings_for_mcp = settings.clone();
                tasks.push(handle.spawn(async move {
                    let state_for_err = state_for_mcp.clone();
                    if let Err(e) = state_for_mcp
                        .mcp_http
                        .reconcile(state_for_mcp.clone(), &settings_for_mcp)
                        .await
                    {
                        tracing::warn!("启动时自动拉起内置 MCP HTTP 服务失败: {e}");
                        state_for_err.bus.publish(Event::Error {
                            request_id: 0,
                            error: jsh_core::DomainError::user(format!(
                                "启动内置 MCP HTTP 服务失败: {e}"
                            )),
                        });
                    }
                }));
            }
        }
        // 6) 启动时自动连接设置里启用且 auto_start 的 MCP 服务器。
        //    凭证后端锁定/不可用时推迟到 vault_unlock 的刷新流程，避免使用空密钥启动子进程。
        {
            let report = AppSettings::load_report(self.state.store.as_deref());
            if report.credentials_available() {
                let settings = report.settings.without_locked_placeholders();
                let runtime = self.runtime.clone();
                tasks.push(handle.spawn(async move {
                    runtime.mcp_autostart(&settings.mcp_servers).await;
                }));
            } else {
                tracing::info!(
                    "凭证后端未就绪（锁定或不可用），MCP 自动连接推迟到解锁后刷新"
                );
            }
        }
        Ok(())
    }

    /// 停止后台任务并持久化布局（可重复调用）。不关闭数据库文件本身；
    /// 建议先关闭未结束的会话再调用。Drop 时也会停止剩余任务。
    pub fn shutdown(&self) {
        self.started.store(false, Ordering::SeqCst);
        self.state.mcp_http.stop_listener();
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        for task in tasks.drain(..) {
            task.abort();
        }
        drop(tasks);
        self.runtime.persist_layout();
    }

    // ── 访问器 ────────────────────────────────────────────────────────

    pub fn state(&self) -> &AppState {
        &self.state
    }

    pub fn runtime(&self) -> &Arc<AppRuntime> {
        &self.runtime
    }

    /// 初始化/启动时捕获的 tokio 句柄（若 `new` 在 runtime 外调用且尚未 `start`，则为 `None`）。
    pub fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.runtime_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn event_bus(&self) -> &Arc<EventBus> {
        &self.bus
    }

    pub fn bus(&self) -> &Arc<EventBus> {
        &self.bus
    }

    pub fn store(&self) -> Option<&Arc<AppStore>> {
        self.state.store.as_ref()
    }

    pub fn vault(&self) -> Option<&Arc<Vault>> {
        self.state.vault.as_ref()
    }

    pub fn gfx_hub(&self) -> &Arc<GfxHub> {
        &self.state.gfx_hub
    }

    pub fn data_dir(&self) -> &Path {
        &self.state.data_dir
    }

    pub fn options(&self) -> &ServiceOptions {
        &self.options
    }

    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    pub fn credential_mode(&self) -> &'static str {
        match (&self.options.credential_backend, &self.state.vault) {
            (CredentialsBackend::Memory, _) => "memory",
            (_, Some(_)) => "vault",
            (_, None) => "keyring",
        }
    }

    /// 订阅 EventBus 事件（`Event::TerminalOutput` / `SessionStateChanged` / `SessionReady` /
    /// `FrameUpdated` / `TransferEvent` / `Ai*` / `DirListing` 等）。可多次调用获得独立订阅。
    pub fn subscribe_events(&self) -> broadcast::Receiver<Event> {
        self.bus.subscribe()
    }

    /// 直接向 EventBus 发布事件（供外壳注入自定义提示等）。
    pub fn publish_event(&self, event: Event) {
        self.bus.publish(event);
    }

    /// 安装指标事件出口（全局一次性；桌面壳把 payload 转成自己的事件）。
    pub fn install_metrics_sink(&self, sink: MetricsSink) {
        crate::metrics::install_sink(sink);
    }

    /// 当前活动会话（由 set_active_session 维护）。
    pub fn active_session_id(&self) -> Option<SessionId> {
        *self
            .state
            .active_sid
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 服务状态快照。
    pub fn status(&self) -> ServiceStatus {
        ServiceStatus {
            data_dir: self.state.data_dir.to_string_lossy().into_owned(),
            started: self.is_started(),
            credential_mode: self.credential_mode().to_string(),
            vault_initialized: self
                .state
                .vault
                .as_ref()
                .map(|v| v.is_initialized())
                .unwrap_or(false),
            vault_ready: self
                .state
                .vault
                .as_ref()
                .map(|v| v.is_ready())
                .unwrap_or(false),
            profile_count: self
                .state
                .store
                .as_ref()
                .map(|s| s.profiles().len())
                .unwrap_or(0),
            session_count: self.runtime.sessions_snapshot().len(),
        }
    }

    // ── 连接配置（profiles）──────────────────────────────────────────

    pub fn list_profiles(&self) -> Vec<ProfileDto> {
        commands::list_profiles(&self.state)
    }

    pub fn list_groups(&self) -> Vec<String> {
        commands::list_groups(&self.state)
    }

    pub fn list_jump_candidates(&self) -> Vec<JumpCandidateDto> {
        commands::list_jump_candidates(&self.state)
    }

    /// 读取单个连接配置（不存在/无效 id 返回错误文本）。
    pub fn get_profile(&self, id: &str) -> Result<ProfileDto, String> {
        let pid = id
            .parse::<u64>()
            .map(jsh_core::ProfileId)
            .map_err(|_| format!("无效的连接 id: {id}"))?;
        let store = self
            .state
            .store
            .as_ref()
            .ok_or_else(|| "未启用持久化存储".to_string())?;
        let profile = store
            .profile(pid)
            .ok_or_else(|| format!("连接不存在: {id}"))?;
        Ok(commands::profile_dto(store, &profile))
    }

    pub fn create_profile(&self, conn: NewConnection) -> Result<ProfileDto, String> {
        commands::create_profile_impl(&self.state, conn)
    }

    pub fn update_profile(&self, id: &str, conn: NewConnection) -> Result<ProfileDto, String> {
        commands::update_profile_impl(&self.state, id, conn)
    }

    pub fn delete_profile(&self, id: &str) -> Result<(), String> {
        commands::delete_profile_impl(&self.state, id)
    }

    pub fn duplicate_profile(&self, id: &str, group: Option<&str>) -> Result<ProfileDto, String> {
        commands::duplicate_profile_impl(&self.state, id, group)
    }

    pub fn toggle_fav(&self, id: &str) -> Result<bool, String> {
        commands::toggle_fav(&self.state, id.to_string())
    }

    pub fn mark_profile_used(&self, id: &str) -> Result<u64, String> {
        commands::mark_profile_used(&self.state, id.to_string())
    }

    /// [`mark_profile_used`](Self::mark_profile_used) 的简写别名（对应命令名 mark_used）。
    pub fn mark_used(&self, id: &str) -> Result<u64, String> {
        self.mark_profile_used(id)
    }

    pub fn set_profile_group(&self, id: &str, group: Option<&str>) -> Result<ProfileDto, String> {
        commands::set_profile_group(&self.state, id.to_string(), group.map(str::to_string))
    }

    /// 导出全部连接为 JSON（不含任何明文凭证）。
    pub fn export_profiles(&self) -> Result<String, String> {
        commands::export_profiles(&self.state)
    }

    /// 导入连接 JSON：`mode` 为 `"merge"` 或 `"replace"`；返回实际导入条数。
    pub fn import_profiles(&self, json: &str, mode: &str) -> Result<usize, String> {
        commands::import_profiles(&self.state, json.to_string(), mode.to_string())
    }

    // ── 设置 ──────────────────────────────────────────────────────────

    pub fn get_settings(&self) -> AppSettings {
        commands::get_settings(&self.state)
    }

    /// 保存设置并应用热更新（AI 供应商/图形/AI 审计过滤，异步差量启停 MCP HTTP 与 MCP 子进程）。
    pub fn save_settings(&self, settings: AppSettings) -> Result<(), String> {
        commands::save_settings(&self.state, settings)
    }

    // ── 会话 / 终端 ──────────────────────────────────────────────────

    /// 连接指定 id 的连接（SSH 直接等待握手错误，其它协议投递命令/直连）。
    pub async fn connect(&self, profile_id: &str) -> Result<(), String> {
        commands::connect(&self.state, profile_id.to_string()).await
    }

    /// 以附加启动命令连接指定 SSH 连接（进入容器 / 附加隐藏 Shell 会话）。
    pub async fn connect_with_command(&self, profile_id: &str, command: &str) -> Result<(), String> {
        commands::connect_with_command(&self.state, profile_id.to_string(), command.to_string())
            .await
    }

    /// 以容器终端方式连接 SSH，并绑定容器文件通道（独立浮窗使用）。
    pub async fn connect_with_container(
        &self,
        profile_id: &str,
        command: &str,
        container: crate::host_targets::HostContainer,
    ) -> Result<(), String> {
        commands::connect_with_container(
            &self.state,
            profile_id.to_string(),
            command.to_string(),
            container,
        )
        .await
    }

    /// 自动发现当前 SSH 会话主机上的 Proxmox/Docker/Podman 容器与 tmux/screen/herdr 会话。
    pub async fn discover_host_targets(&self, sid: &str) -> Result<HostTargets, String> {
        let sid_num = sid
            .parse::<u64>()
            .map(jsh_core::SessionId)
            .map_err(|_| format!("无效会话: {sid}"))?;
        let command = crate::host_targets::discovery_command();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.state.runtime.exec_ssh_command(sid_num, &command),
        )
        .await
        .map_err(|_| "自动发现超时：目标主机响应过慢".to_string())?
        .map_err(|e| format!("自动发现失败：{e}"))?;
        let (_code, output) = result;
        crate::host_targets::parse_look_output(&output).ok_or_else(|| {
            "未获取到发现结果（目标可能不是 Linux/POSIX 环境，或 /bin/sh 不可用）".to_string()
        })
    }

    /// 在指定 SSH 会话上执行容器生命周期命令（命令由 host_targets 严格校验后构造）。
    pub async fn run_host_container_action(
        &self,
        sid: &str,
        command: &str,
    ) -> Result<(), String> {
        let sid_num = sid
            .parse::<u64>()
            .map(jsh_core::SessionId)
            .map_err(|_| format!("无效会话: {sid}"))?;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(45),
            self.state.runtime.exec_ssh_command(sid_num, command),
        )
        .await
        .map_err(|_| "容器操作超时，请稍后刷新查看状态".to_string())?
        .map_err(|e| format!("容器操作失败：{e}"))?;
        let (code, output) = result;
        if code == 0 {
            return Ok(());
        }
        let mut detail = output.trim().to_string();
        if detail.chars().count() > 400 {
            detail = detail.chars().take(400).collect::<String>() + "…";
        }
        if detail.is_empty() {
            Err(format!("命令退出码 {code}"))
        } else {
            Err(detail)
        }
    }

    /// 新建本地 shell 标签页（复用/自动补建 Local Shell 连接）。
    pub fn new_local_session(&self) -> Result<(), String> {
        commands::new_local_session(&self.state)
    }

    /// 建立串口会话并接入 EventBus。
    pub async fn connect_serial(&self, config: SerialConfigJson) -> Result<(), String> {
        commands::connect_serial(&self.state, config).await
    }

    pub fn list_serial_ports(&self) -> Result<Vec<String>, String> {
        commands::list_serial_ports()
    }

    pub async fn close_session(&self, sid: &str) -> Result<(), String> {
        commands::close_session_impl(&self.state, sid).await
    }

    pub async fn reconnect_session(
        &self,
        sid: &str,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<String, String> {
        commands::reconnect_session_impl(&self.state, sid, profile_id, tab_id).await
    }

    /// 以 stdio 方式运行 MCP 服务端（JSON-RPC 走 stdout，日志不得写入 stdout）。
    /// 与旧版 `app.exe --mcp-server` 对齐：授权来自 `--mcp-allow*` / `JSH_MCP_ALLOW`。
    pub async fn run_stdio_mcp(&self) -> Result<(), String> {
        let args: Vec<String> = std::env::args().collect();
        let grants = crate::mcp_grants::McpGrants::parse(
            &args,
            std::env::var("JSH_MCP_ALLOW").ok().as_deref(),
        )?;
        self.run_stdio_mcp_with_grants(grants).await
    }

    /// 以已解析授权运行 stdio MCP 服务端（桌面入口可先解析 `--mcp-allow` 再调用，
    /// 避免参数被通用 CLI 解析器提前拒绝）。
    pub async fn run_stdio_mcp_with_grants(
        &self,
        grants: crate::mcp_grants::McpGrants,
    ) -> Result<(), String> {
        let state = Arc::new(self.state.clone());
        let server = Arc::new(jsh_mcp::server::JshMcpServer::new(Arc::new(
            crate::mcp_server::AppBackend::new(state.clone()),
        )));
        grants.apply(&server);
        let audit = state.data_dir.join("logs").join("mcp-audit.log");
        if let Err(e) = server.set_audit_file(&audit) {
            eprintln!("无法写入 MCP 审计文件 {}: {e}", audit.display());
        }
        eprintln!("MCP 授权: {}", grants.describe());
        server.record_audit(
            "__startup__",
            jsh_mcp::AuthDecision::Allowed,
            &format!("policy: {}", grants.describe()),
        );
        server
            .run_stdio()
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub async fn set_active_session(&self, sid: Option<&str>) -> Result<(), String> {
        commands::set_active_session(&self.state, sid.map(str::to_string)).await
    }

    /// 向终端发送文本输入（经 EventBus Command::WritePty）。
    pub async fn terminal_input(&self, sid: &str, data: &str) -> Result<(), String> {
        commands::terminal_input_impl(&self.state, sid, data).await
    }

    /// 向终端发送原始字节（含二进制/非 UTF-8 输入）。
    pub async fn terminal_input_bytes(&self, sid: &str, data: &[u8]) -> Result<(), String> {
        let session_id = sid
            .parse::<u64>()
            .map(SessionId)
            .map_err(|_| format!("无效会话: {sid}"))?;
        self.bus
            .send_command(Command::WritePty {
                session_id,
                data: data.to_vec(),
            })
            .await;
        Ok(())
    }

    pub fn resize_terminal(&self, sid: &str, cols: u16, rows: u16) {
        commands::resize_terminal_impl(&self.state, sid, cols, rows);
    }

    /// 读取会话终端网格的纯文本（由本地 PTY 输出泵/远端事件持续更新）。
    pub async fn terminal_text(&self, sid: &str) -> Result<String, String> {
        commands::terminal_text(&self.state, sid.to_string()).await
    }

    /// 读取当前活动会话的终端文本（无活动会话返回空串）。
    pub async fn active_terminal_text(&self) -> String {
        commands::terminal_text(
            &self.state,
            self.active_session_id()
                .map(|s| s.get().to_string())
                .unwrap_or_default(),
        )
        .await
        .unwrap_or_default()
    }

    /// 异步发送图形会话输入（RDP/VNC 键鼠、剪贴板）。
    pub async fn send_input(
        &self,
        sid: &str,
        event: jsh_core::InputEvent,
        target: &str,
    ) -> Result<(), String> {
        commands::send_input(&self.state, sid.to_string(), event, target.to_string()).await
    }

    // ── 图形帧订阅（GfxHub / JGF1 二进制帧）────────────────────────────

    /// 订阅图形帧二进制通道（任意 [`FrameSink`] 实现），返回订阅句柄。
    pub fn subscribe_gfx(&self, sid: &str, sink: Arc<dyn FrameSink>) -> Result<u64, String> {
        if std::env::var("JSH_GFX_TRANSPORT")
            .map(|v| v.eq_ignore_ascii_case("legacy"))
            .unwrap_or(false)
        {
            return Err("JSH_GFX_TRANSPORT=legacy：已强制使用旧 JSON 帧通道".into());
        }
        let sid = sid
            .parse::<u64>()
            .map(SessionId)
            .map_err(|_| format!("无效会话: {sid}"))?;
        Ok(self.state.gfx_hub.subscribe(sid, sink))
    }

    /// 订阅图形帧二进制通道（tokio mpsc 出口），返回 `(订阅句柄, 接收端)`。
    pub fn subscribe_gfx_mpsc(
        &self,
        sid: &str,
        capacity: usize,
    ) -> Result<(u64, tokio::sync::mpsc::Receiver<Vec<u8>>), String> {
        if std::env::var("JSH_GFX_TRANSPORT")
            .map(|v| v.eq_ignore_ascii_case("legacy"))
            .unwrap_or(false)
        {
            return Err("JSH_GFX_TRANSPORT=legacy：已强制使用旧 JSON 帧通道".into());
        }
        let sid = sid
            .parse::<u64>()
            .map(SessionId)
            .map_err(|_| format!("无效会话: {sid}"))?;
        Ok(self.state.gfx_hub.subscribe_mpsc(sid, capacity))
    }

    pub fn unsubscribe_gfx(&self, sid: &str, sub: u64) -> Result<(), String> {
        commands::gfx_unsubscribe(&self.state, sid.to_string(), sub)
    }

    pub fn gfx_session_spec(&self, sid: &str) -> Result<GfxSpecDto, String> {
        commands::gfx_session_spec(&self.state, sid.to_string())
    }

    pub fn set_gfx_viewport(
        &self,
        width: u16,
        height: u16,
        sid: Option<&str>,
    ) -> Option<GfxSpecDto> {
        commands::set_gfx_viewport(&self.state, width, height, sid.map(str::to_string))
    }

    pub async fn resize_session_display(
        &self,
        sid: &str,
        width: u16,
        height: u16,
    ) -> Result<(), String> {
        commands::resize_session_display(&self.state, sid.to_string(), width, height).await
    }

    pub async fn request_full_frame(&self, sid: &str) -> Result<(), String> {
        commands::request_full_frame(&self.state, sid.to_string()).await
    }

    // ── 会话录像 / 指标 / 转发 ────────────────────────────────────────

    pub fn set_session_recording(&self, enabled: bool) -> Result<(), String> {
        commands::set_session_recording(&self.state, enabled)
    }

    pub fn get_session_recording_enabled(&self) -> bool {
        commands::get_session_recording_enabled(&self.state)
    }

    pub fn get_session_recording(&self, sid: &str) -> Result<String, String> {
        commands::get_session_recording(&self.state, sid.to_string())
    }

    pub fn set_metrics_watch(&self, sid: &str, active: bool) -> Result<(), String> {
        commands::set_metrics_watch(sid.to_string(), active)
    }

    pub fn set_ssh_otp(&self, otp: &str) -> Result<(), String> {
        commands::set_ssh_otp(otp.to_string())
    }

    pub fn set_agent_forwarding(&self, enabled: bool) -> Result<(), String> {
        commands::set_agent_forwarding(&self.state, enabled)
    }

    pub fn get_agent_forwarding(&self) -> bool {
        commands::get_agent_forwarding(&self.state)
    }

    pub async fn list_agent_identities(&self) -> Result<Vec<AgentIdentityDto>, String> {
        commands::list_agent_identities().await
    }

    pub fn probe_sftp(&self, sid: &str) -> Result<(), String> {
        commands::probe_sftp(&self.state, sid.to_string())
    }

    pub fn add_forward(
        &self,
        sid: &str,
        kind: i32,
        listen: &str,
        target: &str,
    ) -> Result<(), String> {
        commands::add_forward_impl(&self.state, sid, kind, listen, target)
    }

    pub fn remove_forward(&self, sid: &str, forward_id: u64) -> Result<(), String> {
        commands::remove_forward_impl(&self.state, sid, forward_id)
    }

    pub fn list_forwards(&self, sid: &str) -> Vec<serde_json::Value> {
        commands::list_forwards_impl(&self.state, sid)
    }

    pub fn enable_sudo(&self, sid: &str, password: Option<&str>) -> Result<(), String> {
        commands::enable_sudo(&self.state, sid.to_string(), password.map(str::to_string))
    }

    // ── 本地文件 ──────────────────────────────────────────────────────

    pub fn read_local_dir(&self, path: &str) -> Result<Vec<serde_json::Value>, String> {
        commands::read_local_dir(path.to_string())
    }

    pub fn list_local_drives(&self) -> Result<Vec<serde_json::Value>, String> {
        commands::list_local_drives()
    }

    pub fn local_home_dir(&self) -> String {
        commands::local_home_dir()
    }

    pub fn local_path_info(&self, path: &str) -> Result<LocalPathInfoDto, String> {
        commands::local_path_info(path.to_string())
    }

    pub fn read_local_file(&self, path: &str) -> Result<FileContentDto, String> {
        commands::read_local_file(path.to_string())
    }

    /// 覆盖写入本地文件（原生桌面入口由调用方负责弹出确认）。
    pub async fn write_local_file(&self, path: &str, content: &str) -> Result<(), String> {
        commands::write_local_file(path.to_string(), content.to_string()).await
    }

    pub fn local_mkdir(&self, path: &str) -> Result<(), String> {
        commands::local_mkdir(path.to_string())
    }

    pub fn local_rename(&self, from: &str, to: &str) -> Result<(), String> {
        commands::local_rename(from.to_string(), to.to_string())
    }

    pub async fn local_remove(&self, path: &str) -> Result<LocalRemoveReport, String> {
        commands::local_remove(path.to_string()).await
    }

    /// 本地复制（纳入统一传输中心，支持进度事件/暂停取消）。
    pub async fn local_copy(&self, from: &str, to: &str) -> Result<(), String> {
        commands::local_copy(&self.state, from.to_string(), to.to_string()).await
    }

    // ── 远端文件 / 统一传输中心 ────────────────────────────────────────

    pub async fn list_dir(&self, sid: &str, path: &str) -> Result<u64, String> {
        commands::list_dir(&self.state, sid.to_string(), path.to_string()).await
    }

    pub async fn read_remote_file(&self, sid: &str, path: &str) -> Result<FileContentDto, String> {
        commands::read_remote_file_impl(&self.state, sid, path).await
    }

    pub async fn write_remote_file(
        &self,
        sid: &str,
        path: &str,
        content: &str,
    ) -> Result<(), String> {
        commands::write_remote_file_impl(&self.state, sid, path, content).await
    }

    pub async fn file_mkdir(&self, sid: &str, path: &str) -> Result<(), String> {
        commands::file_mkdir_impl(&self.state, sid, path).await
    }

    pub async fn file_rename(&self, sid: &str, from: &str, to: &str) -> Result<(), String> {
        commands::file_rename_impl(&self.state, sid, from, to).await
    }

    pub async fn file_remove(&self, sid: &str, path: &str) -> Result<(), String> {
        commands::file_remove_impl(&self.state, sid, path).await
    }

    pub async fn file_chmod(&self, sid: &str, path: &str, mode: u32) -> Result<(), String> {
        commands::file_chmod_impl(&self.state, sid, path, mode).await
    }

    pub async fn sftp_upload_dir(
        &self,
        sid: &str,
        local_dir: &str,
        remote_parent: &str,
    ) -> Result<(usize, usize), String> {
        commands::sftp_upload_dir_impl(&self.state, sid, local_dir, remote_parent).await
    }

    pub async fn sftp_download_dir(
        &self,
        sid: &str,
        remote_dir: &str,
        local_parent: &str,
    ) -> Result<(usize, usize), String> {
        commands::sftp_download_dir_impl(&self.state, sid, remote_dir, local_parent).await
    }

    pub async fn start_upload(
        &self,
        sid: &str,
        remote_dir: &str,
        local_path: &str,
    ) -> Result<String, String> {
        commands::start_upload(
            &self.state,
            sid.to_string(),
            remote_dir.to_string(),
            local_path.to_string(),
        )
        .await
    }

    pub async fn start_download(
        &self,
        sid: &str,
        remote_path: &str,
        local_path: &str,
    ) -> Result<String, String> {
        commands::start_download(
            &self.state,
            sid.to_string(),
            remote_path.to_string(),
            local_path.to_string(),
        )
        .await
    }

    pub fn list_transfers(&self) -> Vec<TransferRecord> {
        commands::list_transfers(&self.state)
    }

    pub async fn pause_transfer(&self, task_id: u64) -> Result<(), String> {
        commands::pause_transfer(&self.state, task_id).await
    }

    pub async fn resume_transfer(&self, task_id: u64) -> Result<(), String> {
        commands::resume_transfer(&self.state, task_id).await
    }

    pub async fn cancel_transfer(&self, task_id: u64) -> Result<(), String> {
        commands::cancel_transfer(&self.state, task_id).await
    }

    pub async fn retry_transfer(&self, task_id: u64) -> Result<(), String> {
        commands::retry_transfer(&self.state, task_id).await
    }

    pub fn clear_transfers(&self) -> usize {
        commands::clear_transfers(&self.state)
    }

    pub async fn upload_compressed(
        &self,
        sid: &str,
        local_path: &str,
        remote_dir: &str,
    ) -> Result<String, String> {
        commands::upload_compressed_impl(&self.state, sid, local_path, remote_dir).await
    }

    pub async fn download_compressed(
        &self,
        sid: &str,
        remote_path: &str,
        local_dir: &str,
    ) -> Result<String, String> {
        commands::download_compressed_impl(&self.state, sid, remote_path, local_dir).await
    }

    // ── 文件预览 ──────────────────────────────────────────────────────

    pub async fn inspect_file(
        &self,
        kind: &str,
        sid: &str,
        path: &str,
        nested_path: Option<Vec<String>>,
    ) -> Result<crate::preview::FileInspectDto, String> {
        crate::preview::inspect_file(
            &self.state,
            kind.to_string(),
            sid.to_string(),
            path.to_string(),
            nested_path,
        )
        .await
    }

    // ── FTP / FTPS ────────────────────────────────────────────────────

    pub async fn ftp_list_dir(
        &self,
        sid: &str,
        path: Option<&str>,
    ) -> Result<crate::ftp::FtpListingDto, String> {
        crate::ftp::ftp_list_dir(&self.state, sid.to_string(), path.map(str::to_string)).await
    }

    pub async fn ftp_read_file(&self, sid: &str, path: &str) -> Result<FileContentDto, String> {
        crate::ftp::ftp_read_file(&self.state, sid.to_string(), path.to_string()).await
    }

    pub async fn ftp_write_file(&self, sid: &str, path: &str, content: &str) -> Result<(), String> {
        crate::ftp::ftp_write_file(
            &self.state,
            sid.to_string(),
            path.to_string(),
            content.to_string(),
        )
        .await
    }

    pub async fn ftp_mkdir(&self, sid: &str, path: &str) -> Result<(), String> {
        crate::ftp::ftp_mkdir(&self.state, sid.to_string(), path.to_string()).await
    }

    pub async fn ftp_remove(&self, sid: &str, path: &str) -> Result<(), String> {
        crate::ftp::ftp_remove(&self.state, sid.to_string(), path.to_string()).await
    }

    pub async fn ftp_remove_tree(
        &self,
        sid: &str,
        path: &str,
    ) -> Result<crate::ftp::FtpDeleteReportDto, String> {
        crate::ftp::ftp_remove_tree(&self.state, sid.to_string(), path.to_string()).await
    }

    pub async fn ftp_rename(&self, sid: &str, from: &str, to: &str) -> Result<(), String> {
        crate::ftp::ftp_rename(
            &self.state,
            sid.to_string(),
            from.to_string(),
            to.to_string(),
        )
        .await
    }

    pub async fn ftp_quit(&self, sid: &str) -> Result<(), String> {
        crate::ftp::ftp_quit(&self.state, sid.to_string()).await
    }

    pub async fn ftp_upload(
        &self,
        sid: &str,
        local_path: &str,
        remote_path: &str,
    ) -> Result<(), String> {
        crate::ftp::ftp_upload(
            &self.state,
            sid.to_string(),
            local_path.to_string(),
            remote_path.to_string(),
        )
        .await
    }

    pub async fn ftp_download(
        &self,
        sid: &str,
        remote_path: &str,
        local_path: &str,
    ) -> Result<(), String> {
        crate::ftp::ftp_download(
            &self.state,
            sid.to_string(),
            remote_path.to_string(),
            local_path.to_string(),
        )
        .await
    }

    /// FTP 上传并返回续传结果（full/append/rest/complete + 字节数）。
    /// `resume=Some(false)` 时强制全量覆盖；`None`/`Some(true)` 按远端 SIZE 续传或跳过已完整文件。
    pub async fn ftp_upload_resume(
        &self,
        sid: &str,
        local_path: &str,
        remote_path: &str,
        resume: Option<bool>,
    ) -> Result<crate::ftp::FtpTransferOutcomeDto, String> {
        crate::ftp::ftp_upload_resume(
            &self.state,
            sid.to_string(),
            local_path.to_string(),
            remote_path.to_string(),
            resume,
        )
        .await
    }

    /// FTP 下载并返回续传结果；`resume=Some(true)` 时按本地已有长度 REST 续传，
    /// 已完整则返回 mode=complete，服务器拒绝 REST 时回退全量并置 `restFallback=true`。
    /// `resume=Some(false)` 强制全量覆盖（旧 `ftp_download` 行为）。
    pub async fn ftp_download_resume(
        &self,
        sid: &str,
        remote_path: &str,
        local_path: &str,
        resume: Option<bool>,
    ) -> Result<crate::ftp::FtpTransferOutcomeDto, String> {
        crate::ftp::ftp_download_resume(
            &self.state,
            sid.to_string(),
            remote_path.to_string(),
            local_path.to_string(),
            resume,
        )
        .await
    }

    /// FTP 目录递归上传（`remote_dir` 为精确远端根目录），返回完整成功/跳过/失败统计。
    pub async fn ftp_upload_tree(
        &self,
        sid: &str,
        local_path: &str,
        remote_dir: &str,
    ) -> Result<crate::ftp::FtpTreeReportDto, String> {
        crate::ftp::ftp_upload_tree(
            &self.state,
            sid.to_string(),
            local_path.to_string(),
            remote_dir.to_string(),
        )
        .await
    }

    /// FTP 目录递归上传到父目录下（旧 UI 语义：在 `remote_parent` 下创建本地目录同名子目录）。
    pub async fn ftp_upload_tree_to_parent(
        &self,
        sid: &str,
        local_dir: &str,
        remote_parent: &str,
    ) -> Result<crate::ftp::FtpTreeReportDto, String> {
        crate::ftp::ftp_upload_tree_to_parent(
            &self.state,
            sid.to_string(),
            local_dir.to_string(),
            remote_parent.to_string(),
        )
        .await
    }

    /// 带选项（resume / into_parent）的 FTP 目录递归上传。
    pub async fn ftp_upload_tree_with_options(
        &self,
        sid: &str,
        local_path: &str,
        remote_dir: &str,
        options: crate::ftp::FtpTreeTransferOptions,
    ) -> Result<crate::ftp::FtpTreeReportDto, String> {
        crate::ftp::ftp_upload_tree_with_options(
            &self.state,
            sid.to_string(),
            local_path.to_string(),
            remote_dir.to_string(),
            options,
        )
        .await
    }

    /// FTP 目录递归下载（`local_dir` 为精确本地根目录），返回完整成功/跳过/失败统计。
    pub async fn ftp_download_tree(
        &self,
        sid: &str,
        remote_path: &str,
        local_dir: &str,
    ) -> Result<crate::ftp::FtpTreeReportDto, String> {
        crate::ftp::ftp_download_tree(
            &self.state,
            sid.to_string(),
            remote_path.to_string(),
            local_dir.to_string(),
        )
        .await
    }

    /// FTP 目录递归下载到父目录下（旧 UI 语义：在 `local_parent` 下创建远端目录同名子目录）。
    pub async fn ftp_download_tree_into_parent(
        &self,
        sid: &str,
        remote_dir: &str,
        local_parent: &str,
    ) -> Result<crate::ftp::FtpTreeReportDto, String> {
        crate::ftp::ftp_download_tree_into_parent(
            &self.state,
            sid.to_string(),
            remote_dir.to_string(),
            local_parent.to_string(),
        )
        .await
    }

    /// 带选项（resume / into_parent）的 FTP 目录递归下载。
    pub async fn ftp_download_tree_with_options(
        &self,
        sid: &str,
        remote_path: &str,
        local_dir: &str,
        options: crate::ftp::FtpTreeTransferOptions,
    ) -> Result<crate::ftp::FtpTreeReportDto, String> {
        crate::ftp::ftp_download_tree_with_options(
            &self.state,
            sid.to_string(),
            remote_path.to_string(),
            local_dir.to_string(),
            options,
        )
        .await
    }

    // ── SMB ───────────────────────────────────────────────────────────

    pub async fn smb_list_shares(&self, sid: &str) -> Result<Vec<String>, String> {
        crate::smb::smb_list_shares(&self.state, sid.to_string()).await
    }

    pub async fn smb_list_dir(
        &self,
        sid: &str,
        path: &str,
    ) -> Result<crate::smb::SmbListingDto, String> {
        crate::smb::smb_list_dir(&self.state, sid.to_string(), path.to_string()).await
    }

    pub async fn smb_read_file(&self, sid: &str, path: &str) -> Result<FileContentDto, String> {
        crate::smb::smb_read_file(&self.state, sid.to_string(), path.to_string()).await
    }

    pub async fn smb_write_file(&self, sid: &str, path: &str, content: &str) -> Result<(), String> {
        crate::smb::smb_write_file(
            &self.state,
            sid.to_string(),
            path.to_string(),
            content.to_string(),
        )
        .await
    }

    pub async fn smb_mkdir(&self, sid: &str, path: &str) -> Result<(), String> {
        crate::smb::smb_mkdir(&self.state, sid.to_string(), path.to_string()).await
    }

    pub async fn smb_rename(&self, sid: &str, from: &str, to: &str) -> Result<(), String> {
        crate::smb::smb_rename(
            &self.state,
            sid.to_string(),
            from.to_string(),
            to.to_string(),
        )
        .await
    }

    pub async fn smb_remove(&self, sid: &str, path: &str) -> Result<(), String> {
        crate::smb::smb_remove(&self.state, sid.to_string(), path.to_string()).await
    }

    pub async fn smb_download_file(
        &self,
        sid: &str,
        remote_path: &str,
        local_path: &str,
    ) -> Result<crate::smb::SmbDownloadDto, String> {
        crate::smb::smb_download_file(
            &self.state,
            sid.to_string(),
            remote_path.to_string(),
            local_path.to_string(),
        )
        .await
    }

    /// SMB 目标注册表受限管理员开关状态（只读）。
    pub async fn smb_restricted_admin_status(
        &self,
        sid: &str,
    ) -> Result<crate::smb::SmbRamStatusDto, String> {
        crate::smb::smb_restricted_admin_status_impl(&self.state, sid).await
    }

    /// 写入 `DisableRestrictedAdmin=0` 并回读验证。
    pub async fn smb_enable_restricted_admin(
        &self,
        sid: &str,
    ) -> Result<crate::smb::SmbRamOutcomeDto, String> {
        crate::smb::smb_enable_restricted_admin_impl(&self.state, sid).await
    }

    pub async fn smb_upload_file(
        &self,
        sid: &str,
        local_path: &str,
        remote_path: &str,
    ) -> Result<crate::smb::SmbDownloadDto, String> {
        crate::smb::smb_upload_file(
            &self.state,
            sid.to_string(),
            local_path.to_string(),
            remote_path.to_string(),
        )
        .await
    }

    pub async fn smb_download_dir(
        &self,
        sid: &str,
        remote_path: &str,
        local_dir: &str,
    ) -> Result<crate::smb::SmbDownloadDto, String> {
        crate::smb::smb_download_dir(
            &self.state,
            sid.to_string(),
            remote_path.to_string(),
            local_dir.to_string(),
        )
        .await
    }

    pub async fn smb_upload_dir(
        &self,
        sid: &str,
        local_dir: &str,
        remote_parent: &str,
    ) -> Result<crate::smb::SmbDownloadDto, String> {
        crate::smb::smb_upload_dir(
            &self.state,
            sid.to_string(),
            local_dir.to_string(),
            remote_parent.to_string(),
        )
        .await
    }

    /// SMB 目录递归下载（完整成功/跳过/失败统计）。
    pub async fn smb_download_tree(
        &self,
        sid: &str,
        remote_path: &str,
        local_dir: &str,
    ) -> Result<crate::smb::TreeTransferReportDto, String> {
        crate::smb::smb_download_tree(
            &self.state,
            sid.to_string(),
            remote_path.to_string(),
            local_dir.to_string(),
        )
        .await
    }

    /// SMB 目录递归上传（完整成功/跳过/失败统计）。
    pub async fn smb_upload_tree(
        &self,
        sid: &str,
        local_dir: &str,
        remote_parent: &str,
    ) -> Result<crate::smb::TreeTransferReportDto, String> {
        crate::smb::smb_upload_tree(
            &self.state,
            sid.to_string(),
            local_dir.to_string(),
            remote_parent.to_string(),
        )
        .await
    }

    // ── SSH 服务端审计面修改 ──────────────────────────────────────────

    pub async fn ssh_server_audit_status(
        &self,
        sid: &str,
    ) -> Result<crate::server_mod::SshAuditStatusDto, String> {
        crate::server_mod::ssh_server_audit_status_impl(&self.state, sid).await
    }

    pub async fn ssh_server_modify(&self, sid: &str, action: &str) -> Result<String, String> {
        crate::server_mod::ssh_server_modify_impl(&self.state, sid, action).await
    }

    pub async fn ssh_save_login_audit(&self, sid: &str) -> Result<String, String> {
        crate::server_mod::ssh_save_login_audit_impl(&self.state, sid).await
    }

    // ── 连接测试 / AI ─────────────────────────────────────────────────

    pub async fn test_connection(
        &self,
        input: TestConnectionInput,
    ) -> Result<TestConnectionResult, String> {
        commands::test_connection(&self.state, input).await
    }

    /// 向 AI 发送提示（事件经 EventBus：AiThinking/AiToken/AiToolCall/AiDone）。
    pub fn ai_prompt(
        &self,
        text: &str,
        sid: Option<&str>,
        images: Option<Vec<jsh_protocol::AiImageAttachment>>,
    ) -> Result<(), String> {
        commands::ai_prompt(
            &self.state,
            text.to_string(),
            sid.map(str::to_string),
            images,
        )
    }

    pub fn ai_cancel(&self, sid: Option<&str>) -> Result<usize, String> {
        commands::ai_cancel(&self.state, sid.map(str::to_string))
    }

    pub async fn ai_confirm_tool(
        &self,
        request_id: u64,
        call_id: &str,
        allow: bool,
    ) -> Result<(), String> {
        commands::ai_confirm_tool(&self.state, request_id, call_id.to_string(), allow).await
    }

    pub async fn test_ai(&self, settings: AppSettings) -> Result<String, String> {
        commands::test_ai(settings).await
    }

    pub async fn list_ai_models(&self, settings: AppSettings) -> Result<Vec<String>, String> {
        commands::list_ai_models(settings).await
    }

    // ── 工作区 ────────────────────────────────────────────────────────

    pub fn save_workspace(&self, name: &str) -> Result<(), String> {
        commands::save_workspace(&self.state, name.to_string())
    }

    pub fn list_workspaces(&self) -> Vec<String> {
        commands::list_workspaces(&self.state)
    }

    pub fn load_workspace(&self, name: &str) -> Result<(), String> {
        commands::load_workspace(&self.state, name.to_string())
    }

    // ── 保险库 / known_hosts ──────────────────────────────────────────

    pub fn vault_status(&self) -> VaultStatusDto {
        let mut status = commands::vault_status(&self.state);
        // 内存凭证后端没有保险库/keyring：如实上报，避免 UI 误显示为系统密钥环。
        if matches!(self.options.credential_backend, CredentialsBackend::Memory)
            && self.state.vault.is_none()
        {
            status.mode = "memory".into();
            status.initialized = false;
            status.unlocked = false;
        }
        status
    }

    pub fn vault_initialize(&self, passphrase: &str) -> Result<(), String> {
        commands::vault_initialize(&self.state, passphrase.to_string())
    }

    pub fn vault_unlock(&self, passphrase: &str) -> Result<(), String> {
        commands::vault_unlock(&self.state, passphrase.to_string())
    }

    pub fn vault_lock(&self) -> Result<(), String> {
        commands::vault_lock(&self.state)
    }

    pub fn vault_reset(&self, delete_profiles: bool) -> Result<(), String> {
        commands::vault_reset(&self.state, delete_profiles)
    }

    pub fn vault_change_passphrase(
        &self,
        old_passphrase: &str,
        new_passphrase: &str,
    ) -> Result<(), String> {
        commands::vault_change_passphrase(
            &self.state,
            old_passphrase.to_string(),
            new_passphrase.to_string(),
        )
    }

    pub fn vault_export(&self, passphrase: &str) -> Result<String, String> {
        commands::vault_export(&self.state, passphrase.to_string())
    }

    pub fn import_known_hosts(
        &self,
        path: Option<&str>,
        text: Option<&str>,
        append_conflicts: Option<bool>,
    ) -> Result<KnownHostsImportDto, String> {
        commands::import_known_hosts(
            &self.state,
            path.map(str::to_string),
            text.map(str::to_string),
            append_conflicts,
        )
    }

    // ── MCP 客户端 / 内置 HTTP 服务端 ─────────────────────────────────

    pub async fn mcp_connect(&self, id: &str) -> Result<String, String> {
        commands::mcp_connect(&self.state, id.to_string()).await
    }

    pub async fn mcp_disconnect(&self, id: &str) -> Result<(), String> {
        commands::mcp_disconnect(&self.state, id.to_string()).await
    }

    pub async fn mcp_list_tools(&self, id: &str) -> Result<Vec<jsh_mcp::client::ToolInfo>, String> {
        commands::mcp_list_tools(&self.state, id.to_string()).await
    }

    /// 手动调用已连接 MCP 服务器的工具；`confirmed=false` 时若策略需要确认则返回 RequiresConfirmation。
    pub async fn mcp_call_tool(
        &self,
        server: &str,
        tool: &str,
        args: serde_json::Value,
        confirmed: bool,
    ) -> Result<crate::runtime::McpToolCallOutcome, String> {
        commands::mcp_call_tool(
            &self.state,
            server.to_string(),
            tool.to_string(),
            args,
            confirmed,
        )
        .await
    }

    /// 工具风险标签（ReadOnly / Write / Dangerous）。
    pub fn mcp_tool_risk_label(&self, tool: &str) -> String {
        commands::mcp_tool_risk_label(tool)
    }

    pub async fn mcp_status(&self) -> Result<Vec<serde_json::Value>, String> {
        commands::mcp_status(&self.state).await
    }

    pub fn mcp_server_info(&self) -> commands::McpServerInfoDto {
        commands::mcp_server_info(&self.state)
    }

    pub fn mcp_http_status(&self) -> crate::mcp_http::McpHttpStatus {
        commands::mcp_http_status(&self.state)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn mcp_http_apply(
        &self,
        enabled: bool,
        host: &str,
        port: u16,
        grant_level: &str,
        allow_local_fs: bool,
        allowed_tags: Vec<String>,
        allowed_hosts: Vec<String>,
        local_root: &str,
    ) -> Result<crate::mcp_http::McpHttpApplyResult, String> {
        commands::mcp_http_apply(
            &self.state,
            enabled,
            host.to_string(),
            port,
            grant_level.to_string(),
            allow_local_fs,
            allowed_tags,
            allowed_hosts,
            local_root.to_string(),
        )
        .await
    }

    pub async fn mcp_http_rotate_token(
        &self,
    ) -> Result<crate::mcp_http::McpHttpApplyResult, String> {
        commands::mcp_http_rotate_token(&self.state).await
    }

    pub fn mcp_http_reveal_token(&self, passphrase: Option<&str>) -> Result<String, String> {
        commands::mcp_http_reveal_token(&self.state, passphrase.map(str::to_string))
    }

    pub fn mcp_audit_tail(&self, limit: Option<usize>) -> Vec<String> {
        commands::mcp_audit_tail(&self.state, limit)
    }
}

impl Drop for AppService {
    fn drop(&mut self) {
        self.started.store(false, Ordering::SeqCst);
        if let Ok(mut tasks) = self.tasks.lock() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
    }
}

/// 初始化共享应用服务并返回 `Arc<AppService>`（不启动后台任务；需要时调用
/// [`AppService::start`] / [`AppService::start_with_handle`]）。
pub fn init_service(options: ServiceOptions) -> Result<Arc<AppService>, ServiceError> {
    Ok(Arc::new(AppService::new(options)?))
}

/// 初始化并立即用给定 tokio 句柄启动后台任务（原生桌面入口推荐入口）。
pub fn init_service_started(
    options: ServiceOptions,
    handle: &tokio::runtime::Handle,
) -> Result<Arc<AppService>, ServiceError> {
    let service = init_service(options)?;
    service.start_with_handle(handle)?;
    Ok(service)
}

fn default_shell() -> &'static str {
    if cfg!(windows) {
        "cmd.exe"
    } else {
        "/bin/sh"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "jsh-app-service-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_ssh_conn() -> NewConnection {
        NewConnection {
            name: "Demo SSH".into(),
            kind: 0,
            host: "127.0.0.1".into(),
            port: "2222".into(),
            username: "alice".into(),
            password: "s3cret".into(),
            auth_method: 1,
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn init_profiles_crud_settings_and_local_files_roundtrip() {
        let dir = temp_dir("crud");
        let service = Arc::new(
            AppService::new(ServiceOptions::new(&dir).with_memory_credentials())
                .expect("service init"),
        );

        // 初始化：默认 Local Shell profile + 内存凭证后端。
        let profiles = service.list_profiles();
        assert_eq!(profiles.len(), 1, "默认应插入一个 Local Shell profile");
        assert_eq!(profiles[0].protocol, "LOCAL");
        assert!(service.store().is_some());
        assert_eq!(service.vault_status().mode, "memory");
        assert_eq!(service.status().credential_mode, "memory");

        // create + get + list
        let created = service
            .create_profile(sample_ssh_conn())
            .expect("create profile");
        assert_eq!(created.name, "Demo SSH");
        assert_eq!(created.protocol, "SSH");
        assert_eq!(created.address, "127.0.0.1:2222");
        assert_eq!(created.username, "alice");
        assert_eq!(service.list_profiles().len(), 2);
        assert_eq!(
            service.get_profile(&created.id).expect("get").name,
            "Demo SSH"
        );
        assert!(service.get_profile("999999").is_err());
        assert!(service.get_profile("not-a-number").is_err());

        // update（密码留空保留原凭证）
        let mut upd = sample_ssh_conn();
        upd.name = "Demo SSH Updated".into();
        upd.host = "10.0.0.5".into();
        upd.port = "2200".into();
        upd.password = String::new();
        let updated = service
            .update_profile(&created.id, upd)
            .expect("update profile");
        assert_eq!(updated.id, created.id);
        assert_eq!(updated.name, "Demo SSH Updated");
        assert_eq!(updated.address, "10.0.0.5:2200");
        assert_eq!(updated.username, "alice");
        let stored = service
            .store()
            .unwrap()
            .credential(&jsh_core::CredentialRef::new(format!(
                "jokershell:profile:{}",
                created.id
            )))
            .expect("credential kept");
        assert_eq!(stored.username, "alice");

        // fav / group / mark used
        assert!(service.toggle_fav(&created.id).expect("toggle fav on"));
        assert!(!service.toggle_fav(&created.id).expect("toggle fav off"));
        let grouped = service
            .set_profile_group(&created.id, Some("ops"))
            .expect("set group");
        assert_eq!(grouped.group.as_deref(), Some("ops"));
        assert!(service.list_groups().contains(&"ops".to_string()));
        let used = service.mark_profile_used(&created.id).expect("mark used");
        assert!(used > 0);
        assert!(service.get_profile(&created.id).unwrap().recent);

        // duplicate + list_jump_candidates
        let dup = service
            .duplicate_profile(&created.id, Some("ops"))
            .expect("duplicate profile");
        assert_ne!(dup.id, created.id);
        assert_eq!(dup.group.as_deref(), Some("ops"));
        assert_eq!(service.list_profiles().len(), 3);
        assert_eq!(service.list_jump_candidates().len(), 2);

        // export / delete / import roundtrip
        let exported = service.export_profiles().expect("export profiles");
        assert!(exported.contains("Demo SSH Updated"));
        assert!(!exported.contains("s3cret"), "导出不得包含明文密码");
        service.delete_profile(&dup.id).expect("delete dup");
        assert!(service.get_profile(&dup.id).is_err());
        let imported = service
            .import_profiles(&exported, "merge")
            .expect("import profiles");
        assert!(imported >= 1, "应至少重新导入一条被删的连接");
        assert!(service
            .list_profiles()
            .iter()
            .any(|p| p.name == "Demo SSH Updated"));

        // settings roundtrip + reload hooks
        let mut settings = service.get_settings();
        settings.accent = "ocean".into();
        settings.ui_scale = 110;
        settings.ui_font_size = 14;
        settings.ui_density = "compact".into();
        settings.graphics.fps = 60;
        service
            .save_settings(settings.clone())
            .expect("save settings");
        let loaded = service.get_settings();
        assert_eq!(loaded.accent, "ocean");
        assert_eq!(loaded.ui_scale, 110);
        assert_eq!(loaded.ui_font_size, 14);
        assert_eq!(loaded.graphics.fps, 60);
        assert_eq!(loaded, settings);

        // workspace save / list / load
        service.save_workspace("default").expect("save workspace");
        service
            .save_workspace("second")
            .expect("save second workspace");
        let names = service.list_workspaces();
        assert_eq!(names, vec!["default".to_string(), "second".to_string()]);
        service.load_workspace("default").expect("load workspace");
        assert!(service.save_workspace("../escape").is_err());

        // local file operations
        let base = dir.join("local-files");
        service.local_mkdir(&base.to_string_lossy()).expect("mkdir");
        let file = base.join("hello.txt");
        service
            .write_local_file(&file.to_string_lossy(), "hello service")
            .await
            .expect("write local file");
        let content = service
            .read_local_file(&file.to_string_lossy())
            .expect("read local file");
        assert_eq!(content.content, "hello service");
        assert!(!content.binary);
        let entries = service
            .read_local_dir(&base.to_string_lossy())
            .expect("read local dir");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "hello.txt");
        assert!(!service.list_local_drives().expect("drives").is_empty());
        let info = service
            .local_path_info(&file.to_string_lossy())
            .expect("path info");
        assert!(info.exists && !info.is_dir && info.size > 0);

        let renamed = base.join("renamed.txt");
        service
            .local_rename(&file.to_string_lossy(), &renamed.to_string_lossy())
            .expect("rename");
        let copied = base.join("copied.txt");
        service
            .local_copy(&renamed.to_string_lossy(), &copied.to_string_lossy())
            .await
            .expect("local copy");
        assert_eq!(
            service
                .read_local_file(&copied.to_string_lossy())
                .unwrap()
                .content,
            "hello service"
        );
        let removed = service
            .local_remove(&base.to_string_lossy())
            .await
            .expect("remove dir");
        assert!(removed.files >= 2);
        assert!(!base.exists());

        service.shutdown();
        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_pty_session_streams_events_and_terminal_text() {
        let dir = temp_dir("pty");
        let service = Arc::new(
            AppService::new(ServiceOptions::new(&dir).with_memory_credentials())
                .expect("service init"),
        );
        service.start().expect("start background tasks");
        assert!(service.is_started());

        let mut events = service.subscribe_events();
        let local = service
            .list_profiles()
            .into_iter()
            .find(|p| p.protocol == "LOCAL" && p.serial.is_none())
            .expect("default local shell profile");

        service
            .connect(&local.id)
            .await
            .expect("connect local shell");

        // 等待会话创建并取得 sid。
        let mut sid: Option<String> = None;
        for _ in 0..300 {
            if let Some(s) = service.runtime().sessions_snapshot().first() {
                sid = Some(s.id.get().to_string());
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let sid = sid.expect("local session created");

        // 订阅的事件流应包含 SessionReady 与 TerminalOutput。
        let mut saw_ready = false;
        let mut saw_output = false;
        let event_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !(saw_ready && saw_output) && tokio::time::Instant::now() < event_deadline {
            match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
                Ok(Ok(Event::SessionReady { session_id, .. }))
                    if session_id.get().to_string() == sid =>
                {
                    saw_ready = true;
                }
                Ok(Ok(Event::TerminalOutput { session_id, .. }))
                    if session_id.get().to_string() == sid =>
                {
                    saw_output = true;
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
        assert!(saw_ready, "应经 EventBus 收到 SessionReady");

        // 输入命令并读取终端网格文本（DSR 自动应答 + pump_local 生效）。
        let marker = "JSH_SERVICE_PTY_OK";
        let cmd = if cfg!(windows) {
            format!("echo {marker}\r\n")
        } else {
            format!("echo {marker}\n")
        };
        service
            .terminal_input(&sid, &cmd)
            .await
            .expect("terminal input");
        // 再测一次原始字节写入口。
        service
            .terminal_input_bytes(&sid, cmd.as_bytes())
            .await
            .expect("terminal input bytes");

        let mut text = service.terminal_text(&sid).await.unwrap_or_default();
        let text_deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        while !text.contains(marker) && tokio::time::Instant::now() < text_deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            text = service.terminal_text(&sid).await.unwrap_or_default();
        }
        assert!(
            text.contains(marker),
            "终端网格文本应包含输入命令的回显，实际: {:?}",
            text
        );

        // 继续抽事件，确认 TerminalOutput 确实经事件总线到达。
        let output_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_output && tokio::time::Instant::now() < output_deadline {
            match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
                Ok(Ok(Event::TerminalOutput { session_id, .. }))
                    if session_id.get().to_string() == sid =>
                {
                    saw_output = true;
                }
                Ok(Ok(_)) | Err(_) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) => break,
            }
        }
        assert!(saw_output, "应经 EventBus 收到 TerminalOutput");

        // 尺寸调整不报错；活动会话切换可用。
        service.resize_terminal(&sid, 100, 30);
        service
            .set_active_session(Some(&sid))
            .await
            .expect("set active session");
        assert_eq!(
            service.active_session_id().map(|s| s.get().to_string()),
            Some(sid.clone())
        );
        let active_text = service.active_terminal_text().await;
        assert!(active_text.contains(marker));

        service.close_session(&sid).await.expect("close session");
        service.shutdown();
        assert!(!service.is_started());
        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gfx_hub_mpsc_sink_receives_frame_packet_from_service() {
        let dir = temp_dir("gfx");
        let service = AppService::new(ServiceOptions::new(&dir).with_memory_credentials())
            .expect("service init");
        let sid = "7";
        let (sub, mut rx) = service
            .subscribe_gfx_mpsc(sid, 4)
            .expect("subscribe gfx mpsc");
        assert!(service.gfx_hub().has_subscriber(jsh_core::SessionId(7)));
        let pixels = vec![9u8; 4 * 2 * 2];
        let sent = service.gfx_hub().send_frame(
            jsh_core::SessionId(7),
            (0, 0, 2, 2),
            (4, 4),
            8,
            &pixels,
            1,
            1234,
        );
        assert!(sent);
        let packet = rx.recv().await.expect("frame packet");
        assert_eq!(&packet[0..4], b"JGF1");
        assert_eq!(
            packet.len(),
            crate::gfx_hub::FRAME_HEADER_LEN + pixels.len()
        );
        assert_eq!(&packet[crate::gfx_hub::FRAME_HEADER_LEN..], &pixels[..]);
        service.unsubscribe_gfx(sid, sub).expect("unsubscribe gfx");
        assert!(!service.gfx_hub().has_subscriber(jsh_core::SessionId(7)));
        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn frame_updated_event_bus_bridges_to_jgf1_gfx_subscribers() {
        let dir = temp_dir("gfx-bridge");
        let service = Arc::new(
            AppService::new(ServiceOptions::new(&dir).with_memory_credentials())
                .expect("service init"),
        );
        service.start().expect("start background tasks");
        assert!(service.is_started());

        let (sub, mut rx) = service
            .subscribe_gfx_mpsc("77", 8)
            .expect("subscribe gfx mpsc");
        assert!(service.gfx_hub().has_subscriber(jsh_core::SessionId(77)));

        // 1) 整帧 FrameUpdated → 首个 JGF1 包 seq=0 + FLAG_FULL_REFRESH。
        let full = vec![9u8; 4 * 2 * 4];
        service.publish_event(Event::FrameUpdated {
            session_id: jsh_core::SessionId(77),
            left: 0,
            top: 0,
            width: 4,
            height: 2,
            stride: 16,
            fb_width: 4,
            fb_height: 2,
            rgba: full.clone(),
            at_ms: 0x1234_5678,
        });
        let packet = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("bridge must forward FrameUpdated")
            .expect("packet");
        fn u16_at(buf: &[u8], o: usize) -> u16 {
            u16::from_le_bytes([buf[o], buf[o + 1]])
        }
        fn u32_at(buf: &[u8], o: usize) -> u32 {
            u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]])
        }
        assert_eq!(packet.len(), crate::gfx_hub::FRAME_HEADER_LEN + full.len());
        assert_eq!(&packet[0..4], b"JGF1");
        assert_eq!(u16_at(&packet, 4), crate::gfx_hub::FRAME_VERSION);
        assert_eq!(u32_at(&packet, 8), 77);
        assert_eq!(u32_at(&packet, 12), 0, "GfxHub seq starts at 0");
        assert_eq!(u16_at(&packet, 16), 0);
        assert_eq!(u16_at(&packet, 18), 0);
        assert_eq!(u16_at(&packet, 20), 4);
        assert_eq!(u16_at(&packet, 22), 2);
        assert_eq!(u16_at(&packet, 24), 4);
        assert_eq!(u16_at(&packet, 26), 2);
        assert_eq!(u32_at(&packet, 28), 16);
        assert_eq!(u16_at(&packet, 34), crate::gfx_hub::FLAG_FULL_REFRESH);
        assert_eq!(u32_at(&packet, 36), 0x1234_5678);
        assert_eq!(&packet[crate::gfx_hub::FRAME_HEADER_LEN..], &full[..]);

        // 2) 局部矩形 → seq 递增且 flags=0。
        let partial = vec![7u8; 2 * 1 * 4];
        service.publish_event(Event::FrameUpdated {
            session_id: jsh_core::SessionId(77),
            left: 1,
            top: 1,
            width: 2,
            height: 1,
            stride: 8,
            fb_width: 4,
            fb_height: 2,
            rgba: partial.clone(),
            at_ms: 99,
        });
        let packet = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("partial frame")
            .expect("packet");
        assert_eq!(u32_at(&packet, 12), 1);
        assert_eq!(u16_at(&packet, 16), 1);
        assert_eq!(u16_at(&packet, 18), 1);
        assert_eq!(u16_at(&packet, 34), 0);
        assert_eq!(&packet[crate::gfx_hub::FRAME_HEADER_LEN..], &partial[..]);

        // 3) 无订阅者的会话帧不会阻塞/影响已订阅会话；且不会留下订阅条目。
        service.publish_event(Event::FrameUpdated {
            session_id: jsh_core::SessionId(88),
            left: 0,
            top: 0,
            width: 4,
            height: 2,
            stride: 16,
            fb_width: 4,
            fb_height: 2,
            rgba: vec![1u8; 4 * 2 * 4],
            at_ms: 0,
        });
        assert!(!service.gfx_hub().has_subscriber(jsh_core::SessionId(88)));
        let next = vec![3u8; 4 * 2 * 4];
        service.publish_event(Event::FrameUpdated {
            session_id: jsh_core::SessionId(77),
            left: 0,
            top: 0,
            width: 4,
            height: 2,
            stride: 16,
            fb_width: 4,
            fb_height: 2,
            rgba: next.clone(),
            at_ms: 0,
        });
        let packet = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("frame after unsubscribed session")
            .expect("packet");
        assert_eq!(
            u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]),
            2
        );
        assert_eq!(&packet[crate::gfx_hub::FRAME_HEADER_LEN..], &next[..]);

        // 4) 注销后不再收到包（无订阅者时不编码/不发送）。
        service.unsubscribe_gfx("77", sub).expect("unsubscribe gfx");
        assert!(!service.gfx_hub().has_subscriber(jsh_core::SessionId(77)));
        service.publish_event(Event::FrameUpdated {
            session_id: jsh_core::SessionId(77),
            left: 0,
            top: 0,
            width: 4,
            height: 2,
            stride: 16,
            fb_width: 4,
            fb_height: 2,
            rgba: vec![5u8; 4 * 2 * 4],
            at_ms: 0,
        });
        let after = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await;
        assert!(
            matches!(after, Err(_) | Ok(None)),
            "unsubscribed session must not receive packets: {after:?}"
        );

        service.shutdown();
        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn vault_backend_initializes_locks_unlocks_and_keeps_credentials() {
        let dir = temp_dir("vault");
        let options = ServiceOptions {
            credential_backend: CredentialsBackend::Vault,
            ..ServiceOptions::new(&dir)
        };
        let service = AppService::new(options).expect("init vault service");
        assert_eq!(service.credential_mode(), "vault");
        let status = service.vault_status();
        assert_eq!(status.mode, "vault");
        assert!(!status.initialized);

        service
            .vault_initialize("test-passphrase")
            .expect("initialize vault");
        let status = service.vault_status();
        assert!(status.initialized);
        assert!(status.unlocked);
        assert!(dir.join("vault.key").exists());

        let created = service
            .create_profile(sample_ssh_conn())
            .expect("create profile in vault");
        let credential_ref =
            jsh_core::CredentialRef::new(format!("jokershell:profile:{}", created.id));
        {
            use jsh_core::CredentialStore;
            let cred = service
                .vault()
                .expect("vault")
                .get(&credential_ref)
                .expect("credential stored in vault");
            assert_eq!(cred.username, "alice");
            assert_eq!(cred.secret, jsh_core::Secret::Password("s3cret".into()));
        }

        service.vault_lock().expect("lock vault");
        assert!(!service.vault_status().unlocked);
        assert!(
            !dir.join("vault.key").exists(),
            "锁定必须删除本地自动解锁 vault.key"
        );
        assert!(service.vault_unlock("wrong-passphrase").is_err());
        service
            .vault_unlock("test-passphrase")
            .expect("unlock vault");
        assert!(service.vault_status().unlocked);
        assert!(
            dir.join("vault.key").exists(),
            "允许自动解锁时显式解锁会重新保存 vault.key"
        );
        {
            use jsh_core::CredentialStore;
            let cred = service
                .vault()
                .expect("vault")
                .get(&credential_ref)
                .expect("credential readable after unlock");
            assert_eq!(cred.username, "alice");
        }
        service
            .vault_change_passphrase("test-passphrase", "next-passphrase")
            .expect("change passphrase");
        assert!(service.vault_unlock("test-passphrase").is_err());
        service
            .vault_unlock("next-passphrase")
            .expect("unlock with new passphrase");

        // 忘记/重置（默认 delete_profiles=false）：清除存储凭据与主口令，但保留连接记录。
        let before_profiles = service.list_profiles().len();
        assert!(before_profiles >= 1);
        service.vault_reset(false).expect("reset vault keep profiles");
        assert!(!service.vault_status().initialized);
        assert!(!service.vault_status().unlocked);
        assert!(
            !dir.join("vault.key").exists(),
            "重置必须删除本地自动解锁 vault.key"
        );
        assert_eq!(
            service.list_profiles().len(),
            before_profiles,
            "默认重置不得删除连接记录"
        );
        service
            .vault_initialize("reset-passphrase-1")
            .expect("re-init after reset");
        {
            use jsh_core::CredentialStore;
            assert!(
                service.vault().expect("vault").get(&credential_ref).is_err(),
                "旧账户密码应已清除"
            );
        }

        // 勾选删除记录（delete_profiles=true）：同时清空连接记录。
        service
            .vault_reset(true)
            .expect("reset vault and delete profiles");
        assert!(!service.vault_status().initialized);
        assert!(
            service.list_profiles().is_empty(),
            "勾选删除记录时应清空连接记录"
        );

        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_vault_auto_unlock_never_creates_or_keeps_vault_key() {
        let dir = temp_dir("vault-no-auto");
        let key_path = dir.join("vault.key");
        std::fs::write(&key_path, b"stale-key").unwrap();
        let options = ServiceOptions {
            credential_backend: CredentialsBackend::Vault,
            no_vault_auto_unlock: true,
            ..ServiceOptions::new(&dir)
        };
        let service = AppService::new(options).expect("init no-auto vault");
        assert!(service.state().no_vault_auto_unlock);
        assert!(!key_path.exists(), "启动时禁用自动解锁必须清除历史 vault.key");

        service
            .vault_initialize("test-passphrase")
            .expect("initialize vault");
        assert!(!key_path.exists(), "初始化不得写入 vault.key");
        service
            .vault_unlock("test-passphrase")
            .expect("unlock vault");
        assert!(!key_path.exists(), "解锁不得写回 vault.key");
        service
            .vault_change_passphrase("test-passphrase", "next-passphrase")
            .expect("change passphrase");
        assert!(!key_path.exists(), "改口令不得写回 vault.key");

        std::fs::write(&key_path, b"stale-key").unwrap();
        service.vault_lock().expect("lock vault");
        assert!(!key_path.exists(), "锁定必须删除 vault.key");
        service
            .vault_unlock("next-passphrase")
            .expect("unlock with new passphrase");
        assert!(!key_path.exists(), "解锁不得写回 vault.key");

        std::fs::write(&key_path, b"stale-key").unwrap();
        service.vault_reset(false).expect("reset vault");
        assert!(!key_path.exists(), "重置必须删除 vault.key");
        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn service_normalizes_dirs_to_absolute_and_secures_permissions() {
        let dir = temp_dir("secure-dirs");
        let audit = temp_dir("secure-audit");
        let service = AppService::new(ServiceOptions {
            audit_dir: Some(audit.clone()),
            ..ServiceOptions::new(&dir).with_memory_credentials()
        })
        .expect("init service");
        assert!(service.data_dir().is_absolute());
        assert!(service.state().data_dir.is_absolute());
        assert_eq!(service.options().data_dir, service.state().data_dir);
        assert!(service.state().audit.dir().is_absolute());
        assert_eq!(
            service.options().audit_dir.as_deref(),
            Some(service.state().audit.dir())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let data_mode = std::fs::metadata(service.data_dir())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let audit_mode = std::fs::metadata(service.state().audit.dir())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(data_mode, 0o700, "数据目录权限应为 0700");
            assert_eq!(audit_mode, 0o700, "审计目录权限应为 0700");
        }
        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&audit);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn headless_mcp_options_do_not_migrate_or_bind_http() {
        let dir = temp_dir("headless");
        let opts = ServiceOptions::headless_mcp(&dir);
        assert!(!opts.migrate_legacy_app_data);
        assert!(!opts.run_legacy_migrations);
        assert!(!opts.start_mcp_http);
        assert!(!opts.init_logging);
        assert!(!opts.respond_to_dsr);
        assert!(!opts.ensure_default_local_profile);
        let service = AppService::new(opts.with_memory_credentials()).expect("headless init");
        assert!(
            service.list_profiles().is_empty(),
            "headless 不自动补建默认连接"
        );
        assert!(!service.is_started());
        drop(service);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_legacy_dir_migration_backs_up_database_consistently() {
        use jsh_store::{ProfileRepository, SqliteStore};
        let root = temp_dir("explicit-migrate");
        let source = root.join("legacy");
        let target = root.join("new");
        std::fs::create_dir_all(&source).unwrap();
        {
            let sqlite = SqliteStore::open(source.join("jokershell.db")).unwrap();
            let p =
                jsh_core::ConnectionProfile::new("Legacy", jsh_core::Protocol::Ssh, "10.0.0.9", 22);
            sqlite.upsert(&p).unwrap();
        }
        std::fs::write(
            source.join("known_hosts"),
            "legacy.example ssh-ed25519 AAAA\n",
        )
        .unwrap();

        let opts = ServiceOptions {
            migrate_legacy_app_data: true,
            legacy_data_dir: Some(source.clone()),
            ..ServiceOptions::new(&target).with_memory_credentials()
        };
        let service = AppService::new(opts).expect("migrate + init service");
        assert!(service.list_profiles().iter().any(|p| p.name == "Legacy"));
        assert!(target.join("known_hosts").is_file());
        assert!(target
            .join(crate::data_migration::MIGRATION_MARKER_FILE)
            .is_file());
        drop(service);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_legacy_dir_migration_aborts_on_existing_target_related_files() {
        use jsh_store::{ProfileRepository, SqliteStore};
        let root = temp_dir("explicit-migrate-conflict");
        let source = root.join("legacy");
        let target = root.join("new");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(target.join("logs")).unwrap();
        {
            let sqlite = SqliteStore::open(source.join("jokershell.db")).unwrap();
            let p =
                jsh_core::ConnectionProfile::new("Legacy", jsh_core::Protocol::Ssh, "10.0.0.9", 22);
            sqlite.upsert(&p).unwrap();
        }
        let source_db_hash = std::fs::read(source.join("jokershell.db")).unwrap();
        // 目标无 DB，但已有旧密钥/主机/布局与日志；不得跳过它们后混入旧 DB。
        std::fs::write(target.join("vault.key"), b"old-vault").unwrap();
        std::fs::write(target.join("known_hosts"), b"old-hosts").unwrap();
        std::fs::write(target.join("layout.json"), b"{\"old\":1}").unwrap();
        std::fs::write(target.join("logs").join("keep.log"), b"old-log").unwrap();

        let opts = ServiceOptions {
            migrate_legacy_app_data: true,
            legacy_data_dir: Some(source.clone()),
            ..ServiceOptions::new(&target).with_memory_credentials()
        };
        let err = match AppService::new(opts) {
            Ok(_) => panic!("目标存在关联冲突时必须中止迁移"),
            Err(e) => e,
        };
        assert!(
            matches!(err, ServiceError::Config(ref m) if m.contains("冲突")),
            "{err}"
        );
        assert_eq!(
            std::fs::read(target.join("vault.key")).unwrap(),
            b"old-vault"
        );
        assert_eq!(
            std::fs::read(target.join("known_hosts")).unwrap(),
            b"old-hosts"
        );
        assert_eq!(
            std::fs::read(target.join("layout.json")).unwrap(),
            b"{\"old\":1}"
        );
        assert_eq!(
            std::fs::read(target.join("logs").join("keep.log")).unwrap(),
            b"old-log"
        );
        assert!(!target.join("jokershell.db").exists());
        assert!(!target
            .join(crate::data_migration::MIGRATION_MARKER_FILE)
            .exists());
        assert_eq!(
            std::fs::read(source.join("jokershell.db")).unwrap(),
            source_db_hash
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
