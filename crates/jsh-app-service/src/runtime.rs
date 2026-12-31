//! 应用核心运行时（L3 编排）：消费 jsh-protocol 的 Command，驱动 SSH/Telnet/VNC/RDP/本地后端，
//! 把输出通过 Event 发布给 UI。UI 与 Core 之间唯一通道是 EventBus（见 docs 02 §4）。
//!
//! 设计要点：
//! - `EventBus::recv_command` 单消费者，由本运行时的 select! 循环独占。
//! - SSH 会话：多凭证认证（主凭证 → 附加私钥 → agent → 密码 → keyboard-interactive）。
//! - Telnet：NVT 协商 + 空闲保活；VNC/RDP：图形帧经 FrameUpdated 事件转发给前端。
//! - 每个会话一个 `TerminalGrid`（纯数据）。活动会话的网格文本经 `TerminalOutput`
//!   事件推给前端；cwd / OSC133 命令块也作为事件发布。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use jsh_core::{
    Credential, CredentialRef, FileSystem, LayoutNode, ProfileId, Protocol, Secret, SessionEvent,
    SessionId, SessionState, Tab, TabId, TabKind,
};
use jsh_protocol::bus::EventBus;
use jsh_protocol::{Command, Event, Request};
use jsh_pty::{PtySession, TerminalGrid};
use jsh_serial::{SerialConfig, SerialSession, SerialWriter};
use jsh_session::SessionManager;
use jsh_sftp::fs::SftpFileSystem;
use jsh_sftp::{TransferProgress, TransferQueue};
use jsh_ssh::{SshSession, SshWriteHandle};
use jsh_store::{AppStore, KnownHostsStore};
use jsh_telnet::{TelnetSession, TelnetWriter};
use jsh_vnc::{VncClient, VncCredentials, VncTlsPolicy, VncWriter};
use std::collections::HashMap;
use tokio::sync::{mpsc, Mutex};
use tracing::{info, warn};

use crate::container_fs::{ContainerBinding, ContainerFs};
use crate::settings::{AiSettings, McpServerConfig};
use crate::transfers::{TransferRecord, TransferRegistry};
use jsh_mcp::{AuditEntry, AuditLog, AuthDecision, ToolDescriptor, ToolPolicy};

/// RDP 延迟诊断开关（与 jsh-rdp 内部读取的 JSH_RDP_LATENCY 一致）。
fn rdp_latency_diag() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("JSH_RDP_LATENCY").is_some())
}

/// Unix 毫秒时间戳（与前端 Date.now() 同一系统时钟）。
fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 内置提示词预设：把预设 ID 映射为专业、精炼的系统指令。
fn preset_system_prompt(preset: &str) -> &'static str {
    match preset.trim() {
        "ops" => "你是一名资深 Linux/Windows 运维与网络排障专家。优先用只读工具查看终端输出、日志与系统状态，再给出根因分析与可复制的排查命令；涉及重启、删除、修改配置等写操作前务必说明影响并等待用户审批。",
        "security" => "你是一名安全审计与合规检查专家。重点关注最小权限、开放端口、异常进程、认证配置与日志审计，绝不输出破坏性命令或敏感凭证，给出清晰的加固建议。",
        "script" => "你是一名 Shell / PowerShell / Python 自动化脚本专家。给出健壮、幂等、带错误处理与注释的脚本，并明确标注适用系统与运行前提。",
        "windows" => "你是一名 Windows Server / RDP / SMB / WMI / PowerShell 排障专家。优先使用标准 PowerShell / WMI 命令诊断服务、事件日志、共享权限与网络问题。",
        "concise" => "回答务必极简直接：先给可执行命令或结论，再附一两句关键说明，避免冗长铺垫。",
        _ => "",
    }
}

/// 图形会话规格（来自设置）：RDP 桌面尺寸 + 帧率上限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GfxSessionSpec {
    pub width: u16,
    pub height: u16,
    pub fps: u32,
}

impl Default for GfxSessionSpec {
    fn default() -> Self {
        Self {
            width: 1600,
            height: 900,
            fps: 30,
        }
    }
}

impl GfxSessionSpec {
    fn from_settings(
        settings: &crate::settings::GraphicsSettings,
        viewport: Option<(u16, u16)>,
    ) -> Self {
        let (width, height) = settings.resolve(viewport);
        Self {
            width,
            height,
            fps: settings.fps_limit(),
        }
    }

    /// 连接级覆盖：RDP profile 的 `rdp_resolution` / `rdp_fps` 优先，
    /// 空值或非 RDP 协议回退全局设置。`window` 档仍用前端上报的视口尺寸。
    fn from_profile(
        settings: &crate::settings::GraphicsSettings,
        viewport: Option<(u16, u16)>,
        profile: Option<&jsh_core::ConnectionProfile>,
    ) -> Self {
        let profile = profile.filter(|p| p.protocol == jsh_core::Protocol::Rdp);
        let mut effective = settings.clone();
        if let Some(res) = profile.and_then(jsh_core::rdp_resolution_override) {
            effective.resolution = res;
        }
        if let Some(fps) = profile.and_then(jsh_core::rdp_fps_override) {
            effective.fps = fps;
        }
        Self::from_settings(&effective, viewport)
    }
}

/// RDP 输入丢弃计数：鼠标移动可丢（下一次移动会覆盖坐标），键盘/按钮不可丢。
static RDP_INPUT_DROPPED_MOVES: AtomicU64 = AtomicU64::new(0);
static RDP_INPUT_DROPPED_OTHER: AtomicU64 = AtomicU64::new(0);

/// 记录一次 RDP 输入丢弃；每 50 次汇总一条日志，避免拥塞时刷屏。
fn note_rdp_input_drop(is_move: bool) {
    let n = if is_move {
        RDP_INPUT_DROPPED_MOVES.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        RDP_INPUT_DROPPED_OTHER.fetch_add(1, Ordering::Relaxed) + 1
    };
    if n % 50 == 1 {
        tracing::warn!(
            "RDP 输入丢弃累计：鼠标移动 {}，其它 {}",
            RDP_INPUT_DROPPED_MOVES.load(Ordering::Relaxed),
            RDP_INPUT_DROPPED_OTHER.load(Ordering::Relaxed)
        );
    }
}

/// InputEvent → RDP 输入；诊断开启时键鼠事件带上入队时间戳，
/// 会话循环消费时即可算出「Tauri 命令 → 会话处理」的排队耗时。
fn rdp_input_from_event(event: jsh_core::InputEvent) -> jsh_rdp::client::RdpInput {
    use jsh_rdp::client::RdpInput;
    match event {
        jsh_core::InputEvent::Clipboard(text) => RdpInput::Clipboard(text),
        // 文件清单必须走专用变体：包成普通输入后 map_input_event 不识别。
        jsh_core::InputEvent::ClipboardFiles(paths) => RdpInput::ClipboardFiles(paths),
        other if rdp_latency_diag() => RdpInput::InputAt {
            event: other,
            at: std::time::Instant::now(),
        },
        other => RdpInput::Input(other),
    }
}

/// MCP 工具调用结果（Tauri 命令返回值）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolCallOutcome {
    pub server: String,
    pub tool: String,
    pub decision: String,
    pub output: String,
}

/// 一个已连接 MCP 服务器上的工具（含 JSON Schema，供 AI 工具声明）。
#[derive(Debug, Clone)]
pub struct McpToolEntry {
    pub server: String,
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub risk: jsh_mcp::ToolRisk,
}

/// 审计用的参数摘要：只含键名与字节数，绝不含参数值或文件内容。
fn audit_args_summary(args: &serde_json::Value) -> String {
    let mut keys: Vec<&str> = args
        .as_object()
        .map(|o| o.keys().map(String::as_str).collect())
        .unwrap_or_default();
    keys.sort_unstable();
    format!("args {}B keys=[{}]", args.to_string().len(), keys.join(","))
}

/// MCP 服务器注册表：id -> 已连接实例（基于 rmcp stdio 客户端）。
/// 同时持有 ToolPolicy + 审计日志：所有工具调用都经授权决策，写/危险工具
/// 必须先在 UI 中由用户确认（确认后 grant），否则直接拒绝。
pub struct McpRegistry {
    conns: Mutex<HashMap<String, Arc<jsh_mcp::client::McpConnection>>>,
    policy: std::sync::Mutex<ToolPolicy>,
    audit: std::sync::Mutex<AuditLog>,
    /// 每个服务器的资源访问范围（来自设置里的 `scope`）。None = 无额外限制。
    scopes: std::sync::Mutex<HashMap<String, Option<jsh_mcp::access::McpResourceScope>>>,
}

impl Default for McpRegistry {
    fn default() -> Self {
        Self {
            conns: Mutex::new(HashMap::new()),
            policy: std::sync::Mutex::new(ToolPolicy::new()),
            audit: std::sync::Mutex::new(AuditLog::new()),
            scopes: std::sync::Mutex::new(HashMap::new()),
        }
    }
}

impl McpRegistry {
    pub async fn connect(&self, id: &str, cfg: &McpServerConfig) -> jsh_core::Result<String> {
        if self.conns.lock().await.contains_key(id) {
            return Err(jsh_core::DomainError::user("该 MCP 服务器已连接"));
        }
        let conn = jsh_mcp::client::McpConnection::connect(
            &cfg.command,
            &cfg.args,
            &cfg.env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
        .await?;
        let info = conn.server_info.clone();
        {
            let mut guard = self.conns.lock().await;
            if guard.contains_key(id) {
                drop(guard);
                let _ = conn.shutdown().await;
                return Err(jsh_core::DomainError::user("该 MCP 服务器已连接"));
            }
            guard.insert(id.to_string(), Arc::new(conn));
        }
        // 资源范围随连接一并登记；重连（先 disconnect）时自动刷新为最新设置。
        self.scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), cfg.scope.clone());
        Ok(info)
    }

    pub async fn disconnect(&self, id: &str) -> jsh_core::Result<()> {
        // RunningService::cancel 消费所有权：从 Arc 中解出再关闭；
        // 若仍有其他引用（如正在进行的调用），仅从注册表移除，子进程随最后一个引用释放终止。
        self.scopes.lock().unwrap().remove(id);
        if let Some(conn) = self.conns.lock().await.remove(id) {
            match Arc::try_unwrap(conn) {
                Ok(conn) => conn.shutdown().await.map_err(|e| {
                    jsh_core::DomainError::protocol("mcp", format!("关闭 MCP 失败: {e}"))
                })?,
                Err(arc) => {
                    tracing::warn!("MCP 连接仍被引用，延迟到引用释放后关闭");
                    drop(arc);
                }
            }
        }
        Ok(())
    }

    pub async fn list_tools(&self, id: &str) -> jsh_core::Result<Vec<jsh_mcp::client::ToolInfo>> {
        let conn = self
            .conns
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| jsh_core::DomainError::user("MCP 服务器未连接"))?;
        conn.list_tools().await
    }

    /// 供 AI 调用：按 id 取连接。
    #[allow(dead_code)]
    pub async fn get(&self, id: &str) -> Option<Arc<jsh_mcp::client::McpConnection>> {
        self.conns.lock().await.get(id).cloned()
    }

    pub async fn status(&self) -> Vec<(String, Option<String>)> {
        self.conns
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.server_info.clone())))
            .collect()
    }

    /// 查询某服务器上的工具授权决策（UI 据此决定是否需要弹原生确认框）。
    /// 授权按 (server, tool) 隔离，防止同名工具跨服务器越权。
    pub fn decision(&self, server: &str, tool: &str) -> AuthDecision {
        self.decision_for_risk(server, tool, jsh_mcp::infer_tool_risk(tool))
    }

    /// 使用调用方已确定的风险级别（如工具目录条目携带的 risk）做授权决策，
    /// 避免在授权路径上重复推断导致前后不一致。
    pub fn decision_for_risk(
        &self,
        server: &str,
        tool: &str,
        risk: jsh_mcp::ToolRisk,
    ) -> AuthDecision {
        let descriptor = ToolDescriptor {
            name: tool.to_string(),
            description: String::new(),
            risk,
        };
        self.policy.lock().unwrap().decide_for(server, &descriptor)
    }

    /// 用户确认后放行某服务器上的某工具（仅当前进程有效，不持久化）。
    pub fn grant_tool(&self, server: &str, tool: &str) {
        self.policy.lock().unwrap().grant_for(server, tool);
    }

    /// 额外的资源范围闸门（与 ToolPolicy 独立）：来自该服务器设置里的 `scope`。
    /// 未配置 scope 时返回 true（不额外限制）；配置后主机/工具/风险上限全部满足才放行。
    pub fn scope_permits(
        &self,
        server: &str,
        host: &str,
        tool: &str,
        risk: jsh_mcp::ToolRisk,
    ) -> bool {
        let scopes = self.scopes.lock().unwrap();
        let Some(Some(scope)) = scopes.get(server) else {
            return true;
        };
        scope.permits(
            host,
            &ToolDescriptor {
                name: tool.to_string(),
                description: String::new(),
                risk,
            },
        )
    }

    /// 调用工具：未授权直接拒绝（不执行），授权后执行并写审计记录。
    pub async fn call_tool(
        &self,
        id: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> jsh_core::Result<McpToolCallOutcome> {
        self.call_tool_with(id, tool, args, false, "mcp").await
    }

    /// 调用工具，`user_confirmed=true` 表示写/危险工具已由用户显式确认
    /// （AI 自动工具调用在 UI 确认后走此入口；只读工具不受影响）。
    pub async fn call_tool_authorized(
        &self,
        id: &str,
        tool: &str,
        args: serde_json::Value,
        user_confirmed: bool,
    ) -> jsh_core::Result<McpToolCallOutcome> {
        self.call_tool_with(id, tool, args, user_confirmed, "ai-auto")
            .await
    }

    /// 用户手动调用工具（设置页/MCP 面板）：审计来源记为 `mcp-manual`，
    /// 与 AI 自动调用的 `ai-auto` 区分。
    pub async fn call_tool_manual(
        &self,
        id: &str,
        tool: &str,
        args: serde_json::Value,
        user_confirmed: bool,
    ) -> jsh_core::Result<McpToolCallOutcome> {
        self.call_tool_with(id, tool, args, user_confirmed, "mcp-manual")
            .await
    }

    /// 记录未执行的手动 MCP 调用（scope 拒绝 / 等待确认），审计来源统一为 `mcp-manual`。
    pub fn record_manual_denial(
        &self,
        server: &str,
        tool: &str,
        decision: AuthDecision,
        reason: &str,
    ) {
        let summary = format!("mcp-manual on {server}: {reason}");
        self.audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(tool, decision, &summary);
    }

    async fn call_tool_with(
        &self,
        id: &str,
        tool: &str,
        args: serde_json::Value,
        user_confirmed: bool,
        source: &str,
    ) -> jsh_core::Result<McpToolCallOutcome> {
        let conn = self
            .conns
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| jsh_core::DomainError::user("MCP 服务器未连接"))?;
        let risk = jsh_mcp::infer_tool_risk(tool);
        let descriptor = ToolDescriptor {
            name: tool.to_string(),
            description: String::new(),
            risk,
        };
        let decision = self.policy.lock().unwrap().decide_for(id, &descriptor);
        let effective = match decision {
            AuthDecision::Allowed => AuthDecision::Allowed,
            // 用户已在 UI 确认：仍记录为 Allowed，但摘要注明来源。
            AuthDecision::RequiresConfirmation if user_confirmed => AuthDecision::Allowed,
            other => {
                let msg = format!("工具 {id}/{tool}（{risk:?}）需要用户确认后才能调用");
                self.audit.lock().unwrap().record(
                    tool,
                    other,
                    &format!("{source} on {id}: {msg}"),
                );
                return Err(jsh_core::DomainError::user(msg));
            }
        };
        // 审计摘要只含参数键名/字节数，不含参数值或文件内容。
        let summary = format!(
            "{source} on {id}: {}{}",
            audit_args_summary(&args),
            if user_confirmed && decision == AuthDecision::RequiresConfirmation {
                " (user-confirmed)"
            } else {
                ""
            }
        );
        match conn.call_tool(tool, args).await {
            Ok(output) => {
                self.audit.lock().unwrap().record(tool, effective, &summary);
                Ok(McpToolCallOutcome {
                    server: id.to_string(),
                    tool: tool.to_string(),
                    decision: format!("{effective:?}"),
                    output,
                })
            }
            Err(e) => {
                self.audit
                    .lock()
                    .unwrap()
                    .record(tool, effective, &format!("{summary}; 调用失败"));
                Err(e)
            }
        }
    }

    /// 汇总全部已连接服务器的工具（含 schema / 推断风险）。
    /// 先在锁内克隆连接句柄，再逐个请求，避免持有注册表锁跨越网络等待。
    pub async fn tool_catalog(&self) -> Vec<McpToolEntry> {
        let conns: Vec<(String, Arc<jsh_mcp::client::McpConnection>)> = self
            .conns
            .lock()
            .await
            .iter()
            .map(|(id, conn)| (id.clone(), conn.clone()))
            .collect();
        let mut out = Vec::new();
        for (server, conn) in conns {
            // 单台服务器失联不能拖住整个 AI 自动模式：工具目录 5 秒超时。
            match tokio::time::timeout(std::time::Duration::from_secs(5), conn.list_tools()).await {
                Ok(Ok(tools)) => {
                    for t in tools {
                        out.push(McpToolEntry {
                            risk: jsh_mcp::infer_tool_risk(&t.name),
                            server: server.clone(),
                            name: t.name,
                            description: t.description,
                            input_schema: t.input_schema,
                        });
                    }
                }
                Ok(Err(e)) => tracing::warn!("列 MCP 工具失败 {server}: {e}"),
                Err(_) => tracing::warn!("列 MCP 工具超时 {server}（已跳过该服务器）"),
            }
        }
        out.sort_by(|a, b| {
            (a.server.as_str(), a.name.as_str()).cmp(&(b.server.as_str(), b.name.as_str()))
        });
        out
    }

    /// 把调用审计持久化到 JSONL 文件（GUI 进程启动时调用）。
    pub fn set_audit_file(&self, path: impl Into<std::path::PathBuf>) -> std::io::Result<()> {
        self.audit.lock().unwrap().set_file(path)
    }

    /// 审计记录（最近调用，供 UI / 日志查看）。
    #[allow(dead_code)]
    pub fn audit_entries(&self) -> Vec<AuditEntry> {
        self.audit.lock().unwrap().entries().to_vec()
    }
}

/// 一次 AI 请求的运行控制：取消令牌 + 待确认的工具调用。
///
/// 工具确认由后端发起、前端答复（`ai_confirm_tool` 命令），
/// 因此等待者必须可按 requestId + callId 找回。
pub struct AiRunControl {
    sid: Option<SessionId>,
    pub cancel: jsh_ai::CancelToken,
    pending: std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>,
}

impl AiRunControl {
    pub(crate) fn new(sid: Option<SessionId>) -> Self {
        Self {
            sid,
            cancel: jsh_ai::CancelToken::new(),
            pending: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// 登记一个待确认调用，返回等待答复的接收端。
    pub(crate) fn register(&self, call_id: &str) -> Option<tokio::sync::oneshot::Receiver<bool>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut pending = self.pending.lock().unwrap();
        // 同一 call_id 只允许一个等待者；重复登记视为拒绝。
        if pending.contains_key(call_id) {
            return None;
        }
        pending.insert(call_id.to_string(), tx);
        Some(rx)
    }

    /// 前端答复：true=允许，false=拒绝。找不到等待者返回 false。
    fn resolve(&self, call_id: &str, allow: bool) -> bool {
        match self.pending.lock().unwrap().remove(call_id) {
            Some(tx) => tx.send(allow).is_ok(),
            None => false,
        }
    }

    /// 取消：置令牌并丢弃全部等待者（接收端得到 Err，按拒绝处理）。
    fn cancel(&self) {
        self.cancel.cancel();
        self.pending.lock().unwrap().clear();
    }
}

/// 会话录像 / agent 转发开关在 store 中的原始键（默认关闭，必须显式开启）。
pub(crate) const SESSION_RECORDING_KEY: &str = "jsh.sessionRecording";
pub(crate) const AGENT_FORWARDING_KEY: &str = "jsh.agentForwarding";

/// 录像状态（经 `get_session_recording` 以 JSON 字符串返回给 UI）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingStatus {
    /// 用户是否开启了录像功能。
    pub enabled: bool,
    /// 当前会话是否已有录像文件在写入。
    pub active: bool,
    /// 录像文件路径（active=true 时有效）。
    pub path: String,
    /// 已写入的终端输出字节数。
    pub bytes: u64,
}

/// 按会话记录终端输出字节流。默认关闭；开启后每个会话一个 `.log` 文件，
/// 格式为连续记录：`[8 字节时间戳毫秒 LE][4 字节数据长度 LE][原始字节]`。
/// 文件放在用户数据目录的 `sessions/` 下，Unix 上权限收紧到 0700/0600。
/// 注意：录像含敏感命令输出，默认关闭且只写用户数据目录，不随连接/日志上传。
pub struct SessionRecorder {
    enabled: Arc<AtomicBool>,
    dir: std::path::PathBuf,
    files: std::sync::Mutex<HashMap<SessionId, (std::fs::File, u64, std::path::PathBuf)>>,
}

impl SessionRecorder {
    fn new(dir: std::path::PathBuf, enabled: bool) -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(enabled)),
            dir,
            files: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn timestamp_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn record(&self, sid: SessionId, bytes: &[u8]) {
        if !self.is_enabled() || bytes.is_empty() {
            return;
        }
        let mut files = match self.files.lock() {
            Ok(f) => f,
            Err(_) => return,
        };
        if let std::collections::hash_map::Entry::Vacant(entry) = files.entry(sid) {
            if std::fs::create_dir_all(&self.dir).is_err() {
                return;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
            }
            let path = self
                .dir
                .join(format!("{}-{}.log", sid.get(), Self::timestamp_ms()));
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(mut f) => {
                    use std::io::Write;
                    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                    let banner = format!(
                        "# JokerShell 会话录像 (sid={}, 开始时间: {now})\n",
                        sid.get()
                    );
                    let _ = f.write_all(banner.as_bytes());
                    entry.insert((f, banner.len() as u64, path));
                }
                Err(e) => {
                    warn!("创建会话录像文件失败: {e}");
                    return;
                }
            }
        }
        let Some((file, total, _)) = files.get_mut(&sid) else {
            return;
        };
        let cleaned = strip_ansi_for_recording(bytes);
        if cleaned.is_empty() {
            return;
        }
        use std::io::Write;
        if file.write_all(cleaned.as_bytes()).is_ok() {
            *total += cleaned.len() as u64;
        }
    }

    /// 会话结束：关闭并移除录像文件句柄。
    /// 不清理会让 `status` 永远显示 active，且在 Windows 上长期占用文件。
    pub fn finish(&self, sid: SessionId) {
        if let Ok(mut files) = self.files.lock() {
            files.remove(&sid);
        }
    }

    pub fn status(&self, sid: SessionId) -> RecordingStatus {
        let files = self.files.lock().ok();
        let entry = files.as_ref().and_then(|m| m.get(&sid));
        let (active, bytes, path) = match entry {
            Some((_, n, p)) => (true, *n, p.to_string_lossy().into_owned()),
            None => (false, 0, String::new()),
        };
        RecordingStatus {
            enabled: self.is_enabled(),
            active,
            path,
            bytes,
        }
    }
}

/// 清洗终端输出中的 ANSI/VT 控制序列（CSI / OSC / ESC）与不可打印控制符，
/// 使 `.log` 会话录像可直接用文本编辑器清晰阅读，不再出现二进制头与乱码。
#[allow(clippy::while_let_on_iterator)] // OSC 分支需在迭代中 peek 并消费转义符
fn strip_ansi_for_recording(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ ... (0x40..=0x7E)
                Some('[') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... (BEL 或 ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if nc == '\x07' {
                            break;
                        }
                        if nc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // 其他 2 字节 ESC 序列
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
                out.push('\n');
            }
            continue;
        }
        if c == '\n' || c == '\t' || (!c.is_control()) {
            out.push(c);
        }
    }
    out
}

enum SftpSlotState {
    /// SSH 会话已建立，等待后台/首次文件操作触发 SFTP 子系统初始化。
    Lazy,
    /// 非 SSH 会话，或 SFTP 子系统初始化失败。
    Unavailable,
    Ready(Arc<SftpFileSystem>),
}

/// 每会话 SFTP 槽：SSH 的 SFTP 子系统在 SessionReady 之后后台并行初始化，
/// 不再阻塞终端窗口打开；首次文件操作通过 `ensure` 等待初始化完成。
/// 初始化失败后标记 Unavailable；sudo 提权可替换为新的 SFTP 后端。
struct SftpSlot {
    state: std::sync::Mutex<SftpSlotState>,
    init_lock: tokio::sync::Mutex<()>,
}

impl SftpSlot {
    fn lazy() -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new(SftpSlotState::Lazy),
            init_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn unavailable() -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new(SftpSlotState::Unavailable),
            init_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn current(&self) -> Option<Arc<SftpFileSystem>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*state {
            SftpSlotState::Ready(fs) => Some(fs.clone()),
            _ => None,
        }
    }

    fn is_capable(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !matches!(*state, SftpSlotState::Unavailable)
    }

    async fn ensure(&self, handle: Option<Arc<SshHandle>>) -> Option<Arc<SftpFileSystem>> {
        if let Some(fs) = self.current() {
            return Some(fs);
        }
        let _init_guard = self.init_lock.lock().await;
        if let Some(fs) = self.current() {
            return Some(fs);
        }
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*state, SftpSlotState::Unavailable) {
                return None;
            }
        }
        let Some(handle) = handle else {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            *state = SftpSlotState::Unavailable;
            return None;
        };
        match SftpFileSystem::from_session(handle.as_ref()).await {
            Ok(fs) => {
                let fs = Arc::new(fs);
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                *state = SftpSlotState::Ready(fs.clone());
                Some(fs)
            }
            Err(e) => {
                tracing::warn!("SFTP 子系统初始化失败（终端仍可用）: {e}");
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                *state = SftpSlotState::Unavailable;
                None
            }
        }
    }

    async fn set_ready(&self, fs: Arc<SftpFileSystem>) {
        let _init_guard = self.init_lock.lock().await;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *state = SftpSlotState::Ready(fs);
    }
}

/// 单个活动会话的运行时句柄。
struct SessionRuntime {
    grid: Arc<Mutex<TerminalGrid>>,
    /// 本地 PTY 的输出接收端；SSH 输出走 pump 任务，不依赖此泵。
    local_rx: Option<mpsc::Receiver<Vec<u8>>>,
    write: SessionWriter,
    /// SSH 会话的 SFTP 文件系统槽（懒加载/后台并行初始化，不阻塞 SessionReady）。
    sftp: Arc<SftpSlot>,
    /// Telnet 会话句柄（保活/扩展用；写路径走独立 TelnetWriter 避免读阻塞写）。
    #[allow(dead_code)]
    telnet: Option<Arc<Mutex<TelnetSession>>>,
    /// VNC 无锁输入写句柄（读写分离，不与帧解码抢锁）。
    vnc: Option<VncWriter>,
    /// VNC 取消句柄（关闭会话时中断 read_update 并释放 socket）。
    vnc_cancel: Option<jsh_vnc::VncCancelHandle>,
    /// RDP 输入通道。
    rdp_input_tx: Option<mpsc::Sender<jsh_rdp::client::RdpInput>>,
    /// RDP 取消令牌（队列满时也能可靠关闭并中断重激活）。
    rdp_cancel: Option<jsh_rdp::RdpCancelToken>,
    /// 会话后台任务（读/转发/客户端包装）的中止句柄，关闭时统一 abort。
    abort_handles: Vec<tokio::task::AbortHandle>,
    /// SSH 端口转发器（L/R/D）。用 Arc 包裹：分发 AddForward 时先克隆出
    /// 句柄、释放 DashMap 写锁，再 await 启动（写锁跨 await 会阻塞其它命令）。
    forwarder: Option<Arc<jsh_forward::Forwarder>>,
    /// SSH client 句柄（SFTP 提权开通道用）。
    ssh_handle: Option<Arc<russh::client::Handle<jsh_ssh::SshClientHandle>>>,
    /// 活跃转发句柄（forward id → handle）。
    /// 转发 id → (句柄, 人类可读规则描述)；描述在 list_forwards 中展示。
    forward_handles: std::collections::HashMap<u64, (Arc<jsh_forward::ForwarderHandle>, String)>,
    /// 会话存活标志（pump 任务轮询检查，关闭时置 false）。
    alive: Arc<AtomicBool>,
}

/// 连接配置 `extra` 键：VNC 固定证书模式（`vnc_tls_policy = "pinned"`）使用的 PEM 证书。
pub const VNC_PINNED_PEM_EXTRA: &str = "vnc_tls_pinned_pem";

/// 解析一个或多个 PEM `CERTIFICATE` 块为 DER 列表（供 VNC Pinned 校验证书使用）。
fn parse_vnc_pinned_pem(pem: &str) -> Result<Vec<Vec<u8>>, String> {
    use base64::Engine as _;
    let mut certs = Vec::new();
    let mut in_cert = false;
    let mut b64 = String::new();
    for line in pem.lines() {
        let t = line.trim();
        if t.starts_with("-----BEGIN CERTIFICATE-----") {
            in_cert = true;
            b64.clear();
            continue;
        }
        if t.starts_with("-----END CERTIFICATE-----") {
            if in_cert {
                let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
                let der = base64::engine::general_purpose::STANDARD
                    .decode(cleaned.as_bytes())
                    .map_err(|e| format!("固定证书 PEM 解码失败: {e}"))?;
                if der.is_empty() {
                    return Err("固定证书 PEM 内容为空".into());
                }
                certs.push(der);
                in_cert = false;
                b64.clear();
            }
            continue;
        }
        if in_cert {
            b64.push_str(t);
        }
    }
    if in_cert {
        return Err("固定证书 PEM 缺少 END CERTIFICATE 结束行".into());
    }
    if certs.is_empty() {
        return Err("固定证书模式需要至少一个 PEM CERTIFICATE 块".into());
    }
    Ok(certs)
}

/// 将 profile/UI 的 VNC TLS 策略转换为库策略；`pinned` 需要有效 PEM 证书。
pub fn build_vnc_tls_policy(policy: &str, pinned_pem: &str) -> Result<VncTlsPolicy, String> {
    let raw = policy.trim();
    let normalized = raw.to_ascii_lowercase().replace(['_', '-', ' '], "");
    match normalized.as_str() {
        "pinned" | "pin" => Ok(VncTlsPolicy::Pinned(parse_vnc_pinned_pem(pinned_pem)?)),
        _ => Ok(VncTlsPolicy::from_config_str(raw)),
    }
}

/// VNC 连接失败时的提示：严格证书校验失败时指出 profile 的 `vnc_tls_policy` 设置。
pub(crate) fn vnc_connect_error_hint(
    err: jsh_core::DomainError,
    policy: &VncTlsPolicy,
) -> jsh_core::DomainError {
    let text = err.to_string();
    if matches!(policy, VncTlsPolicy::SystemRoots)
        && text.to_ascii_lowercase().contains("tls")
        && !text.contains("vnc_tls_policy")
    {
        jsh_core::DomainError::protocol(
            "vnc",
            format!(
                "{text}（若目标使用自签证书，请在连接设置 vnc_tls_policy 中显式选择 acceptAny，或改用受信任证书）"
            ),
        )
    } else {
        err
    }
}

#[derive(Clone)]
enum SessionWriter {
    Ssh(SshWriteHandle),
    Local(Arc<Mutex<PtySession>>),
    Telnet(TelnetWriter),
    /// 串口会话：独立写句柄，不与读任务竞争锁。
    Serial(SerialWriter),
    /// 虚拟通道终端（如 SMB WMI 交互式命令执行）：把前端按键送入后台命令循环。
    Channel(mpsc::Sender<Vec<u8>>),
    /// VNC/RDP 等图形会话：无文本写入通道。
    Graphics,
}

/// 图形会话规格状态：（设置，前端最近上报的视口尺寸）。
type GfxRuntimeState = (crate::settings::GraphicsSettings, Option<(u16, u16)>);

/// 应用核心运行时。由 app 主线程构造并 `tokio::spawn`。
pub struct AppRuntime {
    bus: Arc<EventBus>,
    store: Option<Arc<AppStore>>,
    verifier: Arc<KnownHostsStore>,
    sessions: Arc<SessionManager>,
    runtimes: DashMap<SessionId, SessionRuntime>,
    active: Arc<Mutex<Option<SessionId>>>,
    /// 与 `AppState.active_sid` 共享的句柄（由 service 注入）：GUI 操作员的活动会话，
    /// 只由 GUI/标签切换更新；MCP 的默认会话单独记录在 `mcp_active`，互不抢占。
    active_sid_shared: std::sync::Mutex<Option<Arc<std::sync::Mutex<Option<SessionId>>>>>,
    /// MCP 自己的默认会话（最近一次 MCP 创建/重连的 headless 会话），与操作员活动会话隔离。
    mcp_active: std::sync::Mutex<Option<SessionId>>,
    shell: String,
    /// 显式的 --local 强制本地模式（不再承担“启动时是否已有 SSH profile”的静态判断）。
    local_only: bool,
    /// 文件传输队列（按会话惰性创建，支持并发多会话）。
    transfer_queues: DashMap<SessionId, TransferQueue>,
    /// 统一传输中心：所有协议的任务状态、进度节流、取消标志与历史。
    transfers: Arc<TransferRegistry>,
    /// 应用数据目录（布局持久化）。
    data_dir: std::path::PathBuf,
    /// AI 供应商（可随设置热更新）。
    ai: Arc<std::sync::RwLock<Arc<dyn jsh_ai::LlmProvider>>>,
    /// AI 设置快照（system_prompt / access_policy / provider），随 reload_ai 热更新。
    ai_settings: Arc<std::sync::RwLock<AiSettings>>,
    /// MCP 服务器注册表。
    pub mcp: Arc<McpRegistry>,
    /// 在途 AI 自动工具调用运行（requestId → 控制块：取消 + 待确认）。
    ai_runs: Arc<std::sync::Mutex<HashMap<u64, Arc<AiRunControl>>>>,
    /// 会话录像器（默认关闭，显式开启后按会话写二进制流）。
    recorder: Arc<SessionRecorder>,
    /// 本机审计：服务端修改/自动清理动作留档（commands.log 的 SERVER-CHANGE 行）。
    pub(crate) audit: Arc<crate::audit::AuditLogger>,
    /// SSH agent forwarding 总开关（默认关闭）。
    agent_forwarding: Arc<AtomicBool>,
    /// 图形会话规格：设置（分辨率档位/帧率）+ 前端最近上报的画布尺寸。
    gfx: Arc<std::sync::RwLock<GfxRuntimeState>>,
    /// Windows ConPTY（portable-pty 启用了 PSEUDOCONSOLE_INHERIT_CURSOR）启动时会先发
    /// `\x1b[6n]`（DSR）并阻塞等待 `\x1b[row;colR`；若前端终端尚未挂好事件监听，该查询
    /// 会丢失导致 Local Shell 永久黑屏。此处记录待应答时间戳：若前端正常应答则由
    /// `write_pty` 清除（零冲突）；若超时未收到前端应答则由 Rust 按真实网格光标兜底应答。
    pending_dsr: DashMap<SessionId, std::time::Instant>,
    /// MCP / 无头后台发起的连接对应的 TabId 与 SessionId：
    /// 这类会话供 MCP 工具正常读写操作，但不在 GUI 标签栏弹出显示。
    headless_tabs: dashmap::DashSet<u64>,
    headless_sessions: dashmap::DashSet<SessionId>,
    /// 容器终端会话：sid → 容器上下文（文件通道与原地重连复用）。
    container_sessions: DashMap<SessionId, ContainerBinding>,
}

/// 计算是否需要为 RDP NT hash 预启用受限管理员。
///
/// 返回 `Ok(None)` 表示未勾选（绝不应触碰 SMB）；返回 `Some(target)` 时
/// 目标固定为 SMB 445，host/domain/username 来自 RDP profile 与凭证。
fn rdp_restricted_admin_target(
    profile: &jsh_core::ConnectionProfile,
    cred: &Credential,
) -> jsh_core::Result<Option<jsh_smb::SmbTarget>> {
    if !jsh_core::wants_restricted_admin_auto_enable(profile) {
        return Ok(None);
    }
    let hash = match &cred.secret {
        Secret::NtHash(h) => h.clone(),
        _ => {
            return Err(jsh_core::DomainError::user(
                "已勾选“连接前自动启用受限管理员”，但当前凭证不是 NT hash；请改用 NT hash 或取消勾选",
            ));
        }
    };
    Ok(Some(jsh_smb::SmbTarget {
        host: profile.host.clone(),
        // 注册表命名管道固定走 SMB 445，不能沿用 RDP 3389 端口。
        port: 445,
        domain: profile.options.domain.clone(),
        username: cred.username.clone(),
        secret: jsh_smb::SmbSecret::NtHash(hash),
    }))
}

/// 异步清理活动会话标记（RDP 异步终止/reap 等绕过 close_session 的路径共用）。
#[allow(dead_code)]
async fn clear_active_if_match_async(
    active: &tokio::sync::Mutex<Option<SessionId>>,
    sid: SessionId,
) {
    let mut guard = active.lock().await;
    if *guard == Some(sid) {
        *guard = None;
    }
}

/// 同上，并同步清除共享给 `AppState.active_sid` 的活动会话标记。
async fn clear_active_if_match_async_with_shared(
    active: &tokio::sync::Mutex<Option<SessionId>>,
    shared: Option<Arc<std::sync::Mutex<Option<SessionId>>>>,
    sid: SessionId,
) {
    let mut guard = active.lock().await;
    if *guard == Some(sid) {
        *guard = None;
        if let Some(shared) = shared {
            if let Ok(mut g) = shared.lock() {
                *g = None;
            }
        }
    }
}

impl AppRuntime {
    #[allow(clippy::too_many_arguments)] // 构造器参数（bus/store/verifier/sessions/shell/local_only/data_dir/audit）
    pub fn new(
        bus: Arc<EventBus>,
        store: Option<Arc<AppStore>>,
        verifier: Arc<KnownHostsStore>,
        sessions: Arc<SessionManager>,
        shell: String,
        local_only: bool,
        data_dir: std::path::PathBuf,
        audit: Arc<crate::audit::AuditLogger>,
    ) -> Self {
        let flag = |key: &str| {
            store
                .as_ref()
                .and_then(|s| s.get_raw(key))
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
        };
        let recorder = Arc::new(SessionRecorder::new(
            data_dir.join("sessions"),
            flag(SESSION_RECORDING_KEY),
        ));
        let agent_forwarding = Arc::new(AtomicBool::new(flag(AGENT_FORWARDING_KEY)));
        // GUI 进程的 MCP 调用审计也落盘（与 --mcp-server 共用同一 JSONL 文件格式）。
        let mcp = Arc::new(McpRegistry::default());
        if let Err(e) = mcp.set_audit_file(data_dir.join("logs").join("mcp-audit.log")) {
            tracing::warn!("初始化 MCP 审计文件失败: {e}");
        }
        Self {
            bus: bus.clone(),
            store,
            verifier,
            sessions,
            runtimes: DashMap::new(),
            active: Arc::new(Mutex::new(None)),
            active_sid_shared: std::sync::Mutex::new(None),
            mcp_active: std::sync::Mutex::new(None),
            shell,
            local_only,
            transfer_queues: DashMap::new(),
            transfers: Arc::new(TransferRegistry::new(bus)),
            data_dir,
            ai: Arc::new(std::sync::RwLock::new(make_ai_provider(
                &AiSettings::default(),
            ))),
            ai_settings: Arc::new(std::sync::RwLock::new(AiSettings::default())),
            mcp,
            ai_runs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            recorder,
            audit,
            agent_forwarding,
            gfx: Arc::new(std::sync::RwLock::new((
                crate::settings::GraphicsSettings::default(),
                None,
            ))),
            pending_dsr: DashMap::new(),
            headless_tabs: dashmap::DashSet::new(),
            headless_sessions: dashmap::DashSet::new(),
            container_sessions: DashMap::new(),
        }
    }

    /// 绑定与 `AppState.active_sid` 共享的活动会话句柄（在包装成 Arc 前调用）。
    pub fn attach_active_state(&mut self, shared: Arc<std::sync::Mutex<Option<SessionId>>>) {
        let current = self
            .active
            .try_lock()
            .ok()
            .and_then(|guard| *guard);
        if let Ok(mut guard) = shared.lock() {
            *guard = current;
        }
        *self
            .active_sid_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(shared);
    }

    fn shared_active(&self) -> Option<Arc<std::sync::Mutex<Option<SessionId>>>> {
        self.active_sid_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn sync_shared_active_value(&self, sid: Option<SessionId>) {
        if let Some(shared) = self.shared_active() {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            *guard = sid;
        }
    }

    async fn set_active_synced(&self, sid: Option<SessionId>) {
        *self.active.lock().await = sid;
        self.sync_shared_active_value(sid);
    }

    /// 设置 MCP 自己的默认会话（与 GUI 操作员活动会话隔离）。
    pub fn set_mcp_active_session(&self, sid: Option<SessionId>) {
        *self
            .mcp_active
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = sid;
    }

    /// 当前 MCP 默认会话；若该会话已关闭则返回 None（并清理引用）。
    pub fn mcp_active_session_id(&self) -> Option<SessionId> {
        let sid = (*self
            .mcp_active
            .lock()
            .unwrap_or_else(|e| e.into_inner()))?;
        if self.sessions.sessions().iter().any(|s| s.id == sid) {
            Some(sid)
        } else {
            let mut guard = self
                .mcp_active
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *guard == Some(sid) {
                *guard = None;
            }
            None
        }
    }

    /// 清除会话的无头标记（FTP/SMB 等独立会话关闭收尾用）。
    pub fn clear_headless_session(&self, sid: SessionId) {
        self.headless_sessions.remove(&sid);
    }

    /// 若 MCP 默认会话等于 `sid` 则清除。
    pub fn clear_mcp_active_if_match(&self, sid: SessionId) {
        let mut guard = self
            .mcp_active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *guard == Some(sid) {
            *guard = None;
        }
    }

    /// 若当前活动会话等于 `sid` 则清空（同时同步共享状态）。
    pub async fn clear_active_if_match(&self, sid: SessionId) {
        let mut guard = self.active.lock().await;
        if *guard == Some(sid) {
            *guard = None;
            drop(guard);
            self.sync_shared_active_value(None);
        }
    }

    /// 标记一个尚未建立完成的 TabId 为无头会话（MCP 发起，不在 GUI 显示）。
    pub fn mark_headless_tab(&self, tab_id: TabId) {
        self.headless_tabs.insert(tab_id.get());
    }

    /// 标记一个会话为无头会话（MCP 发起，不在 GUI 显示）。
    pub fn mark_headless_session(&self, sid: SessionId) {
        self.headless_sessions.insert(sid);
    }

    /// 判断会话是否属于 MCP 无头后台会话（GUI 事件桥据此忽略，不弹出标签页）。
    pub fn is_headless_session(&self, sid: SessionId) -> bool {
        self.headless_sessions.contains(&sid)
    }

    /// 判断 TabId 是否已标记为无头会话。
    pub fn is_headless_tab(&self, tab_id: TabId) -> bool {
        self.headless_tabs.contains(&tab_id.get())
    }

    /// 开启/关闭会话录像（前端显式操作；关闭后不再追加字节，已有文件保留）。
    pub fn set_recording_enabled(&self, enabled: bool) {
        self.recorder.set_enabled(enabled);
    }

    pub fn recording_enabled(&self) -> bool {
        self.recorder.is_enabled()
    }

    pub fn recording_status(&self, sid: SessionId) -> RecordingStatus {
        self.recorder.status(sid)
    }

    /// 开启/关闭 SSH agent forwarding（默认关闭，需本机存在 ssh-agent）。
    pub fn set_agent_forwarding(&self, enabled: bool) {
        self.agent_forwarding.store(enabled, Ordering::Relaxed);
    }

    pub fn agent_forwarding(&self) -> bool {
        self.agent_forwarding.load(Ordering::Relaxed)
    }

    /// 依据设置热更新 AI 供应商 + 系统提示 + 访问策略。
    pub fn reload_ai(&self, ai: &AiSettings) {
        let provider = make_ai_provider(ai);
        *self.ai.write().unwrap() = provider;
        *self.ai_settings.write().unwrap() = ai.clone();
        tracing::info!("AI 供应商已更新: enabled={} model={}", ai.enabled, ai.model);
    }

    /// 前端答复 AI 工具确认（允许/拒绝）；返回是否找到等待中的调用。
    pub fn resolve_ai_tool_confirmation(
        &self,
        request_id: u64,
        call_id: &str,
        allow: bool,
    ) -> bool {
        let run = self.ai_runs.lock().unwrap().get(&request_id).cloned();
        run.map(|r| r.resolve(call_id, allow)).unwrap_or(false)
    }

    /// 取消某个会话（None = 全部）的 AI 自动工具调用，返回取消的请求数。
    pub fn cancel_ai_runs(&self, sid: Option<SessionId>) -> usize {
        let runs: Vec<Arc<AiRunControl>> = self
            .ai_runs
            .lock()
            .unwrap()
            .values()
            .filter(|r| sid.is_none() || r.sid == sid)
            .cloned()
            .collect();
        for run in &runs {
            run.cancel();
        }
        runs.len()
    }

    /// 启动自动工具调用循环（后台任务，事件经 EventBus 推给前端）。
    fn start_ai_agent(
        self: &Arc<Self>,
        request_id: u64,
        session_id: Option<SessionId>,
        host_name: String,
        messages: Vec<jsh_ai::ChatMessage>,
        provider: Arc<dyn jsh_ai::LlmProvider>,
        settings: AiSettings,
    ) {
        let run = Arc::new(AiRunControl::new(session_id));
        self.ai_runs.lock().unwrap().insert(request_id, run.clone());
        let runtime = Arc::clone(self);
        let bus = self.bus.clone();
        let runs = self.ai_runs.clone();
        // 动态会话 → 主机查询器：AI 多轮工具调用带显式 sid（含中途新建会话）时实时判定 scope，
        // 避免静态快照漏判或被换 sid 绕过 allowed_hosts 白名单。
        let runtime_for_lookup = Arc::clone(&runtime);
        let session_hosts: crate::ai_agent::SessionHostLookup = Arc::new(move |sid| {
            let store = runtime_for_lookup.store.as_ref()?;
            let session = runtime_for_lookup
                .sessions
                .sessions()
                .into_iter()
                .find(|s| s.id.get() == sid)?;
            Some(store.profile(session.profile_id)?.host)
        });
        let mut limits = jsh_ai::AgentLimits::from_settings(
            settings.auto_tools.max_rounds,
            settings.auto_tools.max_calls,
        );
        limits.thinking_effort = settings.thinking_effort;
        let policy = settings.access_policy.clone();
        tokio::spawn(async move {
            // 已连接的 MCP 服务器工具也参与自动调用（工具名带 server 前缀）。
            let mcp = runtime.mcp.clone();
            let mcp_entries = mcp.tool_catalog().await;
            let builtin = Arc::new(crate::ai_agent::BuiltinAgentHost::new(
                runtime,
                session_id,
                host_name.clone(),
                policy.clone(),
                run.clone(),
                session_hosts.clone(),
            ));
            let mcp_host = Arc::new(crate::ai_agent::McpAgentHost::new(
                mcp,
                host_name,
                run.clone(),
                mcp_entries,
                session_hosts,
                policy,
            ));
            let host: Arc<dyn jsh_ai::AgentToolHost> =
                Arc::new(crate::ai_agent::CompositeAgentHost::new(vec![
                    builtin, mcp_host,
                ]));
            let sink_bus = bus.clone();
            let outcome = jsh_ai::run_agent(
                provider,
                messages,
                host,
                limits,
                run.cancel.clone(),
                &move |ev| match ev {
                    jsh_ai::AgentEvent::Thinking(text) => {
                        sink_bus.publish(Event::AiThinking {
                            request_id,
                            session_id,
                            text,
                        });
                    }
                    jsh_ai::AgentEvent::Token(token) => {
                        sink_bus.publish(Event::AiToken {
                            request_id,
                            session_id,
                            token,
                        });
                    }
                    jsh_ai::AgentEvent::ToolUpdate(v) => {
                        sink_bus.publish(Event::AiToolCall {
                            request_id,
                            session_id,
                            call_id: v.call_id,
                            server: v.server,
                            tool: v.tool,
                            args_summary: v.args_summary,
                            risk: v.risk,
                            status: v.status.as_str().into(),
                            result_summary: v.result_summary,
                        });
                    }
                    jsh_ai::AgentEvent::Notice(message) => {
                        sink_bus.publish(Event::Info {
                            message: format!("AI 工具：{message}"),
                        });
                    }
                },
            )
            .await;
            bus.publish(Event::AiDone {
                request_id,
                session_id,
                reason: outcome.reason.as_str().into(),
            });
            runs.lock().unwrap().remove(&request_id);
        });
    }

    /// 依据设置热更新图形会话规格（分辨率档位 + 帧率上限）。
    /// 已在运行的会话不重建：尺寸在下次连接/重连时生效，帧率对渲染上限即时生效。
    pub fn reload_graphics(&self, graphics: &crate::settings::GraphicsSettings) {
        let mut guard = self
            .gfx
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.0 = graphics.clone();
        let spec = GfxSessionSpec::from_settings(&guard.0, guard.1);
        tracing::info!(
            "图形会话规格已更新: {}x{} @{}fps decode={}",
            spec.width,
            spec.height,
            spec.fps,
            guard.0.decode
        );
    }

    /// 前端上报画布区域尺寸（CSS 像素）。跟随窗口模式下据此解析会话尺寸。
    /// 返回 Some(新规格) 表示规格发生变化（调用方可据此下发 DisplayControl resize）。
    pub fn set_gfx_viewport(&self, width: u16, height: u16) -> Option<GfxSessionSpec> {
        self.set_gfx_viewport_for(None, width, height)
    }

    /// 同上，但按具体会话的 profile 计算连接级覆盖（RDP 分辨率/帧率）。
    /// 供前端画布在「跟随窗口」时使用：只有该会话的有效规格变化才返回 Some。
    pub fn set_gfx_viewport_for_session(
        &self,
        session_id: SessionId,
        width: u16,
        height: u16,
    ) -> Option<GfxSessionSpec> {
        let profile = self.session_profile(session_id);
        self.set_gfx_viewport_for(profile.as_ref(), width, height)
    }

    fn set_gfx_viewport_for(
        &self,
        profile: Option<&jsh_core::ConnectionProfile>,
        width: u16,
        height: u16,
    ) -> Option<GfxSessionSpec> {
        if width == 0 || height == 0 {
            return None;
        }
        let mut guard = self
            .gfx
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = GfxSessionSpec::from_profile(&guard.0, guard.1, profile);
        guard.1 = Some((width, height));
        let after = GfxSessionSpec::from_profile(&guard.0, guard.1, profile);
        (before != after).then_some(after)
    }

    /// 当前图形会话规格（连接时协商尺寸、渲染时取帧率上限）。
    pub fn gfx_spec(&self) -> GfxSessionSpec {
        let guard = self
            .gfx
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        GfxSessionSpec::from_settings(&guard.0, guard.1)
    }

    /// 某个会话的有效图形规格：连接级覆盖优先，否则全局。
    pub fn gfx_spec_for_session(&self, session_id: SessionId) -> GfxSessionSpec {
        let profile = self.session_profile(session_id);
        let guard = self
            .gfx
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        GfxSessionSpec::from_profile(&guard.0, guard.1, profile.as_ref())
    }

    /// 按 profile 计算的有效图形规格（RDP 连接建立时使用）。
    pub fn gfx_spec_for_profile(&self, profile: &jsh_core::ConnectionProfile) -> GfxSessionSpec {
        let guard = self
            .gfx
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        GfxSessionSpec::from_profile(&guard.0, guard.1, Some(profile))
    }

    /// 当前视频解码偏好（auto / gpu / cpu）。
    pub fn gfx_decode(&self) -> String {
        let guard = self
            .gfx
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.0.decode.clone()
    }

    /// 依据设置自动连接 MCP 服务器（应用启动 / 设置保存时调用）。
    pub async fn mcp_autostart(&self, servers: &[McpServerConfig]) {
        for cfg in servers {
            if cfg.enabled && cfg.auto_start && !cfg.command.is_empty() {
                if let Err(e) = self.mcp.connect(&cfg.id, cfg).await {
                    tracing::warn!("MCP 自动连接失败 {}: {e}", cfg.name);
                }
            }
        }
    }

    /// 传输任务准备：校验会话 SFTP、计算文件大小，返回可直接提交的任务。
    pub async fn prepare_transfer(
        &self,
        session_id: SessionId,
        direction: jsh_core::TransferDirection,
        remote: String,
        local: std::path::PathBuf,
    ) -> jsh_core::Result<jsh_core::TransferTask> {
        let sftp = self
            .ensure_sftp(session_id)
            .await
            .ok_or_else(|| jsh_core::DomainError::user("该会话不支持 SFTP 传输"))?;
        let bytes_total = match direction {
            jsh_core::TransferDirection::Upload => tokio::fs::metadata(&local)
                .await
                .map_err(|e| jsh_core::DomainError::storage(format!("读取本地文件失败: {e}")))?
                .len(),
            jsh_core::TransferDirection::Download => sftp.stat(&remote).await?.size,
        };
        Ok(jsh_core::TransferTask::new(
            direction,
            session_id,
            remote,
            local,
            bytes_total,
        ))
    }

    fn layout_path(&self) -> std::path::PathBuf {
        self.data_dir.join("layout.json")
    }

    /// 退出前持久化当前布局。
    pub fn persist_layout(&self) {
        let _ = std::fs::write(self.layout_path(), self.sessions.layout().serialize());
    }

    /// 启动时恢复持久化布局（若存在且合法）。
    pub fn restore_layout(&self) {
        let path = self.layout_path();
        const MAX_LAYOUT_BYTES: u64 = 1024 * 1024;
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LAYOUT_BYTES) {
            tracing::warn!("layout.json 过大，已忽略恢复");
            return;
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            match LayoutNode::deserialize(&text) {
                Ok(root) => {
                    // 布局里的 TabId 是上次进程分配的：先推进计数器，
                    // 否则本次新建标签会复用旧 id（与持久化布局冲突）。
                    if let Some(max) = root.max_tab_id() {
                        jsh_core::TabId::ensure_after(max.get());
                    }
                    self.sessions.set_layout(root)
                }
                Err(e) => tracing::warn!("布局反序列化失败，使用默认: {e}"),
            }
        }
    }

    /// 主循环：消费 Command 直到 bus 关闭。
    pub async fn run(self: Arc<Self>) {
        loop {
            let Some(req) = self.bus.recv_command().await else {
                break;
            };
            let this = self.clone();
            tokio::spawn(async move {
                this.dispatch(req).await;
            });
        }
    }

    async fn dispatch(self: &Arc<Self>, req: Request<Command>) {
        let request_id = req.request_id;
        match req.payload {
            Command::Snapshot => {
                self.publish_snapshot();
            }
            Command::CreateProfile { profile } => match &self.store {
                Some(store) => match store.upsert_profile(&profile) {
                    Ok(()) => self.bus.publish(Event::Info {
                        message: format!("已保存连接: {}", profile.name),
                    }),
                    Err(e) => self.bus.publish(Event::Error {
                        request_id,
                        error: e,
                    }),
                },
                None => self.bus.publish(Event::Error {
                    request_id,
                    error: jsh_core::DomainError::storage("未启用持久化存储"),
                }),
            },
            Command::OpenSession { profile_id, tab_id } => {
                tracing::info!("OpenSession: profile={profile_id:?} tab={tab_id:?}");
                if let Err(e) = self.open_session(profile_id, tab_id).await {
                    tracing::error!("OpenSession 失败: profile={profile_id:?} error={e}");
                    self.bus.publish(Event::Error {
                        request_id,
                        error: e,
                    });
                }
            }
            Command::WritePty { session_id, data } => {
                self.write_pty(session_id, &data).await;
            }
            Command::ResizePty {
                session_id,
                cols,
                rows,
            } => {
                if let Some(rt) = self.runtimes.get(&session_id) {
                    match &rt.write {
                        SessionWriter::Ssh(h) => {
                            let _ = h.resize(cols as u32, rows as u32).await;
                        }
                        SessionWriter::Local(p) => {
                            let _ = p.lock().await.resize(cols, rows);
                            {
                                let mut g = rt.grid.lock().await;
                                g.resize(cols as usize, rows as usize);
                            }
                        }
                        SessionWriter::Telnet(t) => {
                            let _ = t.resize(cols, rows).await;
                        }
                        SessionWriter::Serial(_)
                        | SessionWriter::Channel(_)
                        | SessionWriter::Graphics => {}
                    }
                }
            }
            Command::CloseSession { session_id } => {
                self.close_session(session_id).await;
            }
            Command::Reconnect { session_id } => {
                if let Err(e) = self.reconnect(session_id).await {
                    self.bus.publish(Event::Error {
                        request_id,
                        error: e,
                    });
                }
            }
            Command::SetLayout { root } => {
                self.sessions.set_layout(root);
                let _ = std::fs::write(self.layout_path(), self.sessions.layout().serialize());
            }
            Command::ListDir { session_id, path } => {
                if let Some(fs) = self.container_fs(session_id) {
                    match fs.readdir(&path).await {
                        Ok(entries) => self.bus.publish(Event::DirListing {
                            request_id,
                            entries,
                            session_id: Some(session_id),
                        }),
                        Err(e) => self.bus.publish(Event::Error {
                            request_id,
                            error: e,
                        }),
                    }
                } else {
                    let sftp = self.ensure_sftp(session_id).await;
                    match sftp {
                        Some(fs) => match fs.readdir(&path).await {
                            Ok(entries) => self.bus.publish(Event::DirListing {
                                request_id,
                                entries,
                                session_id: Some(session_id),
                            }),
                            Err(e) => self.bus.publish(Event::Error {
                                request_id,
                                error: e,
                            }),
                        },
                        None => self.bus.publish(Event::Error {
                            request_id,
                            error: jsh_core::DomainError::user("该会话不支持 SFTP 列目录"),
                        }),
                    }
                }
            }
            Command::StartTransfer { task } => {
                let session_id = task.session_id;
                let sftp = self.ensure_sftp(session_id).await;
                let Some(fs) = sftp else {
                    self.bus.publish(Event::Error {
                        request_id,
                        error: jsh_core::DomainError::user("该会话不支持文件传输"),
                    });
                    // 队列不可用时任务永远不会开始：直接落失败终态，避免卡在 queued。
                    self.transfers.fail(task.id, "该会话不支持文件传输");
                    return;
                };
                let mut entry = self.transfer_queues.entry(session_id).or_insert_with(|| {
                    let (progress_tx, mut progress_rx) = mpsc::channel(64);
                    let registry = self.transfers.clone();
                    tokio::spawn(async move {
                        // 统一传输中心负责节流、终态去重与历史保留。
                        while let Some(p) = progress_rx.recv().await {
                            match p {
                                TransferProgress::Started { id } => registry.start(id),
                                TransferProgress::Progress { id, done, total } => {
                                    registry.progress(id, done, total)
                                }
                                TransferProgress::Finished { id } => registry.complete(id),
                                TransferProgress::Failed { id, reason } => {
                                    tracing::warn!("传输失败 {id}: {reason}");
                                    registry.fail(id, reason);
                                }
                                TransferProgress::Cancelled { id } => {
                                    registry.finish_aborted(id);
                                }
                            }
                        }
                    });
                    TransferQueue::new(fs, 4, progress_tx)
                });
                entry.value_mut().submit(task);
            }
            Command::CancelTransfer { id } => {
                self.cancel_transfer(id);
            }
            Command::ProbeSudo { session_id } => {
                let sftp = self.ensure_sftp(session_id).await;
                match sftp {
                    Some(fs) => {
                        let result = jsh_sftp::probe_sftp_server(fs.as_ref()).await;
                        let (state, detail) = match result {
                            Ok(path) => {
                                (jsh_core::SudoState::Enabled, format!("sftp-server: {path}"))
                            }
                            Err(e) => (jsh_core::SudoState::Disabled, e.to_string()),
                        };
                        self.bus.publish(Event::SudoStateChanged {
                            session_id,
                            state,
                            detail,
                        });
                    }
                    None => self.bus.publish(Event::Error {
                        request_id,
                        error: jsh_core::DomainError::user("该会话不支持 SFTP 探测"),
                    }),
                }
            }
            Command::SendRdpInput { session_id, event } => {
                let tx = self
                    .runtimes
                    .get(&session_id)
                    .and_then(|rt| rt.rdp_input_tx.clone());
                if let Some(tx) = tx {
                    // 鼠标移动可合并/可丢；键盘、按钮、剪贴板绝不能被子移动挤掉。
                    let is_move = matches!(event, jsh_core::InputEvent::MouseMove { .. });
                    let input = rdp_input_from_event(event);
                    match tx.try_send(input) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(input)) => {
                            if is_move {
                                note_rdp_input_drop(true);
                            } else {
                                // 有界等待：会话循环会持续消费，2 秒仍满说明会话已异常。
                                match tokio::time::timeout(
                                    std::time::Duration::from_secs(2),
                                    tx.send(input),
                                )
                                .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(_)) => {
                                        tracing::warn!("RDP 输入通道已关闭（会话 {session_id:?}）")
                                    }
                                    Err(_) => {
                                        note_rdp_input_drop(false);
                                        tracing::warn!(
                                            "RDP 输入队列持续拥塞，丢弃一次非鼠标输入（会话 {session_id:?}）"
                                        );
                                    }
                                }
                            }
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            tracing::warn!("RDP 会话已结束，输入被拒绝（会话 {session_id:?}）");
                        }
                    }
                }
            }
            Command::SendVncInput { session_id, event } => {
                if let Some(rt) = self.runtimes.get(&session_id) {
                    if let Some(vnc) = &rt.vnc {
                        let r = match &event {
                            jsh_core::InputEvent::MouseMove { x, y } => vnc.send_mouse_move(*x, *y),
                            jsh_core::InputEvent::MouseButton {
                                button,
                                pressed,
                                x,
                                y,
                            } => vnc.send_mouse_button(*button, *pressed, *x, *y),
                            jsh_core::InputEvent::KeyDown { code, .. } => {
                                vnc.send_key_event(*code, true)
                            }
                            jsh_core::InputEvent::KeyUp { code, .. } => {
                                vnc.send_key_event(*code, false)
                            }
                            jsh_core::InputEvent::Clipboard(text) => vnc.send_client_cut_text(text),
                            jsh_core::InputEvent::ClipboardFiles(_) => {
                                Err(jsh_core::DomainError::protocol(
                                    "vnc",
                                    "标准 VNC (RFB) 协议不支持文件传输",
                                ))
                            }
                        };
                        if let Err(e) = r {
                            tracing::warn!("VNC 输入发送失败: {e}");
                            self.bus.publish(Event::Error {
                                request_id,
                                error: jsh_core::DomainError::protocol("vnc", e.to_string()),
                            });
                        }
                    }
                }
            }
            Command::AddForward { session_id, rule } => {
                // 先只取 forwarder 句柄并释放 DashMap 锁：start() 内部要 await
                // 服务器回执（tcpip_forward），持写锁等待会阻塞同会话的其它命令
                // （自检 ST_FORWARD_R 曾因此整体挂起）。
                let forwarder = match self.runtimes.get(&session_id) {
                    None => {
                        self.bus.publish(Event::Error {
                            request_id,
                            error: jsh_core::DomainError::user("会话不存在或已关闭"),
                        });
                        return;
                    }
                    Some(rt) => match rt.forwarder.clone() {
                        Some(f) => f,
                        None => {
                            self.bus.publish(Event::Error {
                                request_id,
                                error: jsh_core::DomainError::user("端口转发仅 SSH 会话可用"),
                            });
                            return;
                        }
                    },
                };
                match forwarder.start(rule.clone()).await {
                    Ok(handle) => {
                        let fid = handle.id;
                        let desc = describe_rule(&rule);
                        if let Some(mut rt) = self.runtimes.get_mut(&session_id) {
                            rt.forward_handles.insert(fid, (handle, desc.clone()));
                            info!("{desc}");
                            self.bus.publish(Event::Info {
                                message: format!("端口转发已启动 [{fid}]: {desc}"),
                            });
                        } else {
                            // 会话在启动期间被关闭：handle 随作用域 drop 即取消转发。
                            self.bus.publish(Event::Error {
                                request_id,
                                error: jsh_core::DomainError::user("会话已关闭，转发已取消"),
                            });
                        }
                    }
                    Err(e) => self.bus.publish(Event::Error {
                        request_id,
                        error: e,
                    }),
                }
            }
            Command::RemoveForward {
                session_id,
                forward_id,
            } => {
                // 找不到规则时明确报错：命令是并发的，Add 可能还没完成，
                // 静默成功会让用户以为已停止，实际转发仍在。
                let removed = self
                    .runtimes
                    .get_mut(&session_id)
                    .and_then(|mut rt| rt.forward_handles.remove(&forward_id));
                match removed {
                    Some((h, _)) => {
                        h.cancel();
                        self.bus.publish(Event::Info {
                            message: format!("端口转发已停止 [{forward_id}]"),
                        });
                    }
                    None => self.bus.publish(Event::Error {
                        request_id,
                        error: jsh_core::DomainError::user(format!(
                            "端口转发规则 {forward_id} 不存在或已停止（会话可能刚关闭）"
                        )),
                    }),
                }
            }
            Command::FileMkdir { session_id, path } => {
                if let Some(fs) = self.container_fs(session_id) {
                    match fs.mkdir(&path).await {
                        Ok(()) => self.bus.publish(Event::Info {
                            message: format!("已创建目录 {path}"),
                        }),
                        Err(e) => self.bus.publish(Event::Error {
                            request_id,
                            error: e,
                        }),
                    }
                } else if let Some(fs) = self.ensure_sftp(session_id).await {
                    match fs.mkdir(&path).await {
                        Ok(()) => self.bus.publish(Event::Info {
                            message: format!("已创建目录 {path}"),
                        }),
                        Err(e) => self.bus.publish(Event::Error {
                            request_id,
                            error: e,
                        }),
                    }
                }
            }
            Command::FileRename {
                session_id,
                from,
                to,
            } => {
                if let Some(fs) = self.container_fs(session_id) {
                    match fs.rename(&from, &to).await {
                        Ok(()) => self.bus.publish(Event::Info {
                            message: format!("已重命名 {from} → {to}"),
                        }),
                        Err(e) => self.bus.publish(Event::Error {
                            request_id,
                            error: e,
                        }),
                    }
                } else if let Some(fs) = self.ensure_sftp(session_id).await {
                    match fs.rename(&from, &to).await {
                        Ok(()) => self.bus.publish(Event::Info {
                            message: format!("已重命名 {from} → {to}"),
                        }),
                        Err(e) => self.bus.publish(Event::Error {
                            request_id,
                            error: e,
                        }),
                    }
                }
            }
            Command::FileRemove { session_id, path } => {
                if let Some(fs) = self.container_fs(session_id) {
                    match fs.remove(&path).await {
                        Ok(()) => self.bus.publish(Event::Info {
                            message: format!("已删除 {path}"),
                        }),
                        Err(e) => self.bus.publish(Event::Error {
                            request_id,
                            error: e,
                        }),
                    }
                } else if let Some(fs) = self.ensure_sftp(session_id).await {
                    match fs.remove(&path).await {
                        Ok(()) => self.bus.publish(Event::Info {
                            message: format!("已删除 {path}"),
                        }),
                        Err(e) => self.bus.publish(Event::Error {
                            request_id,
                            error: e,
                        }),
                    }
                }
            }
            Command::EnableSudo {
                session_id,
                password,
            } => {
                // WinSCP 式 SFTP 提权：sudo sftp-server 替换现有 SFTP 后端。
                let Some(store) = &self.store else {
                    self.bus.publish(Event::Error {
                        request_id,
                        error: jsh_core::DomainError::storage("未启用持久化存储"),
                    });
                    return;
                };
                let profile = self
                    .sessions
                    .sessions()
                    .into_iter()
                    .find(|s| s.id == session_id)
                    .and_then(|s| store.profile(s.profile_id));
                let sudo_password: Option<String> = password.or_else(|| {
                    profile
                        .as_ref()
                        .and_then(|p| match store.credential(&p.credential_ref) {
                            Ok(c) => match c.secret {
                                jsh_core::Secret::Password(pw) if !pw.is_empty() => Some(pw),
                                _ => None,
                            },
                            Err(_) => None,
                        })
                });
                let handle = self
                    .runtimes
                    .get(&session_id)
                    .and_then(|rt| rt.ssh_handle.clone());
                let Some(handle) = handle else {
                    self.bus.publish(Event::Error {
                        request_id,
                        error: jsh_core::DomainError::user("SFTP 提权仅 SSH 会话可用"),
                    });
                    return;
                };
                match jsh_sftp::sudo_sftp::from_session_with_sudo(
                    &handle,
                    sudo_password.as_deref(),
                    None,
                )
                .await
                {
                    Ok(fs) => {
                        let slot = self.runtimes.get(&session_id).map(|rt| rt.sftp.clone());
                        if let Some(slot) = slot {
                            slot.set_ready(Arc::new(fs)).await;
                        }
                        self.bus.publish(Event::SudoStateChanged {
                            session_id,
                            state: jsh_core::SudoState::Enabled,
                            detail: "sudo sftp-server (root)".into(),
                        });
                        info!("SFTP 已切换为 sudo 提权模式");
                    }
                    Err(e) => self.bus.publish(Event::SudoStateChanged {
                        session_id,
                        state: jsh_core::SudoState::Disabled,
                        detail: e.to_string(),
                    }),
                }
            }
            Command::AiPrompt {
                text,
                context,
                images,
            } => {
                let provider = self.ai.read().unwrap().clone();
                let settings = self.ai_settings.read().unwrap().clone();
                let bus = self.bus.clone();
                // 收集当前会话的脱敏元信息（绝不把凭证放进上下文）。
                let mut ctx = jsh_ai::SessionContext::default();
                if let Some(sid) = context {
                    if let Some(info) = self.sessions.sessions().into_iter().find(|s| s.id == sid) {
                        if let Some(profile) = self
                            .store
                            .as_ref()
                            .and_then(|st| st.profile(info.profile_id))
                        {
                            ctx.host = profile.endpoint();
                            // OS 类型让模型能选对命令风格（PowerShell vs POSIX）。
                            ctx.os =
                                jsh_core::os_kind::normalize(profile.options.os_kind.as_deref())
                                    .to_string();
                            if ctx.os == jsh_core::os_kind::UNKNOWN {
                                ctx.os.clear();
                            }
                        }
                    }
                }
                // AI 访问策略前置闸门：命中主机/动作白名单失败时明确拒绝，
                // 绝不把被策略排除的主机信息发给 LLM。ai_prompt 本身是只读问答，
                // 因此只检查 ReadTerminal；写动作由 MCP/ToolPolicy 一侧处理。
                if !settings.access_policy.allows_host(&ctx.host) {
                    bus.publish(Event::Error {
                        request_id,
                        error: jsh_core::DomainError::user(format!(
                            "AI 访问策略阻止：主机 {} 不在允许的主机列表中",
                            if ctx.host.is_empty() {
                                "<无活动会话>"
                            } else {
                                &ctx.host
                            }
                        )),
                    });
                    return;
                }
                if !settings
                    .access_policy
                    .allows_action(&jsh_ai::AiAction::ReadTerminal)
                {
                    bus.publish(Event::Error {
                        request_id,
                        error: jsh_core::DomainError::user(
                            "AI 访问策略阻止：ReadTerminal 动作未被允许",
                        ),
                    });
                    return;
                }
                let ai_images: Vec<jsh_ai::ImageAttachment> = images
                    .into_iter()
                    .map(|img| jsh_ai::ImageAttachment {
                        mime_type: img.mime_type,
                        base64: img.base64,
                    })
                    .collect();
                let mut msgs = jsh_ai::ContextBuilder::build_with_images(&ctx, &text, ai_images);
                // 注入提示词预设 + 用户自定义附加系统提示。
                let preset_prompt = preset_system_prompt(&settings.prompt_preset);
                let extra_system = settings.system_prompt.trim();
                let mut combined_system = String::new();
                if !preset_prompt.is_empty() {
                    combined_system.push_str(preset_prompt);
                }
                if !extra_system.is_empty() {
                    if !combined_system.is_empty() {
                        combined_system.push_str("\n\n");
                    }
                    combined_system.push_str(extra_system);
                }
                if !combined_system.is_empty() {
                    match msgs.first_mut() {
                        Some(jsh_ai::ChatMessage::System(sys)) => {
                            sys.push_str("\n\n");
                            sys.push_str(&combined_system);
                        }
                        _ => msgs.insert(0, jsh_ai::ChatMessage::System(combined_system)),
                    }
                }
                // 自动工具调用：仅当设置开启且供应商声明支持时进入 Agent 循环；
                // 否则保持单轮问答行为。
                if settings.auto_tools.enabled && !provider.supports_tools() {
                    bus.publish(Event::Info {
                        message: format!(
                            "AI 供应商 {} 不支持工具调用，已按普通对话处理。",
                            provider.name()
                        ),
                    });
                }
                if settings.auto_tools.enabled && provider.supports_tools() {
                    self.start_ai_agent(
                        request_id,
                        context,
                        ctx.host.clone(),
                        msgs,
                        provider,
                        settings,
                    );
                    return;
                }
                let thinking_effort = settings.thinking_effort;
                // 单轮请求同样登记可取消的运行控制：否则「停止」按钮对默认
                // （未开启自动工具调用）的请求完全无效。
                let run = Arc::new(AiRunControl::new(context));
                self.ai_runs.lock().unwrap().insert(request_id, run.clone());
                let runs = self.ai_runs.clone();
                let cancel = run.cancel.clone();
                tokio::spawn(async move {
                    let failed = std::sync::atomic::AtomicBool::new(false);
                    let mut cancelled = false;
                    let req = jsh_ai::ChatRequest::text(msgs).with_thinking(thinking_effort);
                    let on_event = |ev: jsh_ai::StreamEvent| {
                        if cancel.is_cancelled() {
                            return;
                        }
                        match ev {
                            jsh_ai::StreamEvent::Thinking(text) => {
                                bus.publish(Event::AiThinking {
                                    request_id,
                                    session_id: context,
                                    text,
                                });
                            }
                            jsh_ai::StreamEvent::Token(token) => {
                                bus.publish(Event::AiToken {
                                    request_id,
                                    session_id: context,
                                    token,
                                });
                            }
                            jsh_ai::StreamEvent::Done => {}
                            jsh_ai::StreamEvent::ToolCall(call) => {
                                bus.publish(Event::Info {
                                    message: format!(
                                        "AI 提议调用工具 {}，但自动工具调用未开启，已忽略。",
                                        call.name
                                    ),
                                });
                            }
                            jsh_ai::StreamEvent::Error(e) => {
                                failed.store(true, std::sync::atomic::Ordering::Relaxed);
                                bus.publish(Event::Error {
                                    request_id,
                                    error: jsh_core::DomainError::protocol("ai", e),
                                });
                            }
                        }
                    };
                    let response = tokio::select! {
                        _ = cancel.cancelled() => {
                            cancelled = true;
                            Err(jsh_core::DomainError::Cancelled)
                        }
                        r = provider.chat_stream_live(&req, &on_event) => r,
                    };
                    let mut failed = failed.load(std::sync::atomic::Ordering::Relaxed);
                    match response {
                        Ok(()) => {}
                        Err(jsh_core::DomainError::Cancelled) => {}
                        Err(e) => {
                            failed = true;
                            bus.publish(Event::Error {
                                request_id,
                                error: e,
                            });
                        }
                    }
                    bus.publish(Event::AiDone {
                        request_id,
                        session_id: context,
                        reason: if cancelled {
                            "cancelled"
                        } else if failed {
                            "provider-error"
                        } else {
                            "completed"
                        }
                        .into(),
                    });
                    runs.lock().unwrap().remove(&request_id);
                });
            }
        }
    }

    pub(crate) async fn open_session(
        &self,
        profile_id: ProfileId,
        tab_id: jsh_core::TabId,
    ) -> jsh_core::Result<SessionId> {
        self.open_session_with_id(profile_id, tab_id, None, Vec::new(), None)
            .await
    }

    /// 建立新会话并在交互 shell 就绪后追加执行一条启动命令（进入容器 / 附加 tmux 等）。
    pub(crate) async fn open_session_with_command(
        &self,
        profile_id: ProfileId,
        tab_id: jsh_core::TabId,
        command: String,
    ) -> jsh_core::Result<SessionId> {
        self.open_session_with_id(profile_id, tab_id, None, vec![command], None)
            .await
    }

    /// 建立进入容器的 SSH 会话，并登记容器上下文供文件通道 / 原地重连复用。
    pub(crate) async fn open_session_with_container(
        &self,
        profile_id: ProfileId,
        tab_id: jsh_core::TabId,
        command: String,
        container: crate::host_targets::HostContainer,
    ) -> jsh_core::Result<SessionId> {
        let binding = ContainerBinding {
            container,
            command: command.clone(),
        };
        self.open_session_with_id(
            profile_id,
            tab_id,
            None,
            vec![command],
            Some(binding),
        )
        .await
    }

    /// `reuse` 为原地重连时复用的会话 id（见 [`AppRuntime::reconnect_in_place`]）。
    async fn open_session_with_id(
        &self,
        profile_id: ProfileId,
        tab_id: jsh_core::TabId,
        reuse: Option<SessionId>,
        extra_init_commands: Vec<String>,
        container: Option<ContainerBinding>,
    ) -> jsh_core::Result<SessionId> {
        self.open_session_with_id_notify(
            profile_id,
            tab_id,
            reuse,
            extra_init_commands,
            container,
            None,
        )
        .await
    }

    /// 供 MCP 建独立无头会话：在会话 id 注册完成（网络握手开始前）立即通过
    /// `sid_notify` 回传 sid，连接建立继续在后台进行；该会话不会成为 GUI 活动会话。
    pub(crate) async fn open_headless_session_notify(
        &self,
        profile_id: ProfileId,
        tab_id: jsh_core::TabId,
        sid_notify: Option<tokio::sync::oneshot::Sender<SessionId>>,
    ) -> jsh_core::Result<SessionId> {
        self.mark_headless_tab(tab_id);
        self.open_session_with_id_notify(
            profile_id,
            tab_id,
            None,
            Vec::new(),
            None,
            sid_notify,
        )
        .await
    }

    async fn open_session_with_id_notify(
        &self,
        profile_id: ProfileId,
        tab_id: jsh_core::TabId,
        reuse: Option<SessionId>,
        extra_init_commands: Vec<String>,
        container: Option<ContainerBinding>,
        sid_notify: Option<tokio::sync::oneshot::Sender<SessionId>>,
    ) -> jsh_core::Result<SessionId> {
        // 解析 profile 与凭证（标题用于自动补建标签）。
        // 不存在的 profile 必须明确报错，不能把 None 当作本地 shell 静默降级。
        let mut profile = self
            .store
            .as_ref()
            .and_then(|s| s.profile(profile_id))
            .ok_or_else(|| jsh_core::DomainError::user(format!("连接不存在: {profile_id}")))?;
        if profile.protocol == jsh_core::Protocol::Ssh && !extra_init_commands.is_empty() {
            // 仅在本次连接的内存副本上追加启动命令，不落库、不影响普通标签页。
            profile.options.init_commands.extend(extra_init_commands);
        }
        let title = profile.name.clone();
        let kind = match profile.protocol {
            jsh_core::Protocol::Rdp => jsh_core::TabKind::RdpView,
            jsh_core::Protocol::Vnc => jsh_core::TabKind::VncView,
            jsh_core::Protocol::Ssh => jsh_core::TabKind::Terminal,
            jsh_core::Protocol::Ftp => jsh_core::TabKind::FileManager,
            _ => jsh_core::TabKind::Terminal,
        };
        // 自动确保标签存在（GUI/MCP/smoke 发来的都是临时 TabId）——
        // 旧版直接 begin_connect 会因 tab 未注册报「目标标签不存在」。
        let sid = match self
            .sessions
            .begin_connect_with_tab_and_session(profile_id, tab_id, reuse, title, kind)
        {
            Ok(sid) => sid,
            Err(e) => {
                // begin_connect 失败时不会走到下方 remove，显式清掉无头 tab 标记避免泄漏。
                self.headless_tabs.remove(&tab_id.get());
                return Err(e);
            }
        };
        // 无头标记必须在任何事件发布之前生效，避免 MCP 会话的连接中状态/初始输出
        // 泄漏到 GUI 标签；同时把 MCP 默认会话指向它，但不改操作员活动会话。
        let is_headless = self.headless_tabs.remove(&tab_id.get()).is_some();
        if is_headless {
            self.headless_sessions.insert(sid);
            self.set_mcp_active_session(Some(sid));
        }
        if let Some(tx) = sid_notify {
            let _ = tx.send(sid);
        }
        if let Some(binding) = container {
            self.container_sessions.insert(sid, binding);
        }
        // 提前注册审计会话：RDP 受限管理员修改 / SSH 登录自动清理等服务端副作用
        // 在 SessionReady 之前就会写 commands.log，必须已有正确的主机与 IP 归属。
        let audit_addr = if profile.host.is_empty() {
            "127.0.0.1".to_string()
        } else {
            profile.endpoint()
        };
        self.audit.register_session(
            sid,
            profile.name.clone(),
            audit_addr.clone(),
            profile.options.privacy_mode,
        );
        if profile.options.login_cleanup {
            self.audit
                .log_cleanup_session_login(sid, &profile.name, &audit_addr);
        }
        // 让前端能看见“连接中”状态（重连时标签保持可见）。
        self.bus.publish(Event::SessionStateChanged {
            session_id: sid,
            state: SessionState::Connecting,
        });
        // 注册之后的所有步骤任何一个失败，都必须撤销这次会话骨架，否则
        // SessionManager 里会永久留下一个非 Disconnected 的幽灵会话，前端标签
        // 也永远等不到 session:closed（旧版缺陷，selftest 曾专门写清理函数绕过）。
        let setup: jsh_core::Result<()> = async {
            self.sessions.drive(sid, SessionEvent::AuthOk)?;
            // 路由规则：无 profile / Local → 本地演示 shell；Telnet/VNC/RDP → 真实连接。
            // SSH → 动态判断：profile 配了 host+port 就走真实 SSH，否则才降级本地演示。
            // 不能用启动时算一次的 self.local_only 判断 SSH，否则运行中新建 SSH profile
            // 后立即连接仍会被降级成本机 shell（E2E 实测 bug）。
            let protocol = profile.protocol;
            // SSH 是否降级为本地 shell：显式 --local，或该 profile 未配置 host/port
            // （演示 / 空 host 场景，smoke 走的就是 Local profile / 空 host）。
            let ssh_falls_back_local = if profile.protocol == Protocol::Ssh {
                self.local_only || profile.host.is_empty() || profile.port == 0
            } else {
                false
            };
            let use_local = match protocol {
                Protocol::Local => true,
                Protocol::Ssh => ssh_falls_back_local,
                Protocol::Telnet | Protocol::Vnc | Protocol::Rdp => false,
                // FTP/SMB 不经 EventBus OpenSession（由 commands 层直接建会话），此处仅兜底。
                Protocol::Ftp | Protocol::Smb => false,
            };

            if use_local {
                self.start_local(sid).await?;
            } else {
                match profile.protocol {
                    Protocol::Ssh => {
                        // 仅在内存副本上把代理密码引用换成真实密码；不回写落库 profile。
                        self.hydrate_proxy_password(&mut profile)?;
                        let creds = self.resolve_credentials(&profile)?;
                        self.start_ssh(sid, &profile, &creds).await?;
                    }
                    Protocol::Telnet => self.start_telnet(sid, &profile).await?,
                    Protocol::Vnc => {
                        let cred = self
                            .resolve_credentials(&profile)?
                            .into_iter()
                            .next()
                            .ok_or_else(|| jsh_core::DomainError::auth("VNC 需要至少一个凭证"))?;
                        self.start_vnc(sid, &profile, &cred).await?;
                    }
                    Protocol::Rdp => {
                        let cred = self
                            .resolve_credentials(&profile)?
                            .into_iter()
                            .next()
                            .ok_or_else(|| jsh_core::DomainError::auth("RDP 需要至少一个凭证"))?;
                        // 先完成可选的受限管理员配置，失败即中止 RDP（不带着必然失败的 hash 去连）。
                        self.prepare_rdp_restricted_admin(sid, &profile, &cred)
                            .await?;
                        self.start_rdp(sid, &profile, &cred).await?;
                    }
                    Protocol::Local => self.start_local(sid).await?,
                    Protocol::Ftp | Protocol::Smb => {
                        return Err(jsh_core::DomainError::user(
                            "该文件协议会话请从连接管理发起（不支持在此重连）",
                        ))
                    }
                }
            }

            // LOCAL 协议会话：本机 OS 也由后端自动探测（Windows 版本 / Linux 发行版），
            // 与 SSH 探测复用同一套「回写 profile + ProfileList 刷新」机制，失败不阻断连接。
            if protocol == Protocol::Local {
                self.spawn_local_os_probe(profile_id);
            }

            // SSH 真实会话连接成功后异步探测远端 OS；探测失败/超时仅记日志，
            // 绝不阻断 SessionReady 与终端交互。结果直接回写 profile（每次连接重新探测）。
            // 仅真实 SSH 会话（未降级为本地 shell）才探测远端 OS。
            if protocol == Protocol::Ssh && !ssh_falls_back_local {
                self.spawn_os_probe(sid, profile_id);
            }

            self.sessions.drive(sid, SessionEvent::Ready)?;
            self.sessions.drive(sid, SessionEvent::Activate)?;
            if !is_headless {
                // 无头 MCP 会话不得抢占操作员当前活动会话。
                self.set_active_synced(Some(sid)).await;
            }
            self.bus.publish(Event::SessionStateChanged {
                session_id: sid,
                state: SessionState::Active,
            });
            self.bus.publish(Event::SessionReady {
                session_id: sid,
                tab_id,
            });
            Ok(())
        }
        .await;
        if let Err(e) = setup {
            tracing::warn!("OpenSession 失败，清理会话骨架 sid={sid:?}: {e}");
            // close_session 会停止 pump、取消传输、移除 runtimes、推进状态机并
            // 发布 Disconnected；一步到位，避免半成品会话污染后续快照。
            // 容器上下文在失败后保留，供同一 sid 的重连重试继续进入容器。
            let container_binding = self
                .container_sessions
                .get(&sid)
                .map(|b| b.clone());
            self.close_session(sid).await;
            if let Some(binding) = container_binding {
                self.container_sessions.insert(sid, binding);
            }
            return Err(e);
        }
        Ok(sid)
    }

    /// 把 `ProxyConfig.password` 中形如 `jokershell:proxy:<id>` 的引用取回真实密码，
    /// 填入用于本次连接的 profile 内存副本。非引用（历史明文数据）原样保留；
    /// 引用但 keyring 缺失时清空密码而非把引用字符串当密码发出。
    /// 落库 profile 不受影响。
    fn hydrate_one_proxy(&self, proxy: &mut jsh_core::ProxyConfig) -> jsh_core::Result<()> {
        let Some(password) = proxy.password.as_deref() else {
            return Ok(());
        };
        if !password.starts_with(jsh_core::PROXY_PASSWORD_REF_PREFIX) {
            return Ok(());
        }
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| jsh_core::DomainError::storage("未启用持久化存储"))?;
        let r = CredentialRef::new(password);
        let cred = store
            .credential(&r)
            .map_err(|e| jsh_core::DomainError::storage(format!("读取代理密码失败: {e}")))?;
        proxy.password = match cred.secret {
            Secret::Password(pw) => Some(pw),
            _ => None,
        };
        Ok(())
    }

    fn hydrate_proxy_password(
        &self,
        profile: &mut jsh_core::ConnectionProfile,
    ) -> jsh_core::Result<()> {
        if let Some(proxy) = profile.options.proxy.as_mut() {
            self.hydrate_one_proxy(proxy)?;
        }
        for jh in &mut profile.options.jump_hosts {
            if let Some(proxy) = jh.proxy.as_mut() {
                self.hydrate_one_proxy(proxy)?;
            }
        }
        Ok(())
    }

    /// 解析 profile 的全部凭证（主凭证 + 附加凭证，按序）。
    fn resolve_credentials(
        &self,
        profile: &jsh_core::ConnectionProfile,
    ) -> jsh_core::Result<Vec<Credential>> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| jsh_core::DomainError::storage("未启用持久化存储"))?;
        let mut creds = Vec::new();
        for r in profile.credential_refs() {
            let c = store.credential(&r)?;
            creds.push(c);
        }
        Ok(creds)
    }

    async fn start_ssh(
        &self,
        sid: SessionId,
        profile: &jsh_core::ConnectionProfile,
        creds: &[Credential],
    ) -> jsh_core::Result<()> {
        // 跳板机引用凭证 resolver：JumpAuth::Ref(key) 从持久化凭证后端解析。
        // 内联 Agent/Password/PrivateKey 不经过这里；无 ref 时闭包不会被调用。
        let jump_store = self.store.clone();
        let jump_resolver = move |key: &str| -> Option<Credential> {
            let r = jsh_core::CredentialRef::new(key.to_string());
            jump_store.as_ref().and_then(|s| s.credential(&r).ok())
        };
        let mut ssh = SshSession::connect_multi_with_jump_resolver(
            profile,
            creds,
            100,
            30,
            self.verifier.clone(),
            // 隐私模式下禁止 agent forwarding：远端可枚举本机 agent 的公钥及 comment，
            // 这是比 banner 更稳定的指纹，会直接抵消随机化客户端标识的效果。
            self.agent_forwarding() && !profile.options.privacy_mode,
            &jump_resolver,
        )
        .await?;
        // 认证结果上报（方式 + 身份描述，供 UI 展示）。
        let report = &ssh.auth_report;
        self.bus.publish(Event::AuthReport {
            session_id: sid,
            method: report.method.to_string(),
            detail: report.detail.clone(),
        });
        let writer = ssh.writer();
        let grid = Arc::new(Mutex::new(TerminalGrid::new(100, 30)));
        // 端口转发器：L/R/D 真实数据通道（jsh-forward）。
        let forwarder = jsh_forward::Forwarder::new(&ssh);
        let ssh_handle = ssh.client_handle();
        // SFTP 子系统改为后台并行初始化：不阻塞 SessionReady 与终端首屏。
        // 文件面板等首次操作通过 ensure_sftp 等待初始化完成；失败只记 warn。
        let sftp_slot = SftpSlot::lazy();
        if !self.container_sessions.contains_key(&sid) {
            let slot = sftp_slot.clone();
            let handle = ssh_handle.clone();
            tokio::spawn(async move {
                let _ = slot.ensure(Some(handle)).await;
            });
        }
        let mut events = ssh.take_event_stream();
        let bus = self.bus.clone();
        let grid_for_task = grid.clone();
        let recorder = self.recorder.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_for_task = alive.clone();
        // 监控采集任务：在独立 exec 通道上执行只读 /proc 命令，采远端的真实指标。
        // clone 的 ssh_handle 不维持连接本身；alive 为 false 时任务自行退出（见 close_session）。
        let alive_for_metrics = alive.clone();
        let ssh_handle_for_metrics = ssh_handle.clone();
        crate::metrics::spawn_ssh_session_metrics(sid, ssh_handle_for_metrics, alive_for_metrics);

        // 服务端自动清理（登录即清）：认证成功瞬间 wtmp/lastlog/auth.log 已写入本次
        // 登录记录——必须在连接存活时立即擦掉，而不是等退出再清（异常断开：网络断、
        // 被踢、进程崩时连接已死，exec 通道开不了，一次都清不了）。与监控采集一样走
        // 独立 exec 通道，不阻塞终端 ready；best-effort：设置关闭/无 root/NOPASSWD/
        // 超时都只记日志。退出路径（commands::close_session）保留幂等二次清理，
        // 覆盖会话期间 sudo 等新产生的 auth 行。
        {
            let bus_for_cleanup = self.bus.clone();
            let store_for_cleanup = self.store.clone();
            let audit_for_cleanup = self.audit.clone();
            let ssh_handle_for_cleanup = ssh_handle.clone();
            let sid_for_cleanup = sid;
            // 连接级「登录即清」优先于全局「会话结束清理」设置。
            let login_cleanup_for_cleanup = profile.options.login_cleanup;
            tokio::spawn(async move {
                crate::runtime::run_login_auto_cleanup(
                    bus_for_cleanup,
                    store_for_cleanup.as_deref(),
                    audit_for_cleanup,
                    ssh_handle_for_cleanup,
                    sid_for_cleanup,
                    login_cleanup_for_cleanup,
                )
                .await;
            });
        }

        // 读任务：持续 pump，数据写入网格并发布 TerminalOutput / cwd / 命令块。
        // 远端 DSR（\x1b[6n）随数据透传到前端 xterm.js，由前端自行应答并经
        // terminal_input 写回；Rust 不抢答（详见 jsh-pty / jsh-ssh 说明）。
        // Zmodem（rz/sz）需要完整状态机拦截字节流，本架构不支持，文件传输走 SFTP/FTP 面板。
        let read_task = tokio::spawn(async move {
            let mut last_cwd: Option<String> = None;
            loop {
                if !alive_for_task.load(Ordering::Relaxed) {
                    tracing::debug!("SSH 读取任务结束：会话已关闭 sid={sid:?}");
                    break;
                }
                tokio::select! {
                    ev = events.recv() => {
                        let Some(ev) = ev else {
                            tracing::warn!("SSH 读取任务结束：事件流关闭 sid={sid:?}");
                            break;
                        };
                        match ev {
                            jsh_ssh::SshEvent::Data(bytes) => {
                                {
                                    let mut g = grid_for_task.lock().await;
                                    g.advance(&bytes);
                                    let detected = g
                                        .cwd
                                        .clone()
                                        .or_else(|| detect_cwd_from_prompt(&bytes));
                                    if let Some(cwd) = detected {
                                        if last_cwd.as_deref() != Some(cwd.as_str()) {
                                            last_cwd = Some(cwd.clone());
                                            bus.publish(Event::ShellCwdChanged {
                                                session_id: sid,
                                                path: cwd,
                                            });
                                        }
                                    }
                                    if let Some(block) = g.command_blocks.last() {
                                        bus.publish(Event::CommandBlock {
                                            session_id: sid,
                                            marker: block.marker.clone(),
                                        });
                                    }
                                }
                                // 会话录像：仅在用户显式开启时追加原始字节。
                                recorder.record(sid, &bytes);
                                bus.publish(Event::TerminalOutput {
                                    session_id: sid,
                                    chunk: bytes,
                                });
                            }
                            jsh_ssh::SshEvent::Closed => {
                                tracing::warn!("SSH 读取任务结束：远端关闭 channel sid={sid:?}");
                                break;
                            }
                            _ => {}
                        }
                    }
                    _ = async {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                            if !alive_for_task.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                    } => {
                        tracing::debug!("SSH 读取任务结束：会话被主动关闭 sid={sid:?}");
                        break;
                    }
                    res = ssh.pump() => {
                        // pump 每收到「一条」channel 消息就返回一次：
                        // Ok(true) 表示还有后续数据，必须继续循环（否则第一条提示符后
                        // 就不再 pump，远端响应永远读不回来，表现为「终端命令执行不了」）。
                        // 只有 Ok(false)/Err（channel 关闭）才退出。
                        match res {
                            Ok(true) => continue,
                            Ok(false) => {
                                tracing::warn!("SSH 读取任务结束：channel 已关闭 sid={sid:?}");
                                break;
                            }
                            Err(e) => {
                                tracing::warn!("SSH 读取任务结束：读取失败 {e} sid={sid:?}");
                                break;
                            }
                        }
                    }
                }
            }
            // 远端断开 / 读取失败：标记死亡，由 reap_dead_sessions 统一收尾
            // （关闭会话、发 Disconnected、清活动会话）。
            alive_for_task.store(false, Ordering::Relaxed);
        });

        self.runtimes.insert(
            sid,
            SessionRuntime {
                grid,
                local_rx: None,
                write: SessionWriter::Ssh(writer),
                sftp: sftp_slot,
                telnet: None,
                vnc: None,
                vnc_cancel: None,
                rdp_input_tx: None,
                rdp_cancel: None,
                abort_handles: vec![read_task.abort_handle()],
                alive,
                forwarder: Some(Arc::new(forwarder)),
                ssh_handle: Some(ssh_handle),
                forward_handles: std::collections::HashMap::new(),
            },
        );
        Ok(())
    }

    /// 在 SSH 会话插入 runtimes 之后启动后台 OS 探测（非阻塞）。
    /// 只从 runtimes 里取出 russh 句柄与 store 的 Arc，不持有 &self，避免克隆整个运行时。
    fn spawn_os_probe(&self, sid: SessionId, profile_id: ProfileId) {
        let Some(store) = self.store.clone() else {
            tracing::debug!("OS 探测跳过：未启用持久化存储");
            return;
        };
        let handle = self.runtimes.get(&sid).and_then(|rt| match &rt.write {
            SessionWriter::Ssh(_) => rt.ssh_handle.clone(),
            _ => None,
        });
        let Some(handle) = handle else {
            tracing::debug!("OS 探测跳过：会话 {sid} 无 SSH 句柄");
            return;
        };
        // 事件总线句柄随任务移动，用于回写成功后通知前端刷新连接列表。
        let bus = self.bus.clone();
        tokio::spawn(async move {
            let kind = probe_remote_os_kind(&handle).await;
            let Some(kind) = kind else {
                tracing::debug!("OS 探测未识别（sid={sid}），保持 unknown");
                return;
            };
            let Some(mut profile) = store.profile(profile_id) else {
                tracing::debug!("OS 探测结果丢弃：profile {profile_id} 已不存在");
                return;
            };
            if profile.options.os_kind.as_deref() == Some(kind.as_str()) {
                return;
            }
            let previous = profile.options.os_kind.clone().unwrap_or_default();
            // SSH 每次连接都重新探测，结果权威：直接覆盖旧的 unknown / 旧探测值。
            profile.options.os_kind = Some(kind.to_string());
            if let Err(e) = store.upsert_profile(&profile) {
                tracing::warn!("OS 探测结果回写失败（sid={sid}）: {e}");
            } else {
                tracing::debug!("OS 探测完成（sid={sid}）: {previous:?} -> {kind}");
                // 仅在回写成功后发布刷新事件（探测失败/未知/未变更时不发，避免无意义刷新）。
                // 事件桥会把 ProfileList 转成前端 "profiles:changed"。
                bus.publish(Event::ProfileList {
                    profiles: store.profiles(),
                });
            }
        });
    }

    /// LOCAL 会话建立后异步探测本机 OS，复用 SSH 探测的回写 + ProfileList 刷新机制。
    /// 探测走 std::process::Command（阻塞 IO），放到 blocking 线程池，绝不卡住事件循环。
    fn spawn_local_os_probe(&self, profile_id: ProfileId) {
        let Some(store) = self.store.clone() else {
            tracing::debug!("本机 OS 探测跳过：未启用持久化存储");
            return;
        };
        let bus = self.bus.clone();
        tokio::spawn(async move {
            let kind = match tokio::task::spawn_blocking(detect_local_os_kind).await {
                Ok(kind) => kind,
                Err(e) => {
                    tracing::debug!("本机 OS 探测任务失败: {e}");
                    None
                }
            };
            let Some(kind) = kind else {
                tracing::debug!("本机 OS 探测未识别（profile={profile_id}），保持 unknown");
                return;
            };
            let Some(mut profile) = store.profile(profile_id) else {
                tracing::debug!("本机 OS 探测结果丢弃：profile {profile_id} 已不存在");
                return;
            };
            if profile.options.os_kind.as_deref() == Some(kind.as_str()) {
                return;
            }
            let previous = profile.options.os_kind.clone().unwrap_or_default();
            profile.options.os_kind = Some(kind.clone());
            if let Err(e) = store.upsert_profile(&profile) {
                tracing::warn!("本机 OS 探测结果回写失败（profile={profile_id}）: {e}");
            } else {
                tracing::debug!("本机 OS 探测完成（profile={profile_id}）: {previous:?} -> {kind}");
                // 与 SSH 探测一致：仅回写成功后发布，事件桥转成前端 "profiles:changed"。
                bus.publish(Event::ProfileList {
                    profiles: store.profiles(),
                });
            }
        });
    }

    async fn start_telnet(
        &self,
        sid: SessionId,
        profile: &jsh_core::ConnectionProfile,
    ) -> jsh_core::Result<()> {
        let mut session = TelnetSession::connect(&profile.host, profile.port, (100, 30)).await?;
        let writer = session.writer();
        let grid = Arc::new(Mutex::new(TerminalGrid::new(100, 30)));
        let alive = Arc::new(AtomicBool::new(true));
        let alive_for_task = alive.clone();

        let bus = self.bus.clone();
        let grid_for_task = grid.clone();
        let recorder = self.recorder.clone();
        let read_task = tokio::spawn(async move {
            let mut last_cwd: Option<String> = None;
            loop {
                if !alive_for_task.load(Ordering::Relaxed) {
                    break;
                }
                tokio::select! {
                    res = session.read_chunk() => {
                        match res {
                            Ok(data) => {
                                if data.is_empty() {
                                    continue;
                                }
                                {
                                    let mut g = grid_for_task.lock().await;
                                    g.advance(&data);
                                    let detected = g
                                        .cwd
                                        .clone()
                                        .or_else(|| detect_cwd_from_prompt(&data));
                                    if let Some(cwd) = detected {
                                        if last_cwd.as_deref() != Some(cwd.as_str()) {
                                            last_cwd = Some(cwd.clone());
                                            bus.publish(Event::ShellCwdChanged {
                                                session_id: sid,
                                                path: cwd,
                                            });
                                        }
                                    }
                                }
                                recorder.record(sid, &data);
                                bus.publish(Event::TerminalOutput {
                                    session_id: sid,
                                    chunk: data,
                                });
                            }
                            Err(_) => break, // 连接关闭
                        }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {
                        let _ = session.keepalive_if_idle().await;
                    }
                }
            }
            alive_for_task.store(false, Ordering::Relaxed);
        });

        self.runtimes.insert(
            sid,
            SessionRuntime {
                grid,
                local_rx: None,
                write: SessionWriter::Telnet(writer),
                sftp: SftpSlot::unavailable(),
                telnet: None,
                vnc: None,
                vnc_cancel: None,
                rdp_input_tx: None,
                rdp_cancel: None,
                abort_handles: vec![read_task.abort_handle()],
                alive,
                forwarder: None,
                ssh_handle: None,
                forward_handles: std::collections::HashMap::new(),
            },
        );
        Ok(())
    }

    async fn start_vnc(
        &self,
        sid: SessionId,
        profile: &jsh_core::ConnectionProfile,
        cred: &Credential,
    ) -> jsh_core::Result<()> {
        // 凭证 → VNC 认证参数：vnc_username_auth 时提供用户名+密码（VeNCrypt Plain），
        // 否则仅密码（VNC Auth DES 挑战）。
        let password = match &cred.secret {
            Secret::Password(p) => Some(p.clone()),
            _ => None,
        };
        let vnc_creds = VncCredentials {
            username: if profile.options.vnc_username_auth {
                Some(cred.username.clone())
            } else {
                None
            },
            password,
        };
        // 旧版本未保存该字段（空串）沿用历史默认 AcceptAny；显式 systemRoots 才严格校验；
        // 支持 pinned（固定证书 PEM）与 acceptAny/systemRoots。
        let tls_policy = build_vnc_tls_policy(
            &profile.options.vnc_tls_policy,
            profile
                .options
                .extra
                .get(VNC_PINNED_PEM_EXTRA)
                .map(String::as_str)
                .unwrap_or(""),
        )
        .map_err(jsh_core::DomainError::user)?;
        let mut client = VncClient::connect_with_policy(
            &profile.host,
            profile.port,
            &vnc_creds,
            tls_policy.clone(),
        )
        .await
        .map_err(|e| vnc_connect_error_hint(e, &tls_policy))?;
        // 读写分离：输入走无锁 VncWriter，读循环独占 VncClient，彻底消除操作卡顿。
        let vnc_cancel = client.cancel_handle();
        let vnc_writer = client.detach_writer();
        client.request_full_update().await?;
        let (width, height) = client.size();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_for_task = alive.clone();
        // 帧率上限来自设置（默认 30fps）：节流间隔 = 1000/fps。
        let frame_interval =
            std::time::Duration::from_millis(u64::from(1000 / self.gfx_spec().fps.max(1)));

        let bus = self.bus.clone();
        let cancel_for_task = vnc_cancel.clone();
        let read_task = tokio::spawn(async move {
            let mut last_emit = tokio::time::Instant::now() - std::time::Duration::from_secs(1);
            let mut pending_dirty = false;
            let flush_frame = |client: &mut VncClient,
                               bus: &EventBus,
                               last_emit: &mut tokio::time::Instant,
                               pending_dirty: &mut bool| {
                if let Some((x, y, w, h)) = client.take_dirty() {
                    // 取脏矩形与帧缓冲范围的交集，宽高/stride 必须与 rgba_rect 实际数据匹配。
                    let fw = client.framebuffer.width as usize;
                    let fh = client.framebuffer.height as usize;
                    let x0 = (x as usize).min(fw);
                    let y0 = (y as usize).min(fh);
                    let cw = (w as usize).min(fw.saturating_sub(x0));
                    let ch = (h as usize).min(fh.saturating_sub(y0));
                    if cw > 0 && ch > 0 {
                        let (x0, y0, cw, ch) = (x0 as u16, y0 as u16, cw as u16, ch as u16);
                        let rgba = client.framebuffer.rgba_rect(x0, y0, cw, ch);
                        bus.publish(Event::FrameUpdated {
                            session_id: sid,
                            left: x0,
                            top: y0,
                            width: cw,
                            height: ch,
                            stride: cw.saturating_mul(4),
                            fb_width: fw as u16,
                            fb_height: fh as u16,
                            rgba,
                            at_ms: 0,
                        });
                        *last_emit = tokio::time::Instant::now();
                    }
                }
                *pending_dirty = false;
            };
            let drain_clipboard = |client: &mut VncClient, bus: &EventBus| {
                while let Some(text) = client.take_clipboard() {
                    // 复用 RDP 剪贴板事件：桌面层按 sid 过滤并写入本机剪贴板。
                    bus.publish(Event::RdpClipboard {
                        session_id: sid,
                        text,
                    });
                }
            };
            loop {
                if !alive_for_task.load(Ordering::Relaxed) || cancel_for_task.is_cancelled() {
                    break;
                }
                if pending_dirty {
                    let deadline = last_emit + frame_interval;
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(deadline) => {
                            flush_frame(&mut client, &bus, &mut last_emit, &mut pending_dirty);
                            continue;
                        }
                        res = client.read_update() => {
                            match res {
                                Ok(_) => {
                                    pending_dirty = true;
                                    drain_clipboard(&mut client, &bus);
                                    if last_emit.elapsed() >= frame_interval {
                                        flush_frame(&mut client, &bus, &mut last_emit, &mut pending_dirty);
                                    }
                                    let _ = client.request_incremental_update().await;
                                }
                                Err(e) => {
                                    if cancel_for_task.is_cancelled()
                                        || !alive_for_task.load(Ordering::Relaxed)
                                    {
                                        break;
                                    }
                                    tracing::warn!("VNC 读循环退出 (sid={sid:?}): {e}");
                                    break;
                                }
                            }
                        }
                    }
                } else {
                    match client.read_update().await {
                        Ok(_) => {
                            pending_dirty = true;
                            drain_clipboard(&mut client, &bus);
                            if last_emit.elapsed() >= frame_interval {
                                flush_frame(&mut client, &bus, &mut last_emit, &mut pending_dirty);
                            }
                            let _ = client.request_incremental_update().await;
                        }
                        Err(e) => {
                            if cancel_for_task.is_cancelled()
                                || !alive_for_task.load(Ordering::Relaxed)
                            {
                                break;
                            }
                            tracing::warn!("VNC 读循环退出 (sid={sid:?}): {e}");
                            break;
                        }
                    }
                }
            }
            // 取消/关闭时主动丢弃 client，立即关闭底层 TCP/TLS socket。
            drop(client);
            alive_for_task.store(false, Ordering::Relaxed);
        });

        self.runtimes.insert(
            sid,
            SessionRuntime {
                grid: Arc::new(Mutex::new(TerminalGrid::new(80, 25))),
                local_rx: None,
                write: SessionWriter::Graphics,
                sftp: SftpSlot::unavailable(),
                telnet: None,
                vnc: Some(vnc_writer),
                vnc_cancel: Some(vnc_cancel),
                rdp_input_tx: None,
                rdp_cancel: None,
                abort_handles: vec![read_task.abort_handle()],
                alive,
                forwarder: None,
                ssh_handle: None,
                forward_handles: std::collections::HashMap::new(),
            },
        );
        let _ = (width, height);
        Ok(())
    }

    /// RDP NT hash 连接前的可选步骤：经 SMB 445 + MS-RRP 查询/启用受限管理员。
    ///
    /// 只在 profile 显式勾选（`extra["auto_enable_restricted_admin"]="1"`）时执行；
    /// 失败会中止 RDP 会话并给出可操作提示，成功/零改动都写 `commands.log`。
    async fn prepare_rdp_restricted_admin(
        &self,
        sid: SessionId,
        profile: &jsh_core::ConnectionProfile,
        cred: &Credential,
    ) -> jsh_core::Result<()> {
        let Some(target) = rdp_restricted_admin_target(profile, cred)? else {
            return Ok(());
        };
        let fail = |msg: String| {
            jsh_core::DomainError::user(format!(
                "自动启用受限管理员失败：{msg}。可取消勾选后重试，或在 SMB 文件面板手动启用"
            ))
        };
        self.bus.publish(Event::Info {
            message: format!("连接前检查受限管理员：{}:445", target.host),
        });
        let status = match jsh_smb::restricted_admin_status(&target).await {
            Ok(v) => v,
            Err(e) => {
                let detail = format!("查询失败：{e}");
                self.audit
                    .log_server_change(sid, "rdp-auto-enable-restricted-admin", &detail);
                return Err(fail(detail));
            }
        };
        if status == jsh_smb::RamStatus::Enabled {
            self.audit.log_server_change(
                sid,
                "rdp-auto-enable-restricted-admin",
                "查询：已启用，零改动",
            );
            self.bus.publish(Event::Info {
                message: "受限管理员已启用，继续 RDP 连接".into(),
            });
            return Ok(());
        }
        let outcome = match jsh_smb::enable_restricted_admin(&target).await {
            Ok(v) => v,
            Err(e) => {
                let detail = format!("写入失败：{e}");
                self.audit
                    .log_server_change(sid, "rdp-auto-enable-restricted-admin", &detail);
                return Err(fail(detail));
            }
        };
        let detail = format!(
            "{}\\{}: {} -> {}（写入后回读验证）",
            jsh_smb::LSA_SUBKEY,
            jsh_smb::VALUE_NAME,
            outcome.before.label(),
            outcome.after.label()
        );
        self.audit
            .log_server_change(sid, "rdp-auto-enable-restricted-admin", &detail);
        self.bus.publish(Event::Info {
            message: format!("受限管理员已启用（{detail}），继续 RDP 连接"),
        });
        Ok(())
    }

    async fn start_rdp(
        &self,
        sid: SessionId,
        profile: &jsh_core::ConnectionProfile,
        cred: &Credential,
    ) -> jsh_core::Result<()> {
        let secret = match &cred.secret {
            Secret::Password(p) => jsh_rdp::client::RdpSecret::Password(p.clone()),
            Secret::NtHash(h) => jsh_rdp::client::RdpSecret::NtHash(h.clone()),
            _ => {
                return Err(jsh_core::DomainError::auth(
                    "RDP 需要密码或 NT hash 凭证（不支持私钥/agent）",
                ));
            }
        };
        // 输入队列留足余量：鼠标移动等高频事件若灌满队列，会挤掉后续的按钮/键盘输入。
        let (input_tx, input_rx) = mpsc::channel(512);
        // 帧事件队列：app 层每帧要做 b64 编码 + IPC 推送，消费速度可能慢于服务端出帧；
        // 容量小 + 客户端 blocking_send 会卡死 RDP 会话循环、饿死输入。客户端已改 try_send。
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        // RDP 共享目录（驱动器重定向）：设置页保存后下次连接生效。
        // 默认关闭 + 只读；目录解析失败只提示，不阻断 RDP 会话本身。
        let share_settings = {
            let guard = self
                .gfx
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.0.rdp_share.clone()
        };
        let share_config = jsh_rdp::rdpdr::RdpShareConfig {
            enabled: share_settings.enabled,
            directory: share_settings.directory.clone(),
            read_only: share_settings.read_only,
        };
        let share = match share_config.resolve(&self.data_dir) {
            Ok(share) => share,
            Err(e) => {
                tracing::warn!("RDP 共享目录不可用: {e}");
                self.bus.publish(Event::Info {
                    message: format!("RDP 共享目录不可用：{e}"),
                });
                None
            }
        };
        // 会话规格：profile 的连接级覆盖（分辨率/帧率）优先，空值回退全局设置。
        let spec = self.gfx_spec_for_profile(profile);
        tracing::info!(
            "RDP 会话规格: {}x{} @{}fps（连接级覆盖: resolution={:?} fps={:?}）",
            spec.width,
            spec.height,
            spec.fps,
            jsh_core::rdp_resolution_override(profile),
            jsh_core::rdp_fps_override(profile)
        );
        let params = jsh_rdp::client::RdpClientParams {
            host: profile.host.clone(),
            port: profile.port,
            username: cred.username.clone(),
            secret,
            domain: Some(profile.options.domain.clone()).filter(|d| !d.is_empty()),
            // 分辨率：连接级覆盖 > 全局设置（默认 1600×900；跟随窗口用前端上报尺寸）。
            width: spec.width,
            height: spec.height,
            color_depth_bits: profile.options.color_depth.bits(),
            decode_policy: jsh_rdp::gfx::DecodePolicy::from_setting(&self.gfx_decode()),
            share,
            input_rx,
            event_tx: ev_tx,
        };

        // 依据 profile 的 extra 选项构建 RDP 连接选项（TLS 策略/最低版本/安全层回退/剪贴板文件），
        // 并注入取消令牌：即使输入队列已满也能可靠中断连接与重激活等待。
        let mut rdp_options = jsh_rdp::RdpConnectOptions::from_profile(profile);
        let rdp_cancel = jsh_rdp::RdpCancelToken::new();
        rdp_options.cancel_token = Some(rdp_cancel.clone());

        let alive = Arc::new(AtomicBool::new(true));
        let alive_for_relay = alive.clone();
        let alive_for_client = alive.clone();
        let bus_client = self.bus.clone();
        // 会话终止时必须同步关闭状态机与运行时条目：否则 UI 仍显示「已连接」、
        // 画面停在最后一帧，用户继续点击只会被静默丢弃（表现为「点不动」）。
        let sessions_client = self.sessions.clone();
        let active_client = self.active.clone();
        let shared_active_client = self.shared_active();
        // RDP 客户端任务（内部 spawn_blocking）。
        let client_task = tokio::spawn(async move {
            if let Err(e) =
                jsh_rdp::client::run_client_with_options(params, rdp_options).await
            {
                tracing::error!("RDP 会话失败: {e}");
                // 标记死亡：周期 reap 会移除运行时条目并释放录像句柄。
                alive_for_client.store(false, Ordering::Relaxed);
                let _ = sessions_client.close(sid);
                clear_active_if_match_async_with_shared(
                    &active_client,
                    shared_active_client,
                    sid,
                )
                .await;
                bus_client.publish(Event::SessionStateChanged {
                    session_id: sid,
                    state: jsh_core::SessionState::Disconnected,
                });
                bus_client.publish(Event::Error {
                    request_id: 0,
                    error: e,
                });
            }
        });
        // 事件转发任务：RdpEvent → FrameUpdated / Info。
        let bus_relay = self.bus.clone();
        let sessions_relay = self.sessions.clone();
        let active_relay = self.active.clone();
        let shared_active_relay = self.shared_active();
        let relay_task = tokio::spawn(async move {
            // 诊断（JSH_RDP_LATENCY）：帧从 RDP 产生到 relay 收到的队列等待与吞吐，
            // 按 1 秒窗口聚合；at_ms 由 jsh-rdp 在产出帧时打上。
            let latency_diag = rdp_latency_diag();
            let mut stat_window = std::time::Instant::now();
            let mut stat_frames = 0u32;
            let mut stat_bytes = 0u64;
            let mut stat_wait_sum = 0u128;
            let mut stat_wait_max = 0u64;
            while let Some(ev) = ev_rx.recv().await {
                if !alive_for_relay.load(Ordering::Relaxed) {
                    break;
                }
                match ev {
                    jsh_rdp::client::RdpEvent::Frame {
                        rect,
                        stride,
                        fb_width,
                        fb_height,
                        rgba,
                        at_ms,
                    } => {
                        if latency_diag {
                            stat_frames += 1;
                            stat_bytes += rgba.len() as u64;
                            if at_ms > 0 {
                                let wait = now_epoch_ms().saturating_sub(at_ms);
                                stat_wait_sum += u128::from(wait);
                                stat_wait_max = stat_wait_max.max(wait);
                            }
                            let elapsed = stat_window.elapsed();
                            if elapsed >= std::time::Duration::from_secs(1) {
                                let secs = elapsed.as_secs_f64();
                                tracing::info!(
                                    "[LATENCY] RDP 帧 n={} {:.1} fps {:.1} MB/s 队列等待 avg={:.1}ms max={}ms",
                                    stat_frames,
                                    f64::from(stat_frames) / secs,
                                    stat_bytes as f64 / secs / 1_048_576.0,
                                    if stat_frames > 0 {
                                        stat_wait_sum as f64 / f64::from(stat_frames)
                                    } else {
                                        0.0
                                    },
                                    stat_wait_max
                                );
                                stat_window = std::time::Instant::now();
                                stat_frames = 0;
                                stat_bytes = 0;
                                stat_wait_sum = 0;
                                stat_wait_max = 0;
                            }
                        }
                        bus_relay.publish(Event::FrameUpdated {
                            session_id: sid,
                            left: rect.0,
                            top: rect.1,
                            width: rect.2,
                            height: rect.3,
                            stride,
                            // 显式帧缓冲尺寸：不再用 rect 边界推断（EGFX/分辨率变化时偏小）。
                            fb_width,
                            fb_height,
                            rgba,
                            at_ms,
                        });
                    }
                    jsh_rdp::client::RdpEvent::PointerPosition { .. } => {}
                    jsh_rdp::client::RdpEvent::ClipboardText(text) => {
                        bus_relay.publish(Event::RdpClipboard {
                            session_id: sid,
                            text,
                        });
                    }
                    jsh_rdp::client::RdpEvent::Info(message) => {
                        bus_relay.publish(Event::Info { message });
                    }
                    jsh_rdp::client::RdpEvent::FilesReceived { dir } => {
                        // 远端复制的文件/目录已落到受限临时目录：写回本机文件剪贴板（保留顶层目录结构），
                        // 用户可直接在资源管理器粘贴或拖出；失败时保留目录并提供打开入口。
                        let files = crate::clipboard_files::collect_top_level_entries(&dir);
                        let (copied, error) = if files.is_empty() {
                            (0u32, Some("目录为空或不可读".to_string()))
                        } else {
                            match crate::clipboard_files::write_files(&files) {
                                Ok(n) => (n as u32, None),
                                Err(e) => (0, Some(e)),
                            }
                        };
                        bus_relay.publish(Event::RdpFilesReceived {
                            session_id: sid,
                            dir,
                            files,
                            copied,
                            error,
                        });
                    }
                    jsh_rdp::client::RdpEvent::Terminated(msg) => {
                        bus_relay.publish(Event::Info {
                            message: format!("RDP 会话结束: {msg}"),
                        });
                        // 关键：通知前端会话已断开（标签状态、冻结画面、输入禁用都靠它）。
                        // 不发布的话界面会一直停在「已连接」，用户点击只会被丢弃。
                        let _ = sessions_relay.close(sid);
                        clear_active_if_match_async_with_shared(
                            &active_relay,
                            shared_active_relay,
                            sid,
                        )
                        .await;
                        alive_for_relay.store(false, Ordering::Relaxed);
                        bus_relay.publish(Event::SessionStateChanged {
                            session_id: sid,
                            state: jsh_core::SessionState::Disconnected,
                        });
                        break;
                    }
                }
            }
        });

        self.runtimes.insert(
            sid,
            SessionRuntime {
                grid: Arc::new(Mutex::new(TerminalGrid::new(80, 25))),
                local_rx: None,
                write: SessionWriter::Graphics,
                sftp: SftpSlot::unavailable(),
                telnet: None,
                vnc: None,
                vnc_cancel: None,
                rdp_input_tx: Some(input_tx),
                rdp_cancel: Some(rdp_cancel),
                abort_handles: vec![
                    client_task.abort_handle(),
                    relay_task.abort_handle(),
                ],
                alive,
                forwarder: None,
                ssh_handle: None,
                forward_handles: std::collections::HashMap::new(),
            },
        );
        Ok(())
    }

    async fn start_local(&self, sid: SessionId) -> jsh_core::Result<()> {
        tracing::info!("start_local: sid={sid:?} shell={}", self.shell);
        let mut pty = PtySession::spawn(&self.shell, &[], 100, 30)?;
        let rx = pty.start_reader()?;
        let grid = Arc::new(Mutex::new(TerminalGrid::new(100, 30)));
        let alive = Arc::new(AtomicBool::new(true));
        // LOCAL 会话也发带 sid 的 metrics（sysinfo 本机指标），与 SSH 会话走同一契约。
        let alive_for_metrics = alive.clone();
        self.runtimes.insert(
            sid,
            SessionRuntime {
                grid,
                local_rx: Some(rx),
                write: SessionWriter::Local(Arc::new(Mutex::new(pty))),
                sftp: SftpSlot::unavailable(),
                telnet: None,
                vnc: None,
                vnc_cancel: None,
                rdp_input_tx: None,
                rdp_cancel: None,
                abort_handles: Vec::new(),
                alive,
                forwarder: None,
                ssh_handle: None,
                forward_handles: std::collections::HashMap::new(),
            },
        );
        crate::metrics::spawn_local_session_metrics(sid, alive_for_metrics);
        Ok(())
    }

    /// 串口会话：打开串口 → 注册会话骨架 → spawn 读任务把字节作为 TerminalOutput 发布。
    /// 前端从 `session:ready` 事件拿 sid，之后用 terminal_input/close_session 操作同一会话。
    pub async fn connect_serial(
        &self,
        config: &SerialConfig,
        title: Option<&str>,
    ) -> jsh_core::Result<SessionId> {
        self.connect_serial_with_headless(config, title, false).await
    }

    /// 串口会话（headless=true 时用于 MCP 独立会话：不进入 GUI、不改变操作员活动会话）。
    pub(crate) async fn connect_serial_with_headless(
        &self,
        config: &SerialConfig,
        title: Option<&str>,
        headless: bool,
    ) -> jsh_core::Result<SessionId> {
        config.validate()?;
        // 优先复用前端为串口创建的 profile（kind=6 → Local + extra.serial_port 标记），
        // 让会话列表显示用户起的名字；没有时用一次性内存 profile。
        let profile = self
            .store
            .as_ref()
            .and_then(|s| {
                s.profiles().into_iter().find(|p| {
                    p.options
                        .extra
                        .get("serial_port")
                        .map(|v| v == &config.port)
                        .unwrap_or(false)
                })
            })
            .unwrap_or_else(|| {
                jsh_core::ConnectionProfile::new(
                    title.unwrap_or("Serial"),
                    Protocol::Local,
                    config.port.clone(),
                    0,
                )
            });
        let profile_id = profile.id;
        let tab_title = title.unwrap_or(&profile.name).to_string();
        let tab_id = jsh_core::TabId::next();
        let sid = self.sessions.begin_connect_with_tab(
            profile_id,
            tab_id,
            tab_title,
            TabKind::Terminal,
        )?;
        if headless {
            self.headless_sessions.insert(sid);
            self.set_mcp_active_session(Some(sid));
        }
        let setup: jsh_core::Result<()> = async {
            self.sessions.drive(sid, SessionEvent::AuthOk)?;
            let mut serial = SerialSession::connect(config).await?;
            let serial_writer = serial.writer();
            let grid = Arc::new(Mutex::new(TerminalGrid::new(100, 30)));
            let alive = Arc::new(AtomicBool::new(true));
            let alive_for_task = alive.clone();
            let bus = self.bus.clone();
            let grid_for_task = grid.clone();
            let recorder = self.recorder.clone();
            let read_task = tokio::spawn(async move {
                loop {
                    if !alive_for_task.load(Ordering::Relaxed) {
                        break;
                    }
                    // 读写已分离，直接阻塞读无需 200ms 超时取消，避免串口丢字节与输入延迟。
                    let chunk = match serial.read_chunk().await {
                        Ok(data) => data,
                        Err(e) => {
                            tracing::warn!("串口读取失败 sid={sid}: {e}");
                            break;
                        }
                    };
                    if chunk.is_empty() {
                        // read_chunk 约定：EOF 返回空 Vec。继续循环会 100% 忙等。
                        tracing::info!("串口已断开（EOF）sid={sid}");
                        break;
                    }
                    {
                        let mut g = grid_for_task.lock().await;
                        g.advance(&chunk);
                    }
                    recorder.record(sid, &chunk);
                    bus.publish(Event::TerminalOutput {
                        session_id: sid,
                        chunk,
                    });
                }
                alive_for_task.store(false, Ordering::Relaxed);
            });
            self.runtimes.insert(
                sid,
                SessionRuntime {
                    grid,
                    local_rx: None,
                    write: SessionWriter::Serial(serial_writer),
                    sftp: SftpSlot::unavailable(),
                    telnet: None,
                    vnc: None,
                    vnc_cancel: None,
                    rdp_input_tx: None,
                    rdp_cancel: None,
                    abort_handles: vec![read_task.abort_handle()],
                    alive,
                    forwarder: None,
                    ssh_handle: None,
                    forward_handles: std::collections::HashMap::new(),
                },
            );
            self.sessions.drive(sid, SessionEvent::Ready)?;
            self.sessions.drive(sid, SessionEvent::Activate)?;
            if !headless {
                self.set_active_synced(Some(sid)).await;
            }
            self.bus.publish(Event::SessionStateChanged {
                session_id: sid,
                state: SessionState::Active,
            });
            self.bus.publish(Event::SessionReady {
                session_id: sid,
                tab_id,
            });
            Ok(())
        }
        .await;
        if let Err(e) = setup {
            self.close_session(sid).await;
            return Err(e);
        }
        Ok(sid)
    }

    /// 低延迟输入：Tauri 命令层直接写入会话，不经过 EventBus 命令队列与 spawn。
    /// 事件总线路径仍保留，供 --selftest 无头驱动使用。
    pub async fn write_pty_direct(&self, session_id: SessionId, data: &[u8]) {
        self.write_pty(session_id, data).await;
    }

    /// 为外部协议会话（如 SMB WMI 终端）挂载一个虚拟终端输入通道，复用前端 TerminalView 与历史缓冲。
    pub fn attach_channel_shell(
        &self,
        session_id: SessionId,
    ) -> (
        mpsc::Receiver<Vec<u8>>,
        Arc<AtomicBool>,
        Arc<Mutex<TerminalGrid>>,
    ) {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(128);
        let grid = Arc::new(Mutex::new(TerminalGrid::new(120, 40)));
        let alive = Arc::new(AtomicBool::new(true));
        self.runtimes.insert(
            session_id,
            SessionRuntime {
                grid: grid.clone(),
                local_rx: None,
                write: SessionWriter::Channel(tx),
                sftp: SftpSlot::unavailable(),
                telnet: None,
                vnc: None,
                vnc_cancel: None,
                rdp_input_tx: None,
                rdp_cancel: None,
                abort_handles: Vec::new(),
                forwarder: None,
                ssh_handle: None,
                forward_handles: std::collections::HashMap::new(),
                alive: alive.clone(),
            },
        );
        (rx, alive, grid)
    }

    /// 卸载虚拟终端运行时（关闭 SMB WMI 会话时调用）。
    pub fn detach_channel_shell(&self, session_id: SessionId) {
        if let Some((_, rt)) = self.runtimes.remove(&session_id) {
            rt.alive.store(false, Ordering::Relaxed);
            for handle in &rt.abort_handles {
                handle.abort();
            }
            if let Some(cancel) = &rt.rdp_cancel {
                cancel.cancel();
            }
            if let Some(cancel) = &rt.vnc_cancel {
                cancel.cancel();
            }
        }
    }

    /// 请求重发完整画面（拆分窗口/重新挂载后立即恢复显示）。
    pub async fn request_full_frame(&self, session_id: SessionId) -> jsh_core::Result<()> {
        let (rdp_tx, vnc) = {
            let rt = self
                .runtimes
                .get(&session_id)
                .ok_or_else(|| jsh_core::DomainError::user("会话不存在或已关闭"))?;
            (rt.rdp_input_tx.clone(), rt.vnc.clone())
        };
        if let Some(tx) = rdp_tx {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                tx.send(jsh_rdp::client::RdpInput::RequestFullFrame),
            )
            .await;
            return Ok(());
        }
        if let Some(vnc) = vnc {
            vnc.request_full_update()
                .map_err(|e| jsh_core::DomainError::protocol("vnc", e.to_string()))?;
            return Ok(());
        }
        Err(jsh_core::DomainError::user("当前会话不支持画面刷新"))
    }

    /// 动态调整 RDP 桌面分辨率（DisplayControl DVC）。服务器不支持时返回 Ok(())：
    /// 会话保持连接时的尺寸，由前端等比缩放显示。
    pub async fn resize_display(
        &self,
        session_id: SessionId,
        width: u16,
        height: u16,
    ) -> jsh_core::Result<()> {
        let tx = {
            let rt = self
                .runtimes
                .get(&session_id)
                .ok_or_else(|| jsh_core::DomainError::user("会话不存在或已关闭"))?;
            rt.rdp_input_tx.clone()
        };
        let Some(tx) = tx else {
            // VNC 等不支持动态分辨率的会话：静默忽略（画面仍按帧缓冲等比缩放）。
            return Ok(());
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tx.send(jsh_rdp::client::RdpInput::Resize { width, height }),
        )
        .await
        .map_err(|_| jsh_core::DomainError::user("调整分辨率超时：RDP 会话无响应"))?
        .map_err(|_| jsh_core::DomainError::user("RDP 会话已关闭"))
    }

    /// 图形会话输入直连（VNC/RDP），避免高频鼠标事件在命令队列中排队。
    pub async fn send_input_direct(
        &self,
        session_id: SessionId,
        event: jsh_core::InputEvent,
    ) -> jsh_core::Result<()> {
        // 先只取出 RDP 输入通道的克隆再释放 DashMap 读锁：
        // 检测到通道已关闭时需要在同一函数里删除运行时条目（持锁删除会自锁）。
        let rdp_tx = {
            let rt = self
                .runtimes
                .get(&session_id)
                .ok_or_else(|| jsh_core::DomainError::user("会话不存在或已关闭"))?;
            rt.rdp_input_tx.clone()
        };
        if let Some(tx) = rdp_tx {
            // 剪贴板文本走专用变体：后端在会话循环里存到本地 buffer 并宣告
            // CF_UNICODETEXT，远端 Ctrl+V 时再以 UTF-16LE 延迟渲染。
            let is_move = matches!(event, jsh_core::InputEvent::MouseMove { .. });
            let input = rdp_input_from_event(event);
            match tx.try_send(input) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Full(input)) => {
                    // 队列满（会话循环正在解码大帧）：
                    // 鼠标移动可丢（下一次移动会覆盖坐标），点击/按键/剪贴板不可丢。
                    if is_move {
                        note_rdp_input_drop(true);
                        return Ok(());
                    }
                    match tokio::time::timeout(std::time::Duration::from_secs(2), tx.send(input))
                        .await
                    {
                        Ok(Ok(())) => return Ok(()),
                        Ok(Err(_)) => {} // 通道已关闭：落到下方统一处理
                        Err(_) => {
                            note_rdp_input_drop(false);
                            tracing::warn!(
                                "RDP 输入队列持续拥塞，丢弃一次非鼠标输入（会话 {session_id:?}）"
                            );
                            return Ok(());
                        }
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
            // 通道关闭 = RDP 会话已结束。必须让上层知道，不能静默丢弃，
            // 否则界面仍显示「已连接」、用户反复点击却毫无反应。
            tracing::warn!("RDP 会话已结束，输入被拒绝（会话 {session_id:?}）");
            self.runtimes.remove(&session_id);
            let _ = self.sessions.close(session_id);
            self.audit.finish_session(session_id);
            self.clear_active_if_match(session_id).await;
            self.clear_mcp_active_if_match(session_id);
            self.headless_sessions.remove(&session_id);
            self.bus.publish(Event::SessionStateChanged {
                session_id,
                state: jsh_core::SessionState::Disconnected,
            });
            return Err(jsh_core::DomainError::user("RDP 会话已断开"));
        }
        let rt = self
            .runtimes
            .get(&session_id)
            .ok_or_else(|| jsh_core::DomainError::user("会话不存在或已关闭"))?;
        if let Some(vnc) = &rt.vnc {
            let r = match &event {
                jsh_core::InputEvent::MouseMove { x, y } => vnc.send_mouse_move(*x, *y),
                jsh_core::InputEvent::MouseButton {
                    button,
                    pressed,
                    x,
                    y,
                } => vnc.send_mouse_button(*button, *pressed, *x, *y),
                jsh_core::InputEvent::KeyDown { code, .. } => vnc.send_key_event(*code, true),
                jsh_core::InputEvent::KeyUp { code, .. } => vnc.send_key_event(*code, false),
                jsh_core::InputEvent::Clipboard(text) => vnc.send_client_cut_text(text),
                jsh_core::InputEvent::ClipboardFiles(_) => Err(jsh_core::DomainError::protocol(
                    "vnc",
                    "标准 VNC (RFB) 协议不支持文件传输，请配合 SFTP / SMB / FTP 或 RDP 使用",
                )),
            };
            r.map_err(|e| jsh_core::DomainError::protocol("vnc", e.to_string()))?;
            return Ok(());
        }
        Err(jsh_core::DomainError::user("当前会话不接收图形输入"))
    }

    async fn write_pty(&self, session_id: SessionId, data: &[u8]) {
        let rt = self.runtimes.get(&session_id);
        let Some(rt) = rt else {
            tracing::debug!("WritePty：会话不存在或已关闭 {session_id:?}");
            return;
        };
        match &rt.write {
            SessionWriter::Ssh(h) => {
                let _ = h.write(data).await;
            }
            SessionWriter::Local(p) => {
                // 前端（xterm.js）已向 PTY 写回数据（含 DSR 应答），取消 Rust 侧兜底计时。
                self.pending_dsr.remove(&session_id);
                let _ = p.lock().await.write(data);
            }
            SessionWriter::Telnet(t) => {
                let _ = t.write(data).await;
            }
            SessionWriter::Serial(s) => {
                let _ = s.write(data).await;
            }
            SessionWriter::Channel(tx) => {
                let _ = tx.send(data.to_vec()).await;
            }
            SessionWriter::Graphics => {}
        }
    }

    async fn close_session(&self, session_id: SessionId) {
        // 关闭会话时中止该会话的 AI 自动工具调用（含在途工具与待确认）。
        self.cancel_ai_runs(Some(session_id));
        self.pending_dsr.remove(&session_id);
        if let Some((_, rt)) = self.runtimes.remove(&session_id) {
            rt.alive.store(false, Ordering::Relaxed);
            // 取消/中止该会话的后台任务与协议连接，避免 socket/串口/线程泄漏。
            for handle in &rt.abort_handles {
                handle.abort();
            }
            if let Some(cancel) = &rt.rdp_cancel {
                cancel.cancel();
            }
            if let Some(cancel) = &rt.vnc_cancel {
                cancel.cancel();
            }
            if let Some(vnc) = &rt.vnc {
                vnc.cancel();
            }
            for (h, _) in rt.forward_handles.values() {
                h.cancel();
            }
            match &rt.write {
                SessionWriter::Ssh(h) => {
                    let _ = h.close().await;
                }
                SessionWriter::Local(p) => {
                    // 旧实现写空 slice 是 no-op，子进程会变孤儿；显式 kill + wait。
                    p.lock().await.close();
                }
                SessionWriter::Serial(s) => {
                    s.close().await;
                }
                SessionWriter::Telnet(t) => {
                    t.close().await;
                }
                SessionWriter::Channel(_) | SessionWriter::Graphics => {
                    // VNC/RDP：取消令牌 + abort 已中断读任务；RDP 额外尝试优雅断开。
                    if let Some(tx) = &rt.rdp_input_tx {
                        let _ = tx.try_send(jsh_rdp::client::RdpInput::Close);
                    }
                }
            }
        }
        // 关闭会话必须取消在途传输并释放进度通道，否则后台任务与队列条目永久泄漏。
        // 先让注册表把该会话的未结束任务标记为取消（终态由协议层确认后落地），
        // 再取消 SFTP 队列令牌。
        for id in self.transfers.cancel_session(session_id) {
            self.cancel_queue(id);
        }
        if let Some((_, q)) = self.transfer_queues.remove(&session_id) {
            q.cancel_all();
        }
        let _ = self.sessions.close(session_id);
        self.container_sessions.remove(&session_id);
        // 结束录像并释放文件句柄（重连复用同一 sid 时不能续写旧文件）。
        self.recorder.finish(session_id);
        // 统一收尾审计记录（写清 logout、按设置清理本会话日志），并清活动会话。
        self.audit.finish_session(session_id);
        // 单次持锁判断并清理，避免两次加锁之间新会话被激活后又被误清空。
        self.clear_active_if_match(session_id).await;
        self.clear_mcp_active_if_match(session_id);
        // 保持无头标记到事件发布之后，避免 Disconnected 事件泄漏到操作员 UI。
        self.bus.publish(Event::SessionStateChanged {
            session_id,
            state: SessionState::Disconnected,
        });
        self.headless_sessions.remove(&session_id);
    }

    async fn reconnect(&self, session_id: SessionId) -> jsh_core::Result<()> {
        let info = self
            .sessions
            .sessions()
            .into_iter()
            .find(|s| s.id == session_id)
            .ok_or_else(|| jsh_core::DomainError::user("会话不存在"))?;
        self.reconnect_in_place(session_id, info.profile_id, info.tab_id)
            .await
    }

    /// 原地重连：先关闭旧会话，再用**同一个 SessionId** 重开。
    /// 前端标签、终端缓冲、分屏树与各类按 sid 索引的视图状态都不失效；
    /// 失败时后端会话已关闭，但前端标签保留，可带相同参数再次重试。
    /// `profile_id` / `tab_id` 仅在旧会话已不存在时使用（例如失败后的重试）。
    pub async fn reconnect_in_place(
        &self,
        session_id: SessionId,
        profile_id: ProfileId,
        tab_id: TabId,
    ) -> jsh_core::Result<()> {
        let existing = self
            .sessions
            .sessions()
            .into_iter()
            .find(|s| s.id == session_id);
        let container_binding = self
            .container_sessions
            .get(&session_id)
            .map(|b| b.clone());
        // 重连前保存无头标记（close_session 会移除）与自动重连转发规则（旧 Forwarder 随会话关闭失效）。
        let sid_was_headless = self.is_headless_session(session_id);
        let tab_was_headless = self.is_headless_tab(tab_id);
        let replay_rules = match self.runtimes.get(&session_id).and_then(|rt| rt.forwarder.clone())
        {
            Some(f) => f.reconnect_rules().await,
            None => Vec::new(),
        };
        let (profile_id, tab_id) = match existing {
            Some(s) => {
                // profile 已被删除时不能关闭旧会话再静默降级成本地 shell。
                let Some(p) = self.store.as_ref().and_then(|st| st.profile(s.profile_id)) else {
                    return Err(jsh_core::DomainError::user("连接不存在，无法重连"));
                };
                // FTP/SMB 会话不经 OpenSession 重开（由命令层直接建会话），
                // 先拒绝再关闭，避免把活着的文件会话误杀。
                if matches!(
                    p.protocol,
                    jsh_core::Protocol::Ftp | jsh_core::Protocol::Smb
                ) {
                    return Err(jsh_core::DomainError::user(
                        "该文件协议暂不支持原地重连，请从连接管理重新连接",
                    ));
                }
                // 串口会话同理：重开必须重新打开串口设备，
                // 绝不能退化成 Protocol::Local 的本地 shell。
                if p.options.extra.contains_key("serial_port") {
                    return Err(jsh_core::DomainError::user(
                        "串口会话不支持原地重连，请关闭标签后从连接列表重新连接",
                    ));
                }
                self.close_session(session_id).await;
                (s.profile_id, s.tab_id)
            }
            None => (profile_id, tab_id),
        };
        let extra_init_commands = container_binding
            .as_ref()
            .map(|b| vec![b.command.clone()])
            .unwrap_or_default();
        if sid_was_headless || tab_was_headless {
            // 让 open_session_with_id 一开始就识别为无头，避免重连期间抢占 GUI 活动会话。
            self.mark_headless_tab(tab_id);
        }
        self.open_session_with_id(
            profile_id,
            tab_id,
            Some(session_id),
            extra_init_commands,
            container_binding,
        )
        .await?;
        // 恢复无头标记，避免 MCP 重连后桌面前端弹出可见 GUI 标签。
        if sid_was_headless || tab_was_headless {
            self.mark_headless_session(session_id);
            self.set_mcp_active_session(Some(session_id));
        }
        self.replay_forward_rules(session_id, replay_rules).await;
        Ok(())
    }

    /// 重连后恢复旧 SSH 转发器上标记了 auto_reconnect 的转发规则。
    async fn replay_forward_rules(&self, sid: SessionId, rules: Vec<jsh_core::ForwardRule>) {
        if rules.is_empty() {
            return;
        }
        let Some(forwarder) = self.runtimes.get(&sid).and_then(|rt| rt.forwarder.clone()) else {
            return;
        };
        for mut rule in rules {
            rule.session_id = sid;
            let desc = describe_rule(&rule);
            match forwarder.start(rule).await {
                Ok(handle) => {
                    let fid = handle.id;
                    if let Some(mut rt) = self.runtimes.get_mut(&sid) {
                        rt.forward_handles.insert(fid, (handle, desc.clone()));
                    }
                    self.bus.publish(Event::Info {
                        message: format!("端口转发已恢复 [{fid}]: {desc}"),
                    });
                }
                Err(e) => {
                    tracing::warn!("重连恢复端口转发失败 sid={sid:?}: {e}");
                    self.bus.publish(Event::Error {
                        request_id: 0,
                        error: jsh_core::DomainError::user(format!("重连恢复端口转发失败: {e}")),
                    });
                }
            }
        }
    }

    /// 收尾后台任务已结束的会话。
    ///
    /// SSH/Telnet/VNC/串口/本地 PTY 的读取任务在远端断开时无法持有整个运行时，
    /// 只能把 `alive` 置 false；若无人收尾，标签会一直显示「已连接」，
    /// 运行时条目与活动会话也永远不释放。由周期 tick 调用。
    pub async fn reap_dead_sessions(&self) {
        let dead: Vec<SessionId> = self
            .runtimes
            .iter()
            .filter(|e| !e.value().alive.load(Ordering::Relaxed))
            .map(|e| *e.key())
            .collect();
        for sid in dead {
            // 已被显式关闭（SessionManager 里不存在）时只清理残留条目。
            let still_listed = self.sessions.sessions().iter().any(|s| s.id == sid);
            if still_listed && self.runtimes.contains_key(&sid) {
                tracing::info!("会话 {sid:?} 的后台任务已结束，自动收尾");
                self.close_session(sid).await;
            } else if self.runtimes.remove(&sid).is_some() {
                self.recorder.finish(sid);
                clear_active_if_match_async_with_shared(
                    &self.active,
                    self.shared_active(),
                    sid,
                )
                .await;
            }
        }
    }

    /// 处理本地 PTY 输出：由 tick 循环调用，把字节喂给网格并发布事件。
    pub async fn pump_local(&self) {
        // 收集本轮有输出的会话ID，避免持 DashMap 引用跨 await。
        let ids: Vec<SessionId> = self
            .runtimes
            .iter()
            .filter(|e| e.value().local_rx.is_some())
            .map(|e| *e.key())
            .collect();
        for sid in ids {
            loop {
                let chunk = {
                    let mut rt = match self.runtimes.get_mut(&sid) {
                        Some(r) => r,
                        None => break,
                    };
                    let rx = match rt.local_rx.as_mut() {
                        Some(r) => r,
                        None => break,
                    };
                    match rx.try_recv() {
                        Ok(c) => c,
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            rt.local_rx = None;
                            // PTY 已退出：标记死亡，由 reap_dead_sessions 统一收尾。
                            rt.alive.store(false, Ordering::Relaxed);
                            break;
                        }
                    }
                };
                if jsh_pty::has_dsr_request(&chunk) {
                    self.pending_dsr
                        .entry(sid)
                        .or_insert_with(std::time::Instant::now);
                }
                if let Some(rt) = self.runtimes.get(&sid) {
                    {
                        let mut g = rt.grid.lock().await;
                        g.advance(&chunk);
                    }
                }
                self.recorder.record(sid, &chunk);
                self.bus.publish(Event::TerminalOutput {
                    session_id: sid,
                    chunk,
                });
            }
            // ConPTY DSR 兜底：若 `\x1b[6n` 发出已超过 120ms 仍未收到前端写回，
            // 说明前端挂监听前丢失了首包查询，由 Rust 按当前真实网格光标补答解除阻塞。
            let dsr_timed_out = self
                .pending_dsr
                .get(&sid)
                .map(|t| t.elapsed() >= std::time::Duration::from_millis(120))
                .unwrap_or(false);
            if dsr_timed_out {
                self.pending_dsr.remove(&sid);
                let local_target = self.runtimes.get(&sid).and_then(|rt| match &rt.write {
                    SessionWriter::Local(p) => Some((rt.grid.clone(), p.clone())),
                    _ => None,
                });
                if let Some((grid, pty)) = local_target {
                    let resp = grid.lock().await.dsr_cursor_report();
                    tracing::debug!(
                        "pump_local: DSR 超时未收到前端应答，兜底回写光标位置 sid={sid:?}"
                    );
                    let _ = pty.lock().await.write(&resp);
                }
            }
        }
    }

    /// 在指定 SSH 会话上执行远端命令（轻量只读探测 / exec 通道复用）。
    pub(crate) async fn exec_ssh_command(
        &self,
        sid: SessionId,
        command: &str,
    ) -> jsh_core::Result<(i32, String)> {
        let session = self
            .runtimes
            .get(&sid)
            .and_then(|rt| match &rt.write {
                SessionWriter::Ssh(_) => rt.ssh_handle.clone(),
                _ => None,
            })
            .ok_or_else(|| jsh_core::DomainError::user("该操作仅支持 SSH 会话"))?;
        exec_on_handle(&session, command).await
    }

    /// 在指定会话上执行远端命令（压缩传输的 tar 解包/打包用）。
    pub async fn exec_remote(
        &self,
        sid: SessionId,
        command: &str,
    ) -> jsh_core::Result<(i32, String)> {
        let session = self
            .runtimes
            .get(&sid)
            .and_then(|rt| match &rt.write {
                SessionWriter::Ssh(_) => rt.ssh_handle.clone(),
                _ => None,
            })
            .ok_or_else(|| jsh_core::DomainError::user("压缩传输仅支持 SSH 会话"))?;
        exec_on_handle(&session, command).await
    }

    /// 取 SSH 文本会话的 russh 句柄（服务端修改 / 外部 exec 复用；仅 SSH 协议）。
    pub(crate) async fn ssh_handle_of(&self, sid: SessionId) -> Option<std::sync::Arc<SshHandle>> {
        self.runtimes.get(&sid).and_then(|rt| match &rt.write {
            SessionWriter::Ssh(_) => rt.ssh_handle.clone(),
            _ => None,
        })
    }

    /// 会话所属的连接 profile（关闭路径据此读取连接级「登录即清」选项）。
    /// 会话已注销或 profile 已被删除时返回 None。
    pub fn session_profile(&self, sid: SessionId) -> Option<jsh_core::ConnectionProfile> {
        let pid = self.sessions.profile_id(sid)?;
        self.store.as_ref()?.profile(pid)
    }

    /// 以 argv 数组执行远端命令：逐参数做 shell 单引号转义，避免文件名注入。
    pub async fn exec_remote_argv<T: AsRef<str>>(
        &self,
        sid: SessionId,
        argv: &[T],
    ) -> jsh_core::Result<(i32, String)> {
        let command = argv
            .iter()
            .map(|arg| format!("'{}'", arg.as_ref().replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join(" ");
        self.exec_remote(sid, &command).await
    }

    /// 容器会话的文件通道（复用同一 SSH 连接的独立 exec 通道）。
    pub(crate) fn container_fs(&self, sid: SessionId) -> Option<ContainerFs> {
        let binding = self.container_sessions.get(&sid)?.clone();
        let handle = self.runtimes.get(&sid).and_then(|rt| match &rt.write {
            SessionWriter::Ssh(_) => rt.ssh_handle.clone(),
            _ => None,
        })?;
        Some(ContainerFs::new(handle, binding.container))
    }

    /// 该会话是否是通过容器管理打开的容器终端。
    pub(crate) fn is_container_session(&self, sid: SessionId) -> bool {
        self.container_sessions.contains_key(&sid)
    }

    /// 会话是否支持宿主 SFTP（容器会话使用容器文件通道，禁止误走宿主 SFTP）。
    pub fn has_sftp(&self, sid: SessionId) -> bool {
        if self.container_sessions.contains_key(&sid) {
            return false;
        }
        self.runtimes
            .get(&sid)
            .is_some_and(|rt| rt.sftp.is_capable())
    }

    /// 确保会话宿主 SFTP 子系统初始化完成并返回句柄；容器会话 / 非 SSH /
    /// 初始化失败返回 None（容器文件操作走 [`ContainerFs`]）。
    pub async fn ensure_sftp(
        &self,
        sid: SessionId,
    ) -> Option<std::sync::Arc<jsh_sftp::SftpFileSystem>> {
        if self.container_sessions.contains_key(&sid) {
            return None;
        }
        let (slot, handle) = {
            let rt = self.runtimes.get(&sid)?;
            (rt.sftp.clone(), rt.ssh_handle.clone())
        };
        slot.ensure(handle).await
    }

    /// 统一传输中心句柄（命令层 / MCP / 各协议接线共用）。
    pub fn transfers(&self) -> Arc<TransferRegistry> {
        self.transfers.clone()
    }

    /// 传输任务快照（MCP list_transfers 用）。
    pub fn transfer_tasks(&self) -> Vec<TransferRecord> {
        self.transfers.list()
    }

    /// 取消在途传输（登记取消意图并中止 SFTP 队列令牌）。
    /// 任务不存在或已结束时返回 false。
    pub fn cancel_transfer(&self, id: jsh_core::TransferId) -> bool {
        if !self.transfers.cancel(id) {
            return false;
        }
        self.cancel_queue(id);
        true
    }

    /// 只中止传输队列里的令牌（暂停时用：不覆盖注册表里的暂停意图）。
    /// 返回是否找到对应队列任务。
    pub fn cancel_queue(&self, id: jsh_core::TransferId) -> bool {
        let mut found = false;
        for entry in self.transfer_queues.iter() {
            if entry.value().cancel(id) {
                found = true;
            }
        }
        found
    }

    /// 枚举某会话的活跃转发（id / kind / 描述）。
    pub fn forwards_of(&self, sid: SessionId) -> Vec<(u64, String, String)> {
        let Some(rt) = self.runtimes.get(&sid) else {
            return Vec::new();
        };
        rt.forward_handles
            .iter()
            .map(|(id, (h, desc))| {
                let kind = match h.kind() {
                    jsh_core::ForwardKind::Local => "本地",
                    jsh_core::ForwardKind::Remote => "远程",
                    jsh_core::ForwardKind::Dynamic => "动态",
                };
                (*id, kind.to_string(), desc.clone())
            })
            .collect()
    }

    /// 当前活动会话的网格纯文本（UI 快照用）。
    #[allow(dead_code)]
    pub async fn active_terminal_text(&self) -> String {
        let active = *self.active.lock().await;
        let Some(sid) = active else {
            return String::new();
        };
        let grid = {
            let Some(rt) = self.runtimes.get(&sid) else {
                return String::new();
            };
            rt.grid.clone()
        };
        let g = grid.lock().await;
        g.to_plain_text()
    }

    /// 同步读取活动网格文本（供进程内自检线程使用，非阻塞 try_lock）。
    pub fn blocking_terminal_text(&self) -> String {
        let active = *self.active.blocking_lock();
        let Some(sid) = active else {
            return String::new();
        };
        let grid = {
            let Some(rt) = self.runtimes.get(&sid) else {
                return String::new();
            };
            rt.grid.clone()
        };
        let text = grid.try_lock().map(|g| g.to_plain_text());
        text.unwrap_or_default() // 网格正被 pump 更新时下一轮再读
    }

    fn publish_snapshot(&self) {
        // 会话状态快照：逐会话发布状态变更；布局另行由 UI 消费。
        for s in self.sessions.sessions() {
            self.bus.publish(Event::SessionStateChanged {
                session_id: s.id,
                state: s.state,
            });
        }
    }

    #[allow(dead_code)]
    pub fn session_manager(&self) -> &Arc<SessionManager> {
        &self.sessions
    }

    #[allow(dead_code)]
    pub fn layout(&self) -> LayoutNode {
        self.sessions.layout()
    }

    #[allow(dead_code)]
    pub fn set_layout(&self, root: LayoutNode) {
        self.sessions.set_layout(root);
    }

    /// 供测试/演示：登记一个标签，返回其 ID。
    pub fn add_tab(&self, kind: TabKind, title: impl Into<String>) -> jsh_core::TabId {
        self.sessions.add_tab(Tab::new(kind, title))
    }

    pub fn sessions_snapshot(&self) -> Vec<jsh_core::Session> {
        self.sessions.sessions()
    }

    pub fn has_sessions(&self) -> bool {
        !self.sessions.sessions().is_empty()
    }

    pub fn store_ref(&self) -> Option<&Arc<AppStore>> {
        self.store.as_ref()
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub fn bus_ref(&self) -> &Arc<EventBus> {
        &self.bus
    }

    /// 当前活动会话 id（MCP 读/写终端用）。
    pub async fn active_session_id(&self) -> Option<SessionId> {
        *self.active.lock().await
    }

    /// 前端切换标签时同步「当前活动会话」：AI / MCP 省略 sid 时以此为准，
    /// 不再只能靠「最后一个 ready」推断。已不存在的会话被忽略（前端列表可能滞后）。
    pub async fn set_active_session(&self, sid: Option<SessionId>) {
        if let Some(s) = sid {
            if !self.sessions.sessions().iter().any(|x| x.id == s) {
                return;
            }
        }
        self.set_active_synced(sid).await;
    }

    /// 指定会话（或当前活动会话）的终端纯文本快照。
    pub async fn terminal_text(&self, sid: Option<SessionId>) -> String {
        let sid = match sid {
            Some(s) => s,
            None => match self.active_session_id().await {
                Some(s) => s,
                None => return String::new(),
            },
        };
        let grid = {
            let Some(rt) = self.runtimes.get(&sid) else {
                return String::new();
            };
            rt.grid.clone()
        };
        let text = grid.lock().await.to_plain_text();
        text
    }
}

/// russh client 句柄：SFTP / 端口转发 / OS 探测 / 指标采集复用同一 SSH 连接。
pub(crate) type SshHandle = russh::client::Handle<jsh_ssh::SshClientHandle>;

/// 在 russh Handle 上开 exec 通道执行远端命令并等待退出
/// （exec_remote、OS 探测与监控指标采集共用）。
pub(crate) async fn exec_on_handle(
    session: &SshHandle,
    command: &str,
) -> jsh_core::Result<(i32, String)> {
    let mut channel = session.channel_open_session().await.map_err(|e| {
        jsh_core::DomainError::network("ssh", format!("打开 exec 通道失败: {e}"), true)
    })?;
    channel
        .exec(true, command.as_bytes())
        .await
        .map_err(|e| jsh_core::DomainError::protocol("ssh", format!("exec 失败: {e}")))?;
    let mut output = String::new();
    let mut code = 0i32;
    loop {
        match channel.wait().await {
            Some(russh::ChannelMsg::Data { data })
            | Some(russh::ChannelMsg::ExtendedData { data, .. }) => {
                output.push_str(&String::from_utf8_lossy(&data));
            }
            Some(russh::ChannelMsg::ExitStatus { exit_status }) => {
                code = exit_status as i32;
            }
            Some(russh::ChannelMsg::Close) | None => break,
            _ => {}
        }
    }
    Ok((code, output))
}

/// 登录即清（auto-cleanup）：SSH 连接建立后立即在独立 exec 通道上擦掉**本次登录**
/// 在目标侧写下的记录（utmp/wtmp/btmp/lastlog/auth 中本会话条目，见
/// `jsh_ssh::server_mod::auto_cleanup_command`）。
///
/// 为什么是登录后而不是退出前：登录记录在认证成功瞬间就已写入；若清理挂在退出，
/// 异常断开（网络中断 / 蓝队踢人 / 进程崩溃）时连接已死、exec 通道开不了，一次也清不了。
/// 登录即清保证记录只存活秒级；退出路径（`commands::close_session` →
/// `server_mod::auto_cleanup_on_close`）另做幂等二次清理，覆盖会话期间 sudo 等
/// 新产生的 auth 行。
///
/// best-effort：本连接「登录即清」或全局（cleanup.enabled + cleanup.server）任一开启
/// 才执行；目标无 root/NOPASSWD、执行失败/超时均只记日志、不阻断终端使用；
/// 清理结果成功与否都记入本机 `commands.log`（SERVER-CHANGE，动作
/// auto-cleanup-login），并以 toast 告知。
pub(crate) async fn run_login_auto_cleanup(
    bus: Arc<EventBus>,
    store: Option<&AppStore>,
    audit: Arc<crate::audit::AuditLogger>,
    ssh_handle: Arc<russh::client::Handle<jsh_ssh::SshClientHandle>>,
    sid: SessionId,
    login_cleanup: bool,
) {
    use jsh_ssh::server_mod as sshmod;
    let settings = crate::settings::AppSettings::load(store);
    if !settings.cleanup.server_cleanup_active(login_cleanup) {
        return;
    }
    const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
    const CLEAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
    // 提权探测：轻量命令（uid + test -w，零执行痕迹）——不用 audit_status_command，
    // 其 `sudo -n true` 会给 auth.log 留 TTY=unknown 行，清理自己给自己留尾巴。
    let (_, cap_out) = match tokio::time::timeout(
        PROBE_TIMEOUT,
        exec_on_handle(&ssh_handle, &sshmod::cleanup_capability_command()),
    )
    .await
    {
        Ok(Ok(r)) => r,
        _ => {
            tracing::debug!("auto-cleanup-login 探测失败/超时（sid={sid:?}），跳过");
            return;
        }
    };
    // 非 POSIX/Linux 目标（如 Windows OpenSSH / 网络设备 CLI）不含 __UID=，直接跳过。
    if !sshmod::has_posix_cleanup_capability(&cap_out) {
        tracing::debug!("auto-cleanup-login 目标非 POSIX 环境（sid={sid:?}），跳过");
        return;
    }
    // 非 root 恒走 sudo -n（NOPASSWD 是否可用由执行自证，失败时验证计数如实报告）。
    let elevated = sshmod::parse_cleanup_capability(&cap_out);
    let detail =
        match execute_auto_cleanup_with_fallback(&ssh_handle, elevated, CLEAN_TIMEOUT).await {
            Some(Ok(d)) => format!("成功：{d}"),
            Some(Err(reason)) => format!("未完全生效：{reason}"),
            None => {
                tracing::debug!("auto-cleanup-login 执行超时/失败（sid={sid:?}）");
                return;
            }
        };
    audit.log_server_change(sid, "auto-cleanup-login", &detail);
    let toast = if detail.starts_with("成功") {
        format!("服务端自动清理：{detail}")
    } else {
        format!("服务端自动清理未完全生效：{detail}")
    };
    bus.publish(Event::Info { message: toast });
}

/// 执行服务端自动清理，主方案未完全生效时自动等待 350ms 并执行回退兜底方案（python3 / utmpdump / 重试）。
pub(crate) async fn execute_auto_cleanup_with_fallback(
    ssh_handle: &SshHandle,
    elevated: bool,
    timeout: std::time::Duration,
) -> Option<Result<String, String>> {
    use jsh_ssh::server_mod as sshmod;
    let (code, out) = match tokio::time::timeout(
        timeout,
        exec_on_handle(ssh_handle, &sshmod::auto_cleanup_command(elevated)),
    )
    .await
    {
        Ok(Ok(r)) => r,
        _ => return None,
    };
    match sshmod::parse_auto_cleanup(code, &out) {
        Ok(d) => Some(Ok(d)),
        Err(first_err) => {
            // 给 sshd 留出 utmp/wtmp 刷盘窗口，再走 python3 / utmpdump / 多路径兜底。
            tokio::time::sleep(std::time::Duration::from_millis(350)).await;
            let (fb_code, fb_out) = match tokio::time::timeout(
                timeout,
                exec_on_handle(ssh_handle, &sshmod::auto_cleanup_fallback_command(elevated)),
            )
            .await
            {
                Ok(Ok(r)) => r,
                _ => return Some(Err(format!("{first_err}（兜底重试超时）"))),
            };
            match sshmod::parse_auto_cleanup(fb_code, &fb_out) {
                Ok(d) => Some(Ok(format!("{d}（经回退兜底方案生效）"))),
                Err(fb_err) => Some(Err(format!("主方案：{first_err}；兜底方案：{fb_err}"))),
            }
        }
    }
}

/// 手动「去除本次登录」专用：优先走带 python3/utmpdump 快速路径的清理命令
/// （Ubuntu 等有 python3 的目标避免对巨大 wtmp/btmp 做全文件 od+awk 扫描导致超时），
/// 快速路径解析失败时再回退纯 POSIX 主方案；超时给出明确原因而非笼统“连接失败”。
pub(crate) async fn execute_auto_cleanup_fast(
    ssh_handle: &SshHandle,
    elevated: bool,
    timeout: std::time::Duration,
) -> Result<String, String> {
    use jsh_ssh::server_mod as sshmod;
    let (code, out) = match tokio::time::timeout(
        timeout,
        exec_on_handle(ssh_handle, &sshmod::auto_cleanup_fallback_command(elevated)),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return Err(format!("快速清理命令执行失败：{e}")),
        Err(_) => {
            return Err(format!(
                "清理命令执行超时（{} 秒，目标 wtmp/btmp/auth.log 可能过大或响应缓慢）",
                timeout.as_secs()
            ))
        }
    };
    match sshmod::parse_auto_cleanup(code, &out) {
        Ok(detail) => Ok(format!("{detail}（快速清理路径）")),
        Err(fast_err) => {
            // 快速路径输出异常时再试纯 POSIX 主方案（例如目标缺少 python3/utmpdump 且输出不完整）。
            let (p_code, p_out) = match tokio::time::timeout(
                timeout,
                exec_on_handle(ssh_handle, &sshmod::auto_cleanup_command(elevated)),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    return Err(format!("快速路径：{fast_err}；主方案执行失败：{e}"))
                }
                Err(_) => {
                    return Err(format!(
                        "快速路径：{fast_err}；主方案执行超时（{} 秒）",
                        timeout.as_secs()
                    ))
                }
            };
            match sshmod::parse_auto_cleanup(p_code, &p_out) {
                Ok(detail) => Ok(detail),
                Err(p_err) => Err(format!("快速路径：{fast_err}；主方案：{p_err}")),
            }
        }
    }
}

/// 带超时的探测命令包装：任何错误 / 超时只记 debug 日志并返回 None，绝不阻断连接。
/// 命令都是写死的固定字符串，不含凭证，可安全记录。
async fn exec_probe(session: &SshHandle, command: &str) -> Option<String> {
    match tokio::time::timeout(
        std::time::Duration::from_secs(4),
        exec_on_handle(session, command),
    )
    .await
    {
        Ok(Ok((_code, output))) => Some(output),
        Ok(Err(e)) => {
            tracing::debug!("OS 探测命令执行失败（{command}）: {e}");
            None
        }
        Err(_) => {
            tracing::debug!("OS 探测命令超时（{command}）");
            None
        }
    }
}

/// SSH 会话建立后异步探测远端 OS：优先 /etc/os-release，其次 uname -s，
/// 最后对 Windows NT 内核尝试细分 10/11/Server。全部失败返回 None（unknown）。
async fn probe_remote_os_kind(session: &SshHandle) -> Option<String> {
    if let Some(text) = exec_probe(session, "cat /etc/os-release 2>/dev/null").await {
        if !text.trim().is_empty() {
            if let Some(kind) = jsh_core::detect_os_kind_from_release(&text) {
                return Some(kind);
            }
            tracing::debug!("os-release 内容无法识别，回退 uname 探测");
        }
    }
    let uname = exec_probe(session, "uname -s 2>/dev/null")
        .await
        .unwrap_or_default();
    let kernel = uname.trim().to_lowercase();
    if kernel.contains("darwin") {
        return Some(jsh_core::os_kind::MACOS.into());
    }
    if kernel.contains("freebsd") {
        return Some(jsh_core::os_kind::FREEBSD.into());
    }
    if kernel.contains("linux") {
        return Some(jsh_core::os_kind::LINUX.into());
    }
    if kernel.contains("cygwin")
        || kernel.contains("msys")
        || kernel.contains("mingw")
        || kernel.contains("nt")
    {
        // 已确认 NT 内核；即便细分失败也归为 windows10。
        return Some(
            try_windows_os_kind(session)
                .await
                .unwrap_or_else(|| jsh_core::os_kind::WINDOWS10.into()),
        );
    }
    // uname 不可用（例如 Windows OpenSSH 默认 cmd.exe shell，没有 cat/uname）：
    // 再试一次 Windows 专用命令，仅在明确命中 Windows 文本时才认定。
    try_windows_os_kind(session).await
}

/// Windows 细分：优先 PowerShell 的 Caption，其次 `cmd /c ver` / `ver`。
/// 未命中任何 Windows 特征时返回 None（避免把非 Windows 主机误判为 windows10）。
async fn try_windows_os_kind(session: &SshHandle) -> Option<String> {
    const COMMANDS: &[&str] = &[
        r#"powershell -NoProfile -Command "(Get-CimInstance Win32_OperatingSystem).Caption""#,
        "cmd /c ver",
        "ver",
    ];
    for command in COMMANDS {
        let Some(output) = exec_probe(session, command).await else {
            continue;
        };
        let lower = output.to_lowercase();
        if lower.contains("server") {
            return Some(jsh_core::os_kind::WINDOWSSERVER.into());
        }
        if lower.contains("windows 11") || lower.contains("10.0.22") {
            return Some(jsh_core::os_kind::WINDOWS11.into());
        }
        if lower.contains("windows 10") || lower.contains("10.0.1") {
            return Some(jsh_core::os_kind::WINDOWS10.into());
        }
    }
    None
}

/// 同步探测「本机」OS（在 spawn_blocking 里调用，避免阻塞 tokio worker）。
/// Windows：先读注册表 ProductName / CurrentBuild / DisplayVersion，失败退回 cmd /c ver；
/// 非 Windows：先读 /etc/os-release，失败退回 uname -s。
/// 所有错误只记 debug 日志并返回 None（或 Windows 保守兜底 windows10），不阻断连接。
#[cfg(windows)]
fn detect_local_os_kind() -> Option<String> {
    use std::os::windows::process::CommandExt;
    // 纯 GUI 进程（windows_subsystem = "windows"）派生控制台子进程必须带
    // CREATE_NO_WINDOW，否则打开 Local Shell 时会弹出黑框一闪而过并抢走窗口焦点。
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PS: &str = "$k=Get-ItemProperty 'HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion'; Write-Output ('ProductName=' + $k.ProductName); Write-Output ('CurrentBuild=' + $k.CurrentBuild); Write-Output ('DisplayVersion=' + $k.DisplayVersion)";
    if let Ok(out) = std::process::Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-NoProfile", "-NonInteractive", "-Command", PS])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(kind) = jsh_core::detect_local_windows_kind(&text) {
                return Some(kind);
            }
        }
    }
    // 注册表 / PowerShell 不可用时的兜底：cmd /c ver。
    if let Ok(out) = std::process::Command::new("cmd")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/c", "ver"])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(kind) = jsh_core::detect_local_windows_kind(&text) {
                return Some(kind);
            }
        }
    }
    // 已确认运行在本机 Windows 上，保守兜底 windows10 也好过灰色 unknown 图标。
    Some(jsh_core::os_kind::WINDOWS10.into())
}

/// 非 Windows 本机探测：复用 SSH 侧的 os-release 解析 + uname 内核回退。
#[cfg(not(windows))]
fn detect_local_os_kind() -> Option<String> {
    if let Ok(text) = std::fs::read_to_string("/etc/os-release") {
        if let Some(kind) = jsh_core::detect_os_kind_from_release(&text) {
            return Some(kind);
        }
    }
    if let Ok(out) = std::process::Command::new("uname").arg("-s").output() {
        if out.status.success() {
            let kernel = String::from_utf8_lossy(&out.stdout).trim().to_lowercase();
            if kernel.contains("darwin") {
                return Some(jsh_core::os_kind::MACOS.into());
            }
            if kernel.contains("freebsd") {
                return Some(jsh_core::os_kind::FREEBSD.into());
            }
            if kernel.contains("linux") {
                return Some(jsh_core::os_kind::LINUX.into());
            }
        }
    }
    None
}

/// 按设置构造 AI 供应商：优先使用多协议 `provider` 配置；
/// 否则回退旧的 base_url/api_key/model（或环境变量），未配置时返回明确错误。
/// 供 test_ai 等命令复用，避免两处构造逻辑漂移。
pub fn ai_provider_from_settings(
    ai: &AiSettings,
) -> jsh_core::Result<Arc<dyn jsh_ai::LlmProvider>> {
    if let Some(cfg) = &ai.provider {
        return cfg.try_build();
    }
    let from_env = std::env::var("NEXATERM_AI_BASE_URL").unwrap_or_default();
    let (base_url, key, model) = if ai.enabled && !ai.base_url.is_empty() {
        (ai.base_url.clone(), ai.api_key.clone(), ai.model.clone())
    } else if !from_env.is_empty() {
        (
            from_env,
            std::env::var("NEXATERM_AI_KEY").unwrap_or_default(),
            std::env::var("NEXATERM_AI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".into()),
        )
    } else {
        return Err(jsh_core::DomainError::user("AI 未启用或端点为空"));
    };
    Ok(Arc::new(jsh_ai::OpenAiProvider::new(
        jsh_ai::OpenAiConfig {
            base_url,
            api_key: key,
            model,
        },
    )?))
}

fn describe_rule(rule: &jsh_core::ForwardRule) -> String {
    match rule.kind {
        jsh_core::ForwardKind::Local => format!("本地 {} → {}", rule.listen, rule.target),
        jsh_core::ForwardKind::Remote => format!("远程 {} → {}", rule.listen, rule.target),
        jsh_core::ForwardKind::Dynamic => format!("动态 SOCKS5 {}", rule.listen),
    }
}

fn make_ai_provider(ai: &AiSettings) -> Arc<dyn jsh_ai::LlmProvider> {
    match ai_provider_from_settings(ai) {
        Ok(p) => p,
        Err(e) => {
            // 未配置或初始化失败时回退回显：保持 selftest / 离线演示链路可用。
            tracing::debug!("AI 供应商回退回显: {e}");
            Arc::new(jsh_ai::EchoProvider)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsh_core::{ConnectionProfile, TabId};
    use jsh_session::SessionManager;
    use jsh_store::{InMemoryCredentialStore, KnownHostsStore, SqliteStore};

    /// 工具确认：先登记后答复；取消会丢弃等待者（接收端得到 Err，按拒绝处理）。
    #[test]
    fn ai_run_confirmation_and_cancel() {
        let run = AiRunControl::new(None);
        let mut rx = run.register("call-1").expect("首次登记");
        assert!(run.resolve("call-1", true));
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(!run.resolve("call-1", false), "已回答的调用不可重复答复");

        let mut rx2 = run.register("call-2").expect("再次登记");
        assert!(
            run.register("call-2").is_none(),
            "同一 callId 只允许一个等待者"
        );
        run.cancel();
        assert!(run.cancel.is_cancelled());
        assert!(rx2.try_recv().is_err(), "取消后等待者应被丢弃");
    }

    /// 审计摘要只含参数键名与字节数，绝不含参数值。
    #[test]
    fn audit_args_summary_has_keys_not_values() {
        let s = audit_args_summary(&serde_json::json!({
            "password": "hunter2",
            "path": "/tmp/secret.txt",
        }));
        assert!(s.contains("keys=[password,path]"), "{s}");
        assert!(!s.contains("hunter2"), "{s}");
        assert!(!s.contains("secret.txt"), "{s}");
    }

    /// FTP/SMB 走 EventBus OpenSession 会立即报错；清理逻辑必须撤销已注册的会话骨架，
    /// 否则 SessionManager 会留下一个永远连不上的幽灵会话（H8 回归）。
    #[tokio::test]
    async fn failed_open_session_removes_registered_skeleton() {
        let dir = std::env::temp_dir().join(format!(
            "jsh_rt_cleanup_{}_{}",
            std::process::id(),
            jsh_core::ProfileId::next().get()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("test.db");
        let sqlite = Arc::new(SqliteStore::open(&db).expect("打开测试数据库"));
        let store = Arc::new(AppStore::new(
            sqlite.clone(),
            sqlite,
            Arc::new(InMemoryCredentialStore::default()),
        ));
        let profile = ConnectionProfile::new("ftp-demo", Protocol::Ftp, "127.0.0.1", 21);
        store.upsert_profile(&profile).expect("保存测试配置");

        let bus = Arc::new(EventBus::new(64));
        let verifier =
            Arc::new(KnownHostsStore::open(dir.join("known_hosts")).expect("打开 known_hosts"));
        let runtime = Arc::new(AppRuntime::new(
            bus.clone(),
            Some(store),
            verifier,
            Arc::new(SessionManager::new()),
            "cmd.exe".into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
        ));
        let loop_rt = runtime.clone();
        let task = tokio::spawn(async move { loop_rt.run().await });

        bus.try_send_command(Command::OpenSession {
            profile_id: profile.id,
            tab_id: TabId::next(),
        })
        .expect("投递 OpenSession");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !runtime.sessions_snapshot().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        task.abort();
        assert!(
            runtime.sessions_snapshot().is_empty(),
            "连接失败后不应在 SessionManager 中留下会话骨架"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rdp_auto_restricted_admin_only_targets_smb_when_enabled() {
        let mut profile = ConnectionProfile::new("rdp", Protocol::Rdp, "10.0.0.5", 3389);
        profile.options.domain = "CORP".into();
        let cred = Credential {
            username: "alice".into(),
            secret: Secret::NtHash("32ed87bdb5fdc5e9cba88547376818d4".into()),
        };
        // 未勾选：返回 None，调用方不会触碰 SMB。
        assert!(rdp_restricted_admin_target(&profile, &cred)
            .expect("未勾选不应报错")
            .is_none());

        profile.options.extra.insert(
            jsh_core::AUTO_ENABLE_RESTRICTED_ADMIN_EXTRA.into(),
            "1".into(),
        );
        let target = rdp_restricted_admin_target(&profile, &cred)
            .expect("勾选后应生成 SMB 目标")
            .expect("必须有目标");
        assert_eq!(target.host, "10.0.0.5");
        assert_eq!(target.port, 445, "注册表通道固定 SMB 445，不是 RDP 端口");
        assert_eq!(target.domain, "CORP");
        assert_eq!(target.username, "alice");
        assert!(matches!(target.secret, jsh_smb::SmbSecret::NtHash(_)));

        // 勾选但凭证不是 hash：明确拒绝，不能静默跳过或当成密码去连 SMB。
        let password_cred = Credential {
            username: "alice".into(),
            secret: Secret::Password("pw".into()),
        };
        assert!(rdp_restricted_admin_target(&profile, &password_cred).is_err());
    }

    /// 等待任意一个 SessionReady（不做 request_id 过滤，测试直接调用 runtime）。
    async fn next_ready(
        rx: &mut tokio::sync::broadcast::Receiver<Event>,
        dur: std::time::Duration,
    ) -> Option<SessionId> {
        let deadline = tokio::time::Instant::now() + dur;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            match tokio::time::timeout(left, rx.recv()).await {
                Ok(Ok(Event::SessionReady { session_id, .. })) => return Some(session_id),
                Ok(Ok(_)) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                _ => return None,
            }
        }
    }

    /// 原地重连：复用同一 SessionId，会话表不出现重复条目（本地 shell，无需外部服务）。
    #[tokio::test]
    async fn reconnect_in_place_reuses_session_id() {
        let dir = std::env::temp_dir().join(format!(
            "jsh_rt_reconnect_{}_{}",
            std::process::id(),
            jsh_core::ProfileId::next().get()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("test.db");
        let sqlite = Arc::new(SqliteStore::open(&db).expect("打开测试数据库"));
        let store = Arc::new(AppStore::new(
            sqlite.clone(),
            sqlite,
            Arc::new(InMemoryCredentialStore::default()),
        ));
        let profile = ConnectionProfile::new("local-demo", Protocol::Local, "localhost", 0);
        store.upsert_profile(&profile).expect("保存测试配置");

        let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let bus = Arc::new(EventBus::new(64));
        let verifier =
            Arc::new(KnownHostsStore::open(dir.join("known_hosts")).expect("打开 known_hosts"));
        let runtime = Arc::new(AppRuntime::new(
            bus.clone(),
            Some(store),
            verifier,
            Arc::new(SessionManager::new()),
            shell.into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
        ));
        let loop_rt = runtime.clone();
        let task = tokio::spawn(async move { loop_rt.run().await });
        let mut rx = bus.subscribe();

        let tab = TabId::next();
        bus.try_send_command(Command::OpenSession {
            profile_id: profile.id,
            tab_id: tab,
        })
        .expect("投递 OpenSession");
        let sid = next_ready(&mut rx, std::time::Duration::from_secs(15))
            .await
            .expect("首次本地会话未就绪");

        runtime
            .reconnect_in_place(sid, profile.id, tab)
            .await
            .expect("原地重连失败");

        let snap = runtime.sessions_snapshot();
        assert_eq!(snap.len(), 1, "重连后不应出现新旧两个会话");
        assert_eq!(snap[0].id, sid, "原地重连必须复用同一 SessionId");
        assert_ne!(
            snap[0].state,
            jsh_core::SessionState::Disconnected,
            "重连后会话不应处于 Disconnected"
        );

        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 连接级会话规格优先级：profile 覆盖 > 全局；空值/非法值回退全局；
    /// 「跟随窗口」用视口尺寸但保留连接级帧率。
    #[test]
    fn gfx_spec_profile_override_wins_and_empty_falls_back() {
        use crate::settings::GraphicsSettings;
        let global = GraphicsSettings {
            resolution: "1600x900".into(),
            fps: 30,
            decode: "auto".into(),
            rdp_share: Default::default(),
        };
        let mut profile = ConnectionProfile::new("rdp", Protocol::Rdp, "h", 3389);
        assert_eq!(
            GfxSessionSpec::from_profile(&global, None, Some(&profile)),
            GfxSessionSpec {
                width: 1600,
                height: 900,
                fps: 30
            },
            "未配置时跟随全局"
        );
        profile
            .options
            .extra
            .insert(jsh_core::RDP_RESOLUTION_EXTRA.into(), "1280x720".into());
        profile
            .options
            .extra
            .insert(jsh_core::RDP_FPS_EXTRA.into(), "60".into());
        assert_eq!(
            GfxSessionSpec::from_profile(&global, None, Some(&profile)),
            GfxSessionSpec {
                width: 1280,
                height: 720,
                fps: 60
            },
            "profile 覆盖必须优先于全局"
        );
        // 跟随窗口：分辨率取视口，帧率仍是连接级 60。
        profile
            .options
            .extra
            .insert(jsh_core::RDP_RESOLUTION_EXTRA.into(), "window".into());
        assert_eq!(
            GfxSessionSpec::from_profile(&global, Some((1000, 700)), Some(&profile)),
            GfxSessionSpec {
                width: 1000,
                height: 700,
                fps: 60
            }
        );
        // 非 RDP 协议不应用 RDP 覆盖（即使 extra 里残留）。
        let ssh = ConnectionProfile::new("ssh", Protocol::Ssh, "h", 22);
        assert_eq!(
            GfxSessionSpec::from_profile(&global, None, Some(&ssh)),
            GfxSessionSpec {
                width: 1600,
                height: 900,
                fps: 30
            }
        );
    }

    /// 会话视口：全局固定分辨率时视口变化不触发 resize；连接级「跟随窗口」才触发。
    #[test]
    fn runtime_session_viewport_respects_profile_override() {
        let dir = std::env::temp_dir().join(format!(
            "jsh_rt_viewport_{}_{}",
            std::process::id(),
            jsh_core::ProfileId::next().get()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sqlite = Arc::new(SqliteStore::open(dir.join("test.db")).unwrap());
        let store = Arc::new(AppStore::new(
            sqlite.clone(),
            sqlite,
            Arc::new(InMemoryCredentialStore::default()),
        ));
        let mut profile = ConnectionProfile::new("rdp-vp", Protocol::Rdp, "127.0.0.1", 3389);
        store.upsert_profile(&profile).unwrap();
        let sessions = Arc::new(SessionManager::new());
        let sid = sessions
            .begin_connect_with_tab(
                profile.id,
                TabId::next(),
                "rdp-vp",
                jsh_core::TabKind::RdpView,
            )
            .unwrap();
        let runtime = AppRuntime::new(
            Arc::new(EventBus::new(16)),
            Some(store.clone()),
            Arc::new(KnownHostsStore::open(dir.join("known_hosts")).unwrap()),
            sessions,
            "cmd.exe".into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
        );

        // 全局默认固定 1600×900：视口变化不影响有效规格。
        assert!(runtime
            .set_gfx_viewport_for_session(sid, 1000, 700)
            .is_none());
        assert_eq!(runtime.gfx_spec_for_session(sid).width, 1600);

        // 连接级「跟随窗口」+ 60fps：视口第一次上报即产生新规格。
        profile
            .options
            .extra
            .insert(jsh_core::RDP_RESOLUTION_EXTRA.into(), "window".into());
        profile
            .options
            .extra
            .insert(jsh_core::RDP_FPS_EXTRA.into(), "60".into());
        store.upsert_profile(&profile).unwrap();
        let spec = runtime
            .set_gfx_viewport_for_session(sid, 1200, 800)
            .expect("跟随窗口应返回新规格");
        assert_eq!((spec.width, spec.height, spec.fps), (1200, 800, 60));
        // 相同视口重复上报不再触发。
        assert!(runtime
            .set_gfx_viewport_for_session(sid, 1200, 800)
            .is_none());

        // 改回固定档位：有效规格只看档位，不再随视口变化。
        profile
            .options
            .extra
            .insert(jsh_core::RDP_RESOLUTION_EXTRA.into(), "1920x1080".into());
        store.upsert_profile(&profile).unwrap();
        assert_eq!(
            runtime.gfx_spec_for_session(sid),
            GfxSessionSpec {
                width: 1920,
                height: 1080,
                fps: 60
            }
        );
        assert!(runtime
            .set_gfx_viewport_for_session(sid, 1400, 1000)
            .is_none());
        assert_eq!(
            runtime.gfx_spec_for_session(sid),
            GfxSessionSpec {
                width: 1920,
                height: 1080,
                fps: 60
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn open_session_missing_profile_returns_error_not_local_shell() {
        let dir = std::env::temp_dir().join(format!(
            "jsh_rt_missing_{}_{}",
            std::process::id(),
            jsh_core::ProfileId::next().get()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sqlite = Arc::new(SqliteStore::open(dir.join("test.db")).unwrap());
        let store = Arc::new(AppStore::new(
            sqlite.clone(),
            sqlite,
            Arc::new(InMemoryCredentialStore::default()),
        ));
        let runtime = AppRuntime::new(
            Arc::new(EventBus::new(16)),
            Some(store),
            Arc::new(KnownHostsStore::open(dir.join("known_hosts")).unwrap()),
            Arc::new(SessionManager::new()),
            "cmd.exe".into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
        );
        let err = runtime
            .open_session(jsh_core::ProfileId(999_999), jsh_core::TabId::next())
            .await
            .expect_err("缺失 profile 必须报错");
        assert!(err.to_string().contains("连接不存在"), "{err}");
        assert!(!runtime
            .sessions
            .sessions()
            .iter()
            .any(|s| s.profile_id == jsh_core::ProfileId(999_999)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sftp_slot_lazy_without_handle_becomes_unavailable() {
        let lazy = SftpSlot::lazy();
        assert!(lazy.is_capable(), "SSH 会话懒初始化完成前仍视为支持 SFTP");
        assert!(lazy.current().is_none());
        assert!(lazy.ensure(None).await.is_none());
        assert!(!lazy.is_capable(), "初始化失败后应标记为不支持 SFTP");
        // 再次调用直接返回 None，不重复尝试初始化。
        assert!(lazy.ensure(None).await.is_none());

        let unavailable = SftpSlot::unavailable();
        assert!(!unavailable.is_capable());
        assert!(unavailable.ensure(None).await.is_none());
    }

    #[tokio::test]
    async fn clear_active_if_match_async_clears_only_matching_session() {
        let active = Arc::new(tokio::sync::Mutex::new(Some(SessionId(5))));
        clear_active_if_match_async(&active, SessionId(6)).await;
        assert_eq!(*active.lock().await, Some(SessionId(5)));
        clear_active_if_match_async(&active, SessionId(5)).await;
        assert_eq!(*active.lock().await, None);
    }

    #[tokio::test]
    async fn reconnect_rejects_deleted_profile_without_local_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "jsh_rt_reconnect_missing_{}_{}",
            std::process::id(),
            jsh_core::ProfileId::next().get()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sqlite = Arc::new(SqliteStore::open(dir.join("test.db")).unwrap());
        let store = Arc::new(AppStore::new(
            sqlite.clone(),
            sqlite,
            Arc::new(InMemoryCredentialStore::default()),
        ));
        let profile = ConnectionProfile::new("gone", Protocol::Local, "localhost", 0);
        store.upsert_profile(&profile).unwrap();
        let sessions = Arc::new(SessionManager::new());
        let tab = sessions.add_tab(jsh_core::Tab::new(jsh_core::TabKind::Terminal, "gone"));
        let sid = sessions
            .begin_connect_with_tab(profile.id, tab, "gone", jsh_core::TabKind::Terminal)
            .unwrap();
        store.delete_profile(profile.id).unwrap();
        let runtime = AppRuntime::new(
            Arc::new(EventBus::new(16)),
            Some(store),
            Arc::new(KnownHostsStore::open(dir.join("known_hosts")).unwrap()),
            sessions,
            "cmd.exe".into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
        );
        let err = runtime
            .reconnect_in_place(sid, profile.id, tab)
            .await
            .expect_err("profile 已删除时重连必须拒绝");
        assert!(err.to_string().contains("连接不存在"), "{err}");
        assert!(runtime.runtimes.is_empty(), "不得降级启动本地 shell");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn open_session_registers_audit_identity_before_side_effects() {
        let dir = std::env::temp_dir().join(format!(
            "jsh_rt_audit_{}_{}",
            std::process::id(),
            jsh_core::ProfileId::next().get()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sqlite = Arc::new(SqliteStore::open(dir.join("test.db")).unwrap());
        let store = Arc::new(AppStore::new(
            sqlite.clone(),
            sqlite,
            Arc::new(InMemoryCredentialStore::default()),
        ));
        let mut profile = ConnectionProfile::new("audit-local", Protocol::Local, "127.0.0.1", 0);
        profile.options.login_cleanup = true;
        store
            .put_credential(
                &profile.credential_ref,
                &Credential {
                    username: "local".into(),
                    secret: Secret::Password(String::new()),
                },
            )
            .unwrap();
        store.upsert_profile(&profile).unwrap();
        let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let audit = Arc::new(crate::audit::AuditLogger::new(dir.join("logs")));
        let mut runtime = AppRuntime::new(
            Arc::new(EventBus::new(64)),
            Some(store),
            Arc::new(KnownHostsStore::open(dir.join("known_hosts")).unwrap()),
            Arc::new(SessionManager::new()),
            shell.into(),
            true,
            dir.clone(),
            audit.clone(),
        );
        // 活动会话共享句柄：set_active_session / close_session 必须同步更新。
        let shared_active = Arc::new(std::sync::Mutex::new(None));
        runtime.attach_active_state(shared_active.clone());
        let sid = runtime
            .open_session(profile.id, TabId::next())
            .await
            .expect("本地会话应建立");
        assert_eq!(*shared_active.lock().unwrap(), Some(sid));
        assert_eq!(runtime.active_session_id().await, Some(sid));
        // 不经过事件桥/ SessionReady，直接写服务端动作：必须已有正确主机归属。
        audit.log_server_change(sid, "test-action", "ok");
        let day = chrono::Local::now().format("%Y-%m-%d").to_string();
        let hour = chrono::Local::now().format("%H").to_string();
        let log_path = dir.join("logs").join(day).join(hour).join("commands.log");
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            text.contains("audit-local | 127.0.0.1 | SERVER-CHANGE"),
            "{text}"
        );
        assert!(text.contains("LOGIN-CLEANUP-AUDIT | LOGIN |"), "{text}");
        runtime.close_session(sid).await;
        // close_session 必须自行调用 audit.finish_session（写 LOGOUT）并清空活动会话。
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            text.contains("LOGIN-CLEANUP-AUDIT | LOGOUT |"),
            "close_session 未收尾审计: {text}"
        );
        assert_eq!(*shared_active.lock().unwrap(), None);
        assert_eq!(runtime.active_session_id().await, None);
        // 关闭后再次 finish_session 幂等安全（open 失败清理路径不再重复调用）。
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_pty_does_not_clear_headless_marking() {
        let dir = std::env::temp_dir().join(format!(
            "jsh_rt_headless_{}_{}",
            std::process::id(),
            jsh_core::ProfileId::next().get()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sqlite = Arc::new(SqliteStore::open(dir.join("test.db")).unwrap());
        let store = Arc::new(AppStore::new(
            sqlite.clone(),
            sqlite,
            Arc::new(InMemoryCredentialStore::default()),
        ));
        let profile = ConnectionProfile::new("headless-local", Protocol::Local, "localhost", 0);
        store.upsert_profile(&profile).unwrap();
        let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let runtime = AppRuntime::new(
            Arc::new(EventBus::new(64)),
            Some(store),
            Arc::new(KnownHostsStore::open(dir.join("known_hosts")).unwrap()),
            Arc::new(SessionManager::new()),
            shell.into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
        );
        let tab = TabId::next();
        runtime.mark_headless_tab(tab);
        let sid = runtime
            .open_session(profile.id, tab)
            .await
            .expect("本地会话应建立");
        assert!(runtime.is_headless_session(sid), "MCP 发起的会话应保持无头标记");
        runtime.write_pty_direct(sid, b"echo hi\r").await;
        assert!(
            runtime.is_headless_session(sid),
            "终端输入不得清除无头会话标记（否则桌面前端会弹出可见标签）"
        );
        runtime.close_session(sid).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconnect_in_place_preserves_headless_marking() {
        let dir = std::env::temp_dir().join(format!(
            "jsh_rt_headless_reconnect_{}_{}",
            std::process::id(),
            jsh_core::ProfileId::next().get()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sqlite = Arc::new(SqliteStore::open(dir.join("test.db")).unwrap());
        let store = Arc::new(AppStore::new(
            sqlite.clone(),
            sqlite,
            Arc::new(InMemoryCredentialStore::default()),
        ));
        let profile = ConnectionProfile::new("headless-reconnect", Protocol::Local, "localhost", 0);
        store.upsert_profile(&profile).unwrap();
        let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let runtime = AppRuntime::new(
            Arc::new(EventBus::new(64)),
            Some(store),
            Arc::new(KnownHostsStore::open(dir.join("known_hosts")).unwrap()),
            Arc::new(SessionManager::new()),
            shell.into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
        );
        let tab = TabId::next();
        runtime.mark_headless_tab(tab);
        let sid = runtime
            .open_session(profile.id, tab)
            .await
            .expect("本地会话应建立");
        assert!(runtime.is_headless_session(sid));
        runtime
            .reconnect_in_place(sid, profile.id, tab)
            .await
            .expect("原地重连应成功");
        assert!(
            runtime.is_headless_session(sid),
            "重连后必须恢复无头标记（MCP reconnect 不得弹出 GUI 标签）"
        );
        runtime.close_session(sid).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 当远端 Shell 未发送 OSC 7 时，从终端提示符行提取当前绝对工作目录：
/// - POSIX 经典提示符：`root@host:/tmp# `、`ubuntu@vm:/var/log$ `、`root@host:~# `
/// - 方括号提示符：`[root@host /tmp]# `、`[user@host /etc]$ `
/// - Windows 提示符：`PS C:\Users\user> `、`C:\Users\user>`
fn detect_cwd_from_prompt(chunk: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(chunk);
    // 剥离 ANSI CSI / OSC / 单字符转义序列。
    let mut clean = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if i < bytes.len() && bytes[i] == b']' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else if i < bytes.len() {
                i += 1;
            }
        } else {
            let ch = text[i..].chars().next()?;
            clean.push(ch);
            i += ch.len_utf8();
        }
    }

    let line = clean
        .rsplit(|c| c == '\n' || c == '\r')
        .map(str::trim)
        .find(|l| !l.is_empty())?;

    // 1) Windows 提示符：`PS C:\Users\user>` 或 `C:\Users\user>`
    if let Some(body) = line.strip_suffix('>') {
        let path = body.trim().strip_prefix("PS ").map(str::trim).unwrap_or(body.trim());
        let pb = path.as_bytes();
        if pb.len() >= 3
            && pb[0].is_ascii_alphabetic()
            && pb[1] == b':'
            && (pb[2] == b'\\' || pb[2] == b'/')
            && !path.contains('\t')
        {
            return Some(path.to_string());
        }
    }

    // 2) POSIX 提示符末尾必须是 `#`、`$` 或 `%`
    let body = line
        .strip_suffix('#')
        .or_else(|| line.strip_suffix('$'))
        .or_else(|| line.strip_suffix('%'))?
        .trim_end();

    // 2a) `[user@host /abs/path]`
    if let Some(inner) = body.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if let Some((who, path)) = inner.rsplit_once(' ') {
            if who.contains('@') {
                return normalize_prompt_posix_path(who, path.trim());
            }
        }
    }

    // 2b) `user@host:/abs/path` 或 `user@host:~`
    if let Some((who, path)) = body.rsplit_once(':') {
        if who.contains('@') && !who.contains(' ') {
            return normalize_prompt_posix_path(who, path.trim());
        }
    }

    None
}

fn normalize_prompt_posix_path(who: &str, raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains(' ') || raw.contains('\t') {
        return None;
    }
    if raw.starts_with('/') {
        let trimmed = raw.trim_end_matches('/');
        return Some(if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        });
    }
    if raw == "~" || raw.starts_with("~/") {
        let user = who.split('@').next().unwrap_or("").trim_start_matches('[');
        if user == "root" {
            return Some(if raw == "~" {
                "/root".to_string()
            } else {
                format!("/root/{}", &raw[2..]).trim_end_matches('/').to_string()
            });
        }
    }
    None
}
