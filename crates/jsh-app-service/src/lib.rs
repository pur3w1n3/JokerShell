//! JokerShell 共享应用服务层（无 Tauri / Slint 依赖）。
//!
//! 本 crate 承载 JokerShell 的全部业务核心：运行时（SSH/RDP/VNC/Telnet/FTP/SMB/串口/本地 PTY）、
//! SQLite 配置与保险库、审计日志、统一传输中心、AI Agent、MCP（stdio 服务端 + HTTP 服务端 + 客户端）、
//! 文件预览与本地/远端文件操作。
//!
//! - 原生桌面入口（Slint 等）直接依赖本 crate，通过 [`AppService`] 初始化并调用强类型方法；
//! - 现有 Tauri 入口（`app/`）仍保留自己的命令层，后续可逐步切换到本 crate；
//! - 会话事件统一经 `jsh_protocol::EventBus`（`jsh_protocol::Event`）广播，界面层用
//!   [`AppService::subscribe_events`] 订阅，不依赖任何 UI 框架。
//!
//! 模块划分与原 `app/src` 一一对应，便于对照与后续去重。

pub mod ai_agent;
pub mod audit;
pub mod clipboard_files;
pub mod commands;
mod container_fs;
pub mod data_migration;
pub mod ftp;
pub mod gfx_hub;
pub mod host_targets;
pub mod logging;
pub mod mcp_caps;
pub mod mcp_grants;
pub mod mcp_http;
pub mod mcp_server;
pub mod metrics;
pub mod migrations;
pub mod preview;
pub mod runtime;
pub mod server_mod;
pub mod service;
pub mod settings;
pub mod smb;
pub mod state;
pub mod transfers;

pub use data_migration::{
    execute_data_migration, legacy_data_dirs, legacy_data_dirs_from, plan_data_migration,
    plan_data_migration_with_options, DataMigrationOptions, MigrationConflict,
    MigrationConflictPolicy, MigrationError, MigrationItem, MigrationItemRecord, MigrationMarker,
    MigrationPlan, MigrationReport, MIGRATION_LOCK_FILE, MIGRATION_MARKER_FILE,
};
pub use migrations::{
    copy_legacy_files, copy_legacy_files_report, migrate_credential_refs,
    migrate_keyring_credentials_to_vault, migrate_legacy_credential_refs,
    migrate_plaintext_proxy_passwords, migrate_vault_credentials_to_keyring,
    CredentialMigrationOutcome,
};

pub use service::{
    init_service, init_service_started, AppService, CredentialsBackend, ServiceError,
    ServiceOptions, ServiceStatus,
};

pub use commands::{
    AgentIdentityDto, DetachedSessionInfo, FileContentDto, GfxSpecDto, JumpCandidateDto,
    JumpHostInput, KnownHostsConflictDto, KnownHostsImportDto, LocalPathInfoDto, LocalRemoveReport,
    NewConnection, PrivateKeyInput, ProfileDto, ProfileProxyDto, ProxyInput, SerialConfigJson,
    TestConnectionInput, TestConnectionResult, VaultStatusDto,
};
pub use gfx_hub::{encode_frame_packet, FrameSink, GfxHub, GfxSubscription, MpscFrameSink};
pub use host_targets::{
    HostContainer, HostContainerAction, HostContainerKind, HostMux, HostShell, HostTargets,
};
pub use jsh_mcp::{access::McpResourceScope, ToolRisk};
pub use mcp_grants::McpGrants;
pub use preview::FileInspectDto;
pub use runtime::{AppRuntime, McpToolCallOutcome};
pub use settings::{
    cleanup_orphan_settings_secrets, migrate_legacy_settings_secrets, AiSettings, AppSettings,
    CleanupSettings, GraphicsSettings, LoggingSettings, McpHttpSettings, McpServerConfig,
    SettingsCredentialStatus, SettingsLoadReport, TerminalSettings, LOCKED_SECRET_PLACEHOLDER,
};
pub use state::AppState;
pub use transfers::{
    safe_local_entry_name, TransferIssueDto, TransferRecord, TransferRegistry,
    TreeTransferReportDto,
};
