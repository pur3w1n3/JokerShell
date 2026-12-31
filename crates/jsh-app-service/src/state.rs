//! 应用共享状态：Tauri 命令层与事件泵共用的句柄。

use std::sync::{Arc, Mutex};

use jsh_core::SessionId;
use jsh_protocol::bus::EventBus;
use jsh_store::AppStore;

use crate::audit::AuditLogger;
use crate::runtime::AppRuntime;

#[derive(Clone)]
pub struct AppState {
    pub bus: Arc<EventBus>,
    /// 运行时句柄（供命令层扩展使用）。
    #[allow(dead_code)]
    pub runtime: Arc<AppRuntime>,
    pub store: Option<Arc<AppStore>>,
    /// 主口令保险库句柄（仅 keyring 不可用时启用；供设置页初始化/解锁/改口令）。
    pub vault: Option<Arc<jsh_store::Vault>>,
    /// 程序数据目录（exe 同级的 `data/`）：本地自动解锁密钥 `vault.key` 等文件的落点。
    pub data_dir: std::path::PathBuf,
    /// 禁用 `vault.key` 持久化/自动解锁（选项或 `JSH_VAULT_NO_AUTOUNLOCK` 环境变量）。
    pub no_vault_auto_unlock: bool,
    /// 当前活动会话（AI 上下文等按此路由）。
    pub active_sid: Arc<Mutex<Option<SessionId>>>,
    /// 全局审计日志（传输 / 命令行）。
    pub audit: Arc<AuditLogger>,
    /// FTP/FTPS 会话表（sid → 会话句柄）。独立于 SSH EventBus 会话。
    pub ftp_sessions: crate::ftp::FtpSessions,
    /// SMB 会话表（sid → 会话句柄）。独立于 SSH EventBus 会话。
    pub smb_sessions: crate::smb::SmbSessions,
    /// 图形帧二进制通道枢纽（前端 gfx_subscribe 注册，事件桥推送）。
    pub gfx_hub: Arc<crate::gfx_hub::GfxHub>,
    /// 已知主机密钥仓储（与 SSH 校验器共享同一实例：导入后立即生效）。
    pub known_hosts: Arc<jsh_store::KnownHostsStore>,
    /// 统一传输中心（所有协议共用；与 AppRuntime 内的是同一个实例）。
    pub transfers: Arc<crate::transfers::TransferRegistry>,
    /// 内置 MCP HTTP 服务端管理器（复用本 GUI 进程状态，支持热启停与实时改配）。
    pub mcp_http: Arc<crate::mcp_http::McpHttpManager>,
}
