//! 内置 MCP HTTP 服务端（运行在 GUI 主进程内，复用同一 `AppState`，无需启动第二个进程）：
//! - 默认监听 `127.0.0.1:18923`，可在设置中修改为任意监听地址与端口；
//! - **强制 Bearer Token 鉴权**：所有 `/mcp` 请求必须携带 `Authorization: Bearer <token>`，
//!   采用常量时间比对，缺 token 或错误一律返回 `401 Unauthorized`；
//! - Token 加密存储在凭证保险库（`CredentialStore`，AES-256-GCM / OS keyring），不写明文设置；
//!   首次生成或重置时仅完整显示一次，后续可通过输入保险库主口令校验后查看历史 Token；
//! - 所有配置（监听地址/端口、授权级别、连接范围、Token）修改后实时生效。

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsh_core::{Credential, CredentialRef, Secret};
use jsh_mcp::server::JshMcpServer;
use rand::RngCore;
use serde::Serialize;
use serde_json::json;
#[cfg(test)]
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, RwLock};

use crate::mcp_grants::McpGrants;
use crate::settings::AppSettings;
use crate::state::AppState;

/// 凭证保险库内存储内置 MCP HTTP Bearer Token 的固定键名。
pub const MCP_HTTP_TOKEN_REF: &str = "jokershell:mcp-http-token";

/// HTTP 请求体上限（4 MiB，防止恶意超大包打爆内存）。
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// HTTP 请求头行数上限。
const MAX_HEADER_LINES: usize = 128;
/// HTTP 请求头总字节上限 / 单行上限。
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
/// 请求头读取总超时 / 请求体读取超时。
const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
const BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// 返回给前端设置页的实时状态快照（绝不包含明文 Token）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpHttpStatus {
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
    /// 凭证后端模式（"vault" 时查看历史 Token 需要输入主口令；"keyring" 时由系统密钥环保护）。
    pub auth_requires_vault_passphrase: bool,
    /// 凭证库锁定/不可用时无法读取 Token 状态：此时 `has_token=false` 不代表尚未生成。
    pub token_locked: bool,
    /// 读取 Token 状态失败的原因（例如保险库已锁定）；正常时为 `None`。
    pub token_error: Option<String>,
}

/// 应用配置后的返回值：`newly_generated_token` 仅在首次启用自动生成 Token 时返回一次。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpHttpApplyResult {
    pub status: McpHttpStatus,
    pub newly_generated_token: Option<String>,
}

struct RunningListener {
    bind_addr: String,
    shutdown_tx: watch::Sender<bool>,
}

/// 进程内 MCP HTTP 服务端管理器（挂载在 `AppState` 上，跨窗口/设置页实时共享）。
pub struct McpHttpManager {
    listener: Mutex<Option<RunningListener>>,
    last_error: Mutex<Option<String>>,
    live_server: Arc<RwLock<Option<Arc<JshMcpServer>>>>,
    live_token: Arc<RwLock<String>>,
    /// 串行化 reconcile（绑定/持久化/切换监听器），避免并发应用设置交错。
    reconcile_lock: tokio::sync::Mutex<()>,
}

impl Default for McpHttpManager {
    fn default() -> Self {
        Self {
            listener: Mutex::new(None),
            last_error: Mutex::new(None),
            live_server: Arc::new(RwLock::new(None)),
            live_token: Arc::new(RwLock::new(String::new())),
            reconcile_lock: tokio::sync::Mutex::new(()),
        }
    }
}

/// 生成 256-bit 高熵随机 Bearer Token（格式：`jsh_mcp_<64位小写十六进制>`）。
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(8 + 64);
    out.push_str("jsh_mcp_");
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 脱敏显示 Token：只露出前缀与末 6 位，绝不泄露完整凭证。
pub fn mask_token(token: &str) -> String {
    if token.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 14 {
        return "••••••••".to_string();
    }
    let tail: String = chars[chars.len() - 6..].iter().collect();
    format!("jsh_mcp_••••••••••••{tail}")
}

/// 常量时间字节比对，防时序侧信道。
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn validate_host_port(host: &str, port: u16) -> Result<(String, u16), String> {
    let clean = host.trim();
    if clean.is_empty() {
        return Err("监听地址不能为空（默认 127.0.0.1）".into());
    }
    if clean.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("监听地址不能包含空白或控制字符".into());
    }
    if port < 1024 {
        return Err("监听端口必须在 1024–65535 之间".into());
    }
    Ok((clean.to_string(), port))
}

fn format_url(host: &str, port: u16) -> String {
    // 0.0.0.0 / :: 绑定所有网卡时，客户端示例 URL 用 127.0.0.1 更方便本机直接粘贴。
    let display_host = match host {
        "0.0.0.0" | "::" => "127.0.0.1",
        h if h.contains(':') && !h.starts_with('[') => return format!("http://[{h}]:{port}/mcp"),
        h => h,
    };
    format!("http://{display_host}:{port}/mcp")
}

fn format_bind_addr(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn build_grants_from_settings(settings: &AppSettings) -> McpGrants {
    let level = settings.mcp_http.grant_level.trim().to_ascii_lowercase();
    let dangerous = level == "dangerous";
    let write = dangerous || level == "write";
    McpGrants {
        write,
        dangerous,
        tools: Vec::new(),
        local_fs: settings.mcp_http.allow_local_fs,
        tags: settings.mcp_allowed_tags.clone(),
        hosts: settings.mcp_allowed_hosts.clone(),
    }
}

/// 读取已存 Token 的结果：必须区分「确实不存在」与「保险库锁定/存储不可用」，
/// 否则锁定态会被误判为首次启用并尝试覆盖 Token。
#[derive(Debug, Clone, PartialEq, Eq)]
enum StoredToken {
    Found(String),
    Absent,
    Locked(String),
    Unavailable(String),
}

fn is_missing_credential_error(err: &jsh_core::DomainError) -> bool {
    use jsh_core::DomainError;
    match err {
        DomainError::UserError { message } => {
            message.contains("未找到凭证") || message.to_ascii_lowercase().contains("not found")
        }
        // KeyringCredentialStore 将 keyring 的 NoEntry 包装为 StorageError("读取凭证失败: No matching credential found")。
        DomainError::StorageError { detail } => {
            let d = detail.to_ascii_lowercase();
            d.contains("no matching credential")
                || d.contains("no matching entry")
                || d.contains("noentry")
                || d.contains("not found")
                || d.contains("未找到凭证")
        }
        _ => false,
    }
}

fn is_locked_auth_error(err: &jsh_core::DomainError) -> Option<String> {
    match err {
        jsh_core::DomainError::AuthError { reason }
            if reason.contains("未解锁") || reason.contains("锁定") =>
        {
            Some(reason.clone())
        }
        _ => None,
    }
}

fn load_stored_token(state: &AppState) -> StoredToken {
    let Some(store) = state.store.as_ref() else {
        return StoredToken::Unavailable("未启用持久化存储，无法读取 MCP Auth Token".to_string());
    };
    match store.credential(&CredentialRef::new(MCP_HTTP_TOKEN_REF)) {
        Ok(cred) => match cred.secret {
            Secret::Password(s) if !s.trim().is_empty() => StoredToken::Found(s),
            _ => StoredToken::Absent,
        },
        Err(e) if is_locked_auth_error(&e).is_some() => StoredToken::Locked(
            "凭证保险库已锁定，请先解锁（在设置中输入主口令）后再操作内置 MCP HTTP 服务"
                .to_string(),
        ),
        Err(e) if is_missing_credential_error(&e) => StoredToken::Absent,
        Err(e) => StoredToken::Unavailable(format!("读取 MCP Auth Token 失败: {e}")),
    }
}

fn save_stored_token(state: &AppState, token: &str) -> Result<(), String> {
    let store = state
        .store
        .as_ref()
        .ok_or_else(|| "未启用持久化存储，无法保存 MCP Auth Token".to_string())?;
    store
        .put_credential(
            &CredentialRef::new(MCP_HTTP_TOKEN_REF),
            &Credential {
                username: "mcp-http".into(),
                secret: Secret::Password(token.to_string()),
            },
        )
        .map_err(|e| {
            if is_locked_auth_error(&e).is_some() {
                "凭证保险库已锁定，请先解锁（在设置中输入主口令）后再保存 MCP Auth Token"
                    .to_string()
            } else {
                format!("保存 MCP Auth Token 到保险库失败: {e}")
            }
        })
}

impl McpHttpManager {
    /// 构建基于当前 `AppState` 与 `AppSettings` 的实时 `JshMcpServer` 实例。
    /// 返回 `(server, startup_audit_summary)`；`__startup__` 审计仅在监听器真正启动时记录，
    /// 避免每次 reconcile（热更新/停止/失败）都写入重复启动记录。
    fn build_server(state: Arc<AppState>, settings: &AppSettings) -> (Arc<JshMcpServer>, String) {
        let grants = build_grants_from_settings(settings);
        let audit_path = state.data_dir.join("logs").join("mcp-audit.log");
        let mut srv = JshMcpServer::new(Arc::new(crate::mcp_server::AppBackend::new(state)));
        // HTTP 模式运行在 GUI 进程内，进程 cwd 不是 AI 客户端工作目录（安装版通常是安装目录）。
        srv.clear_caller_cwd();
        let server = Arc::new(srv);
        grants.apply(&server);
        if let Err(e) = server.set_audit_file(&audit_path) {
            tracing::warn!("内置 MCP HTTP 审计文件不可写 {}: {e}", audit_path.display());
        }
        let startup_summary = format!("policy: {}", grants.describe());
        (server, startup_summary)
    }

    /// 按最新 `AppSettings` 实时对齐内置 MCP HTTP 服务（热更新策略/Token，或热启停监听器）。
    pub async fn reconcile(
        &self,
        state: Arc<AppState>,
        settings: &AppSettings,
    ) -> Result<McpHttpApplyResult, String> {
        let _apply_guard = self.reconcile_lock.lock().await;

        // 0) 关闭路径：无条件停止监听器，不校验 host/port（允许草稿非法时也能 Stop）。
        if !settings.mcp_http.enabled {
            self.stop_listener();
            *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return Ok(McpHttpApplyResult {
                status: self.status(&state, settings),
                newly_generated_token: None,
            });
        }

        let (host, port) = validate_host_port(&settings.mcp_http.host, settings.mcp_http.port)?;
        let desired_bind = format_bind_addr(&host, port);

        // 1) 强制 Auth：读取已有 Token。锁定/存储不可用时必须在任何变更前失败，
        //    绝不把「读不到」当成「不存在」而生成/覆盖新 Token。
        let mut newly_generated: Option<String> = None;
        let token = match load_stored_token(&state) {
            StoredToken::Found(existing) => existing,
            StoredToken::Absent => {
                let fresh = generate_token();
                newly_generated = Some(fresh.clone());
                fresh
            }
            StoredToken::Locked(msg) | StoredToken::Unavailable(msg) => {
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
                return Err(msg);
            }
        };

        // 2) 若监听地址未变且已在运行：无需重启端口，仅热更新策略/Token。
        let already_same = {
            let guard = self.listener.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .map(|l| l.bind_addr == desired_bind)
                .unwrap_or(false)
        };
        if already_same {
            if let Some(fresh) = newly_generated.as_deref() {
                if let Err(e) = save_stored_token(&state, fresh) {
                    *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.clone());
                    return Err(e);
                }
            }
            let (server, _summary) = Self::build_server(state.clone(), settings);
            *self.live_server.write().await = Some(server);
            *self.live_token.write().await = token;
            *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return Ok(McpHttpApplyResult {
                status: self.status(&state, settings),
                newly_generated_token: newly_generated,
            });
        }

        // 3) 先绑定新地址，再持久化新 Token，最后才停止旧监听器/提交切换：
        //    任一步失败都保留旧监听器与原策略/Token，不会让服务因改配置失败而消失。
        let listener = match TcpListener::bind(&desired_bind).await {
            Ok(l) => l,
            Err(e) => {
                let msg = format!("绑定 {desired_bind} 失败: {e}");
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
                return Err(msg);
            }
        };
        let actual_addr: SocketAddr = match listener.local_addr() {
            Ok(addr) => addr,
            Err(e) => {
                let msg = format!("读取监听地址失败: {e}");
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
                return Err(msg);
            }
        };
        // 新生成的 Token 仅在绑定成功后落盘；保存失败则放弃新监听器（尚未 spawn，drop 即释放端口）。
        if let Some(fresh) = newly_generated.as_deref() {
            if let Err(e) = save_stored_token(&state, fresh) {
                drop(listener);
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.clone());
                return Err(e);
            }
        }

        let (server, startup_summary) = Self::build_server(state.clone(), settings);
        self.stop_listener();
        *self.live_server.write().await = Some(server.clone());
        *self.live_token.write().await = token;
        server.record_audit(
            "__startup__",
            jsh_mcp::AuthDecision::Allowed,
            &startup_summary,
        );

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let live_server = self.live_server.clone();
        let live_token = self.live_token.clone();
        let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNS));
        let bind_host = host.clone();

        tokio::spawn(async move {
            tracing::info!("内置 MCP HTTP 服务已监听 http://{actual_addr}/mcp（强制 Bearer Auth）");
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                                    tracing::warn!("MCP HTTP 并发连接数已达上限（{MAX_CONCURRENT_CONNS}），拒绝新连接");
                                    drop(stream);
                                    continue;
                                };
                                let srv = live_server.clone();
                                let tok = live_token.clone();
                                // 每条连接的本地地址即请求实际到达的本机网卡 IP：
                                // 非回环绑定时据此允许同源 Host/Origin，同时拒绝任意外部域名。
                                let local_ip = stream.local_addr().ok().map(|a| a.ip());
                                let policy = HttpHostPolicy {
                                    bind_host: bind_host.clone(),
                                    local_ip,
                                };
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    handle_http_conn_with_policy(
                                        stream,
                                        srv,
                                        tok,
                                        policy,
                                        HEADER_TIMEOUT,
                                        BODY_TIMEOUT,
                                    )
                                    .await;
                                });
                            }
                            Err(e) => {
                                tracing::warn!("MCP HTTP accept 失败: {e}");
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
            tracing::info!("内置 MCP HTTP 服务已停止（{actual_addr}）");
        });

        *self.listener.lock().unwrap_or_else(|e| e.into_inner()) = Some(RunningListener {
            bind_addr: desired_bind,
            shutdown_tx,
        });
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;

        Ok(McpHttpApplyResult {
            status: self.status(&state, settings),
            newly_generated_token: newly_generated,
        })
    }

    /// 停止监听（幂等，不依赖 host/port 是否合法）。
    pub fn stop_listener(&self) {
        if let Some(old) = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = old.shutdown_tx.send(true);
        }
        if let Ok(mut token) = self.live_token.try_write() {
            token.clear();
        }
    }

    /// 轮换（重新生成）Bearer Token：先落盘到加密保险库，成功后才热替换内存 Token（旧 Token 失效）。
    pub async fn rotate_token(
        &self,
        state: &AppState,
        settings: &AppSettings,
    ) -> Result<(McpHttpStatus, String), String> {
        let fresh = generate_token();
        save_stored_token(state, &fresh)?;
        *self.live_token.write().await = fresh.clone();
        Ok((self.status(state, settings), fresh))
    }

    /// 查看历史 Token：使用主口令保险库时必须校验主口令，校验通过后才返回明文。
    pub fn reveal_token(
        &self,
        state: &AppState,
        passphrase: Option<&str>,
    ) -> Result<String, String> {
        if let Some(vault) = state.vault.as_ref() {
            let pass = passphrase
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    if vault.is_unlocked() {
                        "请输入凭证保险库主口令以查看历史 Auth Token".to_string()
                    } else {
                        "凭证保险库已锁定，请输入主口令以查看历史 Auth Token".to_string()
                    }
                })?;
            let key = CredentialRef::new(MCP_HTTP_TOKEN_REF);
            // 直接以主口令临时解密读取 Token：锁定且无 vault.key 时也能正确查看，
            // 不需要调用方预先 unlock，也不改变全局锁定状态。
            let cred = vault.get_with_passphrase(&key, pass).map_err(|e| match e {
                jsh_core::DomainError::AuthError { .. } => {
                    "主口令不正确，无法查看历史 Auth Token".to_string()
                }
                jsh_core::DomainError::UserError { message } if message.contains("未找到凭证") => {
                    "尚未生成 MCP Auth Token（请先开启内置 MCP HTTP 服务）".to_string()
                }
                other => format!("读取 MCP Auth Token 失败: {other}"),
            })?;
            return match cred.secret {
                Secret::Password(s) if !s.trim().is_empty() => Ok(s),
                _ => Err("尚未生成 MCP Auth Token（请先开启内置 MCP HTTP 服务）".to_string()),
            };
        }
        match load_stored_token(state) {
            StoredToken::Found(token) => Ok(token),
            StoredToken::Absent => {
                Err("尚未生成 MCP Auth Token（请先开启内置 MCP HTTP 服务）".to_string())
            }
            StoredToken::Locked(msg) | StoredToken::Unavailable(msg) => Err(msg),
        }
    }

    /// 返回当前状态快照（不含明文 Token）。
    pub fn status(&self, state: &AppState, settings: &AppSettings) -> McpHttpStatus {
        let guard = self.listener.lock().unwrap_or_else(|e| e.into_inner());
        let running = guard.is_some();
        let bind_addr = guard
            .as_ref()
            .map(|l| l.bind_addr.clone())
            .unwrap_or_else(|| format_bind_addr(&settings.mcp_http.host, settings.mcp_http.port));
        drop(guard);

        let (has_token, token_mask, token_locked, token_error) = match load_stored_token(state) {
            StoredToken::Found(token) => (true, mask_token(&token), false, None),
            StoredToken::Absent => (false, String::new(), false, None),
            StoredToken::Locked(msg) => (false, String::new(), true, Some(msg)),
            StoredToken::Unavailable(msg) => (false, String::new(), false, Some(msg)),
        };

        McpHttpStatus {
            running,
            enabled: settings.mcp_http.enabled,
            host: settings.mcp_http.host.clone(),
            port: settings.mcp_http.port,
            bind_addr,
            url: format_url(&settings.mcp_http.host, settings.mcp_http.port),
            has_token,
            token_mask,
            last_error: self
                .last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            grant_level: settings.mcp_http.grant_level.clone(),
            allow_local_fs: settings.mcp_http.allow_local_fs,
            allowed_tags: settings.mcp_allowed_tags.clone(),
            allowed_hosts: settings.mcp_allowed_hosts.clone(),
            auth_requires_vault_passphrase: state.vault.is_some(),
            token_locked,
            token_error,
        }
    }
}

// ─── 轻量 HTTP/1.1 MCP Streamable HTTP 处理器 ──────────────────────────────

/// 最大并发 HTTP 连接数（防止本地未鉴权连接耗尽句柄/内存）。
const MAX_CONCURRENT_CONNS: usize = 64;

#[derive(Debug)]
struct HttpHead {
    method: String,
    path: String,
    content_length: usize,
    auth_header: Option<String>,
    host_header: Option<String>,
    origin_header: Option<String>,
    expect_continue: bool,
    has_chunked_te: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum HttpHeadError {
    Eof,
    Timeout,
    TooLarge(&'static str),
    BadRequest(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
enum HttpBodyError {
    Eof,
    Timeout,
}

/// 按字节上限读取一行（不一次性无界分配）；返回 None 表示流已在行首结束。
async fn read_line_limited(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
) -> Result<Option<String>, HttpHeadError> {
    let mut buf = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|_| HttpHeadError::TooLarge("请求头读取失败"))?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                return Err(HttpHeadError::TooLarge("请求头行过长"));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            return Err(HttpHeadError::TooLarge("请求头行过长"));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
}

async fn read_line_timed(
    reader: &mut BufReader<TcpStream>,
    limit: usize,
    deadline: Instant,
) -> Result<String, HttpHeadError> {
    let remaining = remaining_until(deadline).ok_or(HttpHeadError::Timeout)?;
    match tokio::time::timeout(remaining, read_line_limited(reader, limit)).await {
        Err(_) => Err(HttpHeadError::Timeout),
        Ok(Err(e)) => Err(e),
        Ok(Ok(Some(line))) => Ok(line),
        Ok(Ok(None)) => Err(HttpHeadError::Eof),
    }
}

async fn read_http_head_with(
    reader: &mut BufReader<TcpStream>,
    timeout: Duration,
    max_header_bytes: usize,
    max_header_line: usize,
) -> Result<HttpHead, HttpHeadError> {
    let deadline = Instant::now() + timeout;
    let req_line = read_line_timed(reader, max_header_line, deadline).await?;
    if req_line.len() > max_header_bytes {
        return Err(HttpHeadError::TooLarge("请求头超过大小上限"));
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/").to_string();

    let mut content_length: Option<usize> = None;
    let mut auth_header: Option<String> = None;
    let mut host_header: Option<String> = None;
    let mut origin_header: Option<String> = None;
    let mut expect_continue = false;
    let mut has_chunked_te = false;
    let mut header_bytes = req_line.len();
    let mut saw_end = false;
    for _ in 0..MAX_HEADER_LINES {
        let line = read_line_timed(reader, max_header_line, deadline).await?;
        header_bytes = header_bytes.saturating_add(line.len());
        if header_bytes > max_header_bytes {
            return Err(HttpHeadError::TooLarge("请求头超过大小上限"));
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            saw_end = true;
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "content-length" => {
                    let parsed: usize = val
                        .parse()
                        .map_err(|_| HttpHeadError::BadRequest("无效的 Content-Length"))?;
                    if let Some(prev) = content_length {
                        if prev != parsed {
                            return Err(HttpHeadError::BadRequest("冲突的 Content-Length 头"));
                        }
                    }
                    content_length = Some(parsed);
                }
                "transfer-encoding" => {
                    if val.to_ascii_lowercase().contains("chunked") {
                        has_chunked_te = true;
                    }
                }
                "authorization" => {
                    auth_header = Some(val.to_string());
                }
                "host" => {
                    host_header = Some(val.to_string());
                }
                "origin" => {
                    origin_header = Some(val.to_string());
                }
                "expect" if val.eq_ignore_ascii_case("100-continue") => {
                    expect_continue = true;
                }
                _ => {}
            }
        }
    }
    if !saw_end {
        return Err(HttpHeadError::TooLarge("请求头行数过多"));
    }
    Ok(HttpHead {
        method,
        path,
        content_length: content_length.unwrap_or(0),
        auth_header,
        host_header,
        origin_header,
        expect_continue,
        has_chunked_te,
    })
}

async fn read_http_body_with(
    reader: &mut BufReader<TcpStream>,
    content_length: usize,
    timeout: Duration,
) -> Result<Vec<u8>, HttpBodyError> {
    if content_length == 0 {
        return Ok(Vec::new());
    }
    let mut body = vec![0u8; content_length];
    match tokio::time::timeout(timeout, reader.read_exact(&mut body)).await {
        Ok(Ok(_)) => Ok(body),
        Ok(Err(_)) => Err(HttpBodyError::Eof),
        Err(_) => Err(HttpBodyError::Timeout),
    }
}

async fn send_http_error(
    stream: &mut TcpStream,
    status: &str,
    message: &str,
    extra_headers: &[(&str, &str)],
) {
    let body = json!({
        "jsonrpc": "2.0",
        "error": { "code": -32600, "message": message }
    })
    .to_string();
    let _ = write_http_response(stream, status, "application/json", &body, extra_headers).await;
}

fn cors_headers_for(origin: Option<&str>) -> Vec<(&str, &str)> {
    match origin {
        Some(o) => vec![("Access-Control-Allow-Origin", o), ("Vary", "Origin")],
        None => Vec::new(),
    }
}

/// 当前监听器的 Host/Origin 校验策略：
/// - 回环绑定：仅允许回环 Host/Origin（保持 DNS Rebinding 防护）；
/// - 非回环绑定（0.0.0.0/::/LAN IP）：允许配置的绑定主机、当前连接实际到达的本机网卡 IP
///   以及回环地址；拒绝任意外部域名/其他主机。
#[derive(Debug, Clone)]
struct HttpHostPolicy {
    bind_host: String,
    local_ip: Option<IpAddr>,
}

impl HttpHostPolicy {
    #[cfg(test)]
    fn loopback() -> Self {
        Self {
            bind_host: "127.0.0.1".to_string(),
            local_ip: None,
        }
    }

    fn host_allowed(&self, host_header: &str) -> bool {
        parse_authority_host(host_header)
            .map(|name| host_matches_policy(&name, &self.bind_host, self.local_ip))
            .unwrap_or(false)
    }

    fn origin_allowed(&self, origin: &str) -> bool {
        let o = origin.trim();
        let rest = o
            .strip_prefix("http://")
            .or_else(|| o.strip_prefix("https://"));
        let Some(rest) = rest else {
            return false;
        };
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') {
            return false;
        }
        parse_authority_host(authority)
            .map(|name| host_matches_policy(&name, &self.bind_host, self.local_ip))
            .unwrap_or(false)
    }
}

fn normalize_host_text(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_lowercase();
    if s.starts_with('[') && s.ends_with(']') && s.len() >= 2 {
        s = s[1..s.len() - 1].to_string();
    }
    s.trim_end_matches('.').to_string()
}

fn normalize_ip_addr(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

fn is_loopback_hostname(name: &str) -> bool {
    let n = normalize_host_text(name);
    if n == "localhost" {
        return true;
    }
    n.parse::<IpAddr>()
        .map(|ip| normalize_ip_addr(ip).is_loopback())
        .unwrap_or(false)
}

/// 从 Host/Origin 的 authority（可带端口，IPv6 用 [] 包裹）解析出规范化主机名。
fn parse_authority_host(authority: &str) -> Option<String> {
    let trimmed = authority.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            if port.is_empty()
                || !port.chars().all(|c| c.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return None;
            }
        }
        return Some(host.to_string());
    }
    let mut parts = lower.split(':');
    let host = parts.next().unwrap_or("");
    if host.is_empty() {
        return None;
    }
    if let Some(port) = parts.next() {
        if parts.next().is_some() {
            return None;
        }
        if port.is_empty()
            || !port.chars().all(|c| c.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return None;
        }
    }
    Some(host.to_string())
}

fn host_matches_policy(name: &str, bind_host: &str, local_ip: Option<IpAddr>) -> bool {
    let normalized = normalize_host_text(name);
    // 回环 Host/Origin 始终允许（0.0.0.0 绑定后通过 127.0.0.1/localhost 访问也正常）。
    if is_loopback_hostname(&normalized) {
        return true;
    }
    let bind_norm = normalize_host_text(bind_host);
    if is_loopback_hostname(&bind_norm) {
        return false;
    }
    if normalized == bind_norm {
        return true;
    }
    if let (Ok(a), Ok(b)) = (normalized.parse::<IpAddr>(), bind_norm.parse::<IpAddr>()) {
        if normalize_ip_addr(a) == normalize_ip_addr(b) {
            return true;
        }
    }
    if let Some(local_ip) = local_ip {
        if let Ok(a) = normalized.parse::<IpAddr>() {
            if normalize_ip_addr(a) == normalize_ip_addr(local_ip) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
async fn handle_http_conn(
    stream: TcpStream,
    live_server: Arc<RwLock<Option<Arc<JshMcpServer>>>>,
    live_token: Arc<RwLock<String>>,
) {
    handle_http_conn_with_policy(
        stream,
        live_server,
        live_token,
        HttpHostPolicy::loopback(),
        HEADER_TIMEOUT,
        BODY_TIMEOUT,
    )
    .await;
}

#[cfg(test)]
async fn handle_http_conn_with_timeouts(
    stream: TcpStream,
    live_server: Arc<RwLock<Option<Arc<JshMcpServer>>>>,
    live_token: Arc<RwLock<String>>,
    header_timeout: Duration,
    body_timeout: Duration,
) {
    handle_http_conn_with_policy(
        stream,
        live_server,
        live_token,
        HttpHostPolicy::loopback(),
        header_timeout,
        body_timeout,
    )
    .await;
}

async fn handle_http_conn_with_policy(
    stream: TcpStream,
    live_server: Arc<RwLock<Option<Arc<JshMcpServer>>>>,
    live_token: Arc<RwLock<String>>,
    policy: HttpHostPolicy,
    header_timeout: Duration,
    body_timeout: Duration,
) {
    let mut reader = BufReader::new(stream);
    let head = match read_http_head_with(
        &mut reader,
        header_timeout,
        MAX_HEADER_BYTES,
        MAX_HEADER_LINE_BYTES,
    )
    .await
    {
        Ok(head) => head,
        Err(HttpHeadError::Eof) => return,
        Err(HttpHeadError::Timeout) => {
            send_http_error(
                reader.get_mut(),
                "408 Request Timeout",
                "Request header timeout",
                &[],
            )
            .await;
            return;
        }
        Err(HttpHeadError::TooLarge(msg)) => {
            send_http_error(
                reader.get_mut(),
                "431 Request Header Fields Too Large",
                msg,
                &[],
            )
            .await;
            return;
        }
        Err(HttpHeadError::BadRequest(msg)) => {
            send_http_error(reader.get_mut(), "400 Bad Request", msg, &[]).await;
            return;
        }
    };

    // 防 DNS Rebinding：Host 必须匹配监听配置/当前连接本地网卡 IP（回环绑定只允许回环）。
    if let Some(host) = head.host_header.as_deref() {
        if !policy.host_allowed(host) {
            send_http_error(
                reader.get_mut(),
                "403 Forbidden",
                "Forbidden: untrusted Host header",
                &[],
            )
            .await;
            return;
        }
    }

    // MCP Streamable HTTP 安全规范：存在 Origin 头时必须校验来源，拒绝不可信浏览器源。
    let allowed_origin = match head.origin_header.as_deref() {
        None => None,
        Some(origin) if policy.origin_allowed(origin) => Some(origin),
        Some(_) => {
            send_http_error(
                reader.get_mut(),
                "403 Forbidden",
                "Forbidden: untrusted Origin header",
                &[],
            )
            .await;
            return;
        }
    };
    let cors_headers = cors_headers_for(allowed_origin);

    // CORS 预检无需鉴权/请求体：在分配与读取 Body 之前直接响应，避免未鉴权
    // OPTIONS 携带大 Content-Length 触发内存分配。
    if head.method.eq_ignore_ascii_case("OPTIONS") {
        let _ = write_http_response(
            reader.get_mut(),
            "204 No Content",
            "text/plain",
            "",
            &cors_headers,
        )
        .await;
        return;
    }

    if head.has_chunked_te {
        send_http_error(
            reader.get_mut(),
            "501 Not Implemented",
            "Transfer-Encoding: chunked is not supported; use Content-Length",
            &cors_headers,
        )
        .await;
        return;
    }

    // 在发送 100 Continue 和分配/读取 Body 之前先完成 Bearer 鉴权（OPTIONS / GET /health 除外），
    // 防止未鉴权客户端通过大 Content-Length 触发内存分配或慢速占位。
    let needs_auth = !head.method.eq_ignore_ascii_case("OPTIONS")
        && !(head.method.eq_ignore_ascii_case("GET") && head.path == "/health")
        && (head.path == "/mcp" || head.path == "/");
    if needs_auth {
        let expected = live_token.read().await.clone();
        if !verify_bearer(&expected, head.auth_header.as_deref()) {
            let mut extra = vec![("WWW-Authenticate", "Bearer realm=\"JokerShell MCP\"")];
            extra.extend_from_slice(&cors_headers);
            let _ = write_http_response(
                reader.get_mut(),
                "401 Unauthorized",
                "application/json; charset=utf-8",
                r#"{"jsonrpc":"2.0","error":{"code":-32001,"message":"Unauthorized: missing or invalid Bearer token"}}"#,
                &extra,
            )
            .await;
            return;
        }
    }

    if head.content_length > MAX_BODY_BYTES {
        send_http_error(
            reader.get_mut(),
            "413 Payload Too Large",
            "Request body too large",
            &cors_headers,
        )
        .await;
        return;
    }

    if head.expect_continue {
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n"),
        )
        .await;
    }

    let body = match read_http_body_with(&mut reader, head.content_length, body_timeout).await {
        Ok(body) => body,
        Err(HttpBodyError::Timeout) => {
            send_http_error(
                reader.get_mut(),
                "408 Request Timeout",
                "Request body timeout",
                &cors_headers,
            )
            .await;
            return;
        }
        Err(HttpBodyError::Eof) => {
            send_http_error(
                reader.get_mut(),
                "400 Bad Request",
                "Incomplete request body",
                &cors_headers,
            )
            .await;
            return;
        }
    };

    let stream = reader.into_inner();
    dispatch_http(
        stream,
        &head.method,
        &head.path,
        head.auth_header.as_deref(),
        allowed_origin,
        &body,
        live_server,
        live_token,
    )
    .await;
}

fn verify_bearer(expected: &str, auth_header: Option<&str>) -> bool {
    let supplied = auth_header
        .and_then(|h| {
            let trimmed = h.trim();
            // 必须按字节比较前缀：直接对 &str 做 `trimmed[..7]` 在多字节 UTF-8
            // 字符跨越第 7 字节时会 panic（未鉴权请求可触发进程 abort）。
            let bytes = trimmed.as_bytes();
            if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"bearer ") {
                trimmed.get(7..).map(str::trim)
            } else {
                None
            }
        })
        .unwrap_or("");
    !expected.is_empty() && ct_eq(expected.as_bytes(), supplied.as_bytes())
}

async fn dispatch_http(
    mut stream: TcpStream,
    method: &str,
    path: &str,
    auth_header: Option<&str>,
    allowed_origin: Option<&str>,
    body: &[u8],
    live_server: Arc<RwLock<Option<Arc<JshMcpServer>>>>,
    live_token: Arc<RwLock<String>>,
) {
    let cors_headers = cors_headers_for(allowed_origin);

    // CORS 预检
    if method.eq_ignore_ascii_case("OPTIONS") {
        let _ = write_http_response(
            &mut stream,
            "204 No Content",
            "text/plain",
            "",
            &cors_headers,
        )
        .await;
        return;
    }

    // 健康检查（不暴露敏感信息）
    if method.eq_ignore_ascii_case("GET") && path == "/health" {
        let payload = json!({
            "ok": true,
            "service": "jokershell-mcp",
            "version": env!("CARGO_PKG_VERSION"),
        })
        .to_string();
        let _ = write_http_response(
            &mut stream,
            "200 OK",
            "application/json; charset=utf-8",
            &payload,
            &cors_headers,
        )
        .await;
        return;
    }

    if path != "/mcp" && path != "/" {
        let _ = write_http_response(
            &mut stream,
            "404 Not Found",
            "application/json; charset=utf-8",
            r#"{"error":"Not Found; MCP endpoint is POST /mcp"}"#,
            &cors_headers,
        )
        .await;
        return;
    }

    // 强制 Bearer Token 鉴权（常量时间比对，防御直接调用 dispatch_http 的路径）
    let expected = live_token.read().await.clone();
    if !verify_bearer(&expected, auth_header) {
        let mut extra = vec![("WWW-Authenticate", "Bearer realm=\"JokerShell MCP\"")];
        extra.extend_from_slice(&cors_headers);
        let _ = write_http_response(
            &mut stream,
            "401 Unauthorized",
            "application/json; charset=utf-8",
            r#"{"jsonrpc":"2.0","error":{"code":-32001,"message":"Unauthorized: missing or invalid Bearer token"}}"#,
            &extra,
        )
        .await;
        return;
    }

    let allow_cors = {
        let mut h = vec![("Allow", "POST, OPTIONS")];
        h.extend_from_slice(&cors_headers);
        h
    };

    if method.eq_ignore_ascii_case("GET") {
        // 无状态 Streamable HTTP JSON 端点：对 GET /mcp 返回 405（MCP 2025-03-26 规范）。
        let _ = write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            "application/json; charset=utf-8",
            r#"{"error":"Use POST /mcp with JSON-RPC 2.0 payload"}"#,
            &allow_cors,
        )
        .await;
        return;
    }

    if !method.eq_ignore_ascii_case("POST") {
        let _ = write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            "application/json; charset=utf-8",
            r#"{"error":"Method Not Allowed"}"#,
            &allow_cors,
        )
        .await;
        return;
    }

    let Some(server) = live_server.read().await.clone() else {
        let _ = write_http_response(
            &mut stream,
            "503 Service Unavailable",
            "application/json; charset=utf-8",
            r#"{"jsonrpc":"2.0","error":{"code":-32000,"message":"MCP server not ready"}}"#,
            &cors_headers,
        )
        .await;
        return;
    };

    let body_str = match std::str::from_utf8(body) {
        Ok(s) => s.trim(),
        Err(_) => {
            let _ = write_http_response(
                &mut stream,
                "400 Bad Request",
                "application/json; charset=utf-8",
                r#"{"jsonrpc":"2.0","error":{"code":-32700,"message":"Invalid UTF-8 body"}}"#,
                &cors_headers,
            )
            .await;
            return;
        }
    };

    // JSON-RPC 解析/校验（含单条、批量、空批次 []、解析错误、通知）统一交给
    // JshMcpServer::handle_line，与 stdio 行为保持一致；传输层只负责映射
    // Some(response) → 200 JSON，None（纯通知/全通知批次）→ 202 Accepted。
    match server.handle_line(body_str).await {
        Some(resp) => {
            let payload = serde_json::to_string(&resp).unwrap_or_default();
            let _ = write_http_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                &payload,
                &cors_headers,
            )
            .await;
        }
        None => {
            // 通知（notifications/initialized 等无 id 请求）按规范返回 202 Accepted。
            let _ = write_http_response(
                &mut stream,
                "202 Accepted",
                "application/json",
                "",
                &cors_headers,
            )
            .await;
        }
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
    extra_headers: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Methods: POST, GET, OPTIONS\r\n\
         Access-Control-Allow-Headers: Authorization, Content-Type, Accept, Mcp-Session-Id\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body.as_bytes()).await?;
    }
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsh_core::Result as JshResult;
    use jsh_mcp::server::{Backend, CallContext};

    struct DummyBackend;

    #[async_trait::async_trait]
    impl Backend for DummyBackend {
        async fn call_tool(
            &self,
            tool: &str,
            _args: &Value,
            _ctx: &CallContext,
        ) -> JshResult<Value> {
            Ok(json!({ "tool": tool, "ok": true }))
        }
    }

    #[test]
    fn token_generation_and_masking() {
        let t1 = generate_token();
        let t2 = generate_token();
        assert!(t1.starts_with("jsh_mcp_"));
        assert_eq!(t1.len(), 72);
        assert_ne!(t1, t2);
        let masked = mask_token(&t1);
        assert!(masked.contains("••••"));
        assert!(masked.ends_with(&t1[t1.len() - 6..]));
        assert!(ct_eq(t1.as_bytes(), t1.as_bytes()));
        assert!(!ct_eq(t1.as_bytes(), t2.as_bytes()));
    }

    #[tokio::test]
    async fn http_enforces_bearer_auth_and_handles_mcp_rpc() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = Arc::new(RwLock::new(Some(Arc::new(JshMcpServer::new(Arc::new(
            DummyBackend,
        ))))));
        let tok = Arc::new(RwLock::new("jsh_mcp_test_secret_token".to_string()));

        let srv_bg = srv.clone();
        let tok_bg = tok.clone();
        let handle = tokio::spawn(async move {
            for _ in 0..3 {
                if let Ok((stream, _)) = listener.accept().await {
                    handle_http_conn(stream, srv_bg.clone(), tok_bg.clone()).await;
                }
            }
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/mcp");

        // 1) 无 Token → 401
        let r1 = client
            .post(&url)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), 401);

        // 2) 错误 Token → 401
        let r2 = client
            .post(&url)
            .bearer_auth("wrong_token")
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), 401);

        // 3) 正确 Token → 200 OK 且返回完整 MCP 工具列表
        let r3 = client
            .post(&url)
            .bearer_auth("jsh_mcp_test_secret_token")
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), 200);
        let body: Value = r3.json().await.unwrap();
        assert!(body["result"]["tools"].as_array().unwrap().len() >= 30);

        let _ = handle.await;
    }

    async fn read_all_with_timeout(stream: &mut TcpStream) -> String {
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn http_head_reader_enforces_timeout_and_line_limit() {
        // 1) 慢速/断流请求头必须在总超时后返回 Timeout。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut c = TcpStream::connect(addr).await.unwrap();
            c.write_all(b"POST /mcp HTTP/1.1\r\n").await.unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        });
        let (server_stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(server_stream);
        let err = read_http_head_with(
            &mut reader,
            Duration::from_millis(120),
            MAX_HEADER_BYTES,
            MAX_HEADER_LINE_BYTES,
        )
        .await
        .unwrap_err();
        assert_eq!(err, HttpHeadError::Timeout);
        let _ = client.await;

        // 2) 超长单行（无换行）在达到上限时立即拒绝，不能无界累积。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut c = TcpStream::connect(addr).await.unwrap();
            let _ = c.write_all(b"GET / HTTP/1.1\r\nX-Big: ").await;
            let _ = c.write_all(&vec![b'a'; 4096]).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });
        let (server_stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(server_stream);
        let err = read_http_head_with(&mut reader, Duration::from_secs(1), MAX_HEADER_BYTES, 256)
            .await
            .unwrap_err();
        assert!(matches!(err, HttpHeadError::TooLarge(_)), "{err:?}");
        let _ = client.await;

        // 3) Content-Length 非数字必须返回 400 而不是静默当 0。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut c = TcpStream::connect(addr).await.unwrap();
            c.write_all(b"POST /mcp HTTP/1.1\r\nContent-Length: nope\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        let (server_stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(server_stream);
        let err = read_http_head_with(
            &mut reader,
            Duration::from_secs(1),
            MAX_HEADER_BYTES,
            MAX_HEADER_LINE_BYTES,
        )
        .await
        .unwrap_err();
        assert_eq!(err, HttpHeadError::BadRequest("无效的 Content-Length"));
        let _ = client.await;
    }

    #[test]
    fn verify_bearer_handles_non_ascii_and_multibyte_headers() {
        let expected = "jsh_mcp_secret";
        assert!(verify_bearer(expected, Some("Bearer jsh_mcp_secret")));
        assert!(verify_bearer(expected, Some(" bearer jsh_mcp_secret ")));
        assert!(verify_bearer(expected, Some("BEARER jsh_mcp_secret")));
        // 多字节字符跨越第 7 字节或紧邻前缀：必须返回 false 而不是 panic。
        for header in [
            "éééé",
            "Bearer é",
            "Beareré",
            "ééééééé",
            "Bearer ",
            "Bearer",
            "not bearer token",
            "",
        ] {
            assert!(!verify_bearer(expected, Some(header)), "{header}");
        }
        assert!(!verify_bearer("", Some("Bearer ")));
    }

    #[tokio::test]
    async fn http_conn_non_ascii_authorization_returns_401_without_panic() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = Arc::new(RwLock::new(Some(Arc::new(JshMcpServer::new(Arc::new(
            DummyBackend,
        ))))));
        let tok = Arc::new(RwLock::new("jsh_mcp_test_secret_token".to_string()));
        let srv2 = srv.clone();
        let tok2 = tok.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_http_conn(stream, srv2, tok2).await;
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let req = "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: éééé\r\nContent-Length: 0\r\n\r\n";
        client.write_all(req.as_bytes()).await.unwrap();
        let resp = read_all_with_timeout(&mut client).await;
        assert!(resp.starts_with("HTTP/1.1 401 "), "{resp}");
        let _ = server.await;
    }

    #[tokio::test]
    async fn options_preflight_responds_before_reading_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = Arc::new(RwLock::new(Some(Arc::new(JshMcpServer::new(Arc::new(
            DummyBackend,
        ))))));
        let tok = Arc::new(RwLock::new("jsh_mcp_test_secret_token".to_string()));
        let srv2 = srv.clone();
        let tok2 = tok.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_http_conn_with_timeouts(
                stream,
                srv2,
                tok2,
                Duration::from_secs(1),
                Duration::from_millis(150),
            )
            .await;
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        // 声明 4 MiB 但一个字节 body 都不发；应在 150ms body 超时前直接返回 204。
        client
            .write_all(
                b"OPTIONS /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://localhost\r\nContent-Length: 4194304\r\n\r\n",
            )
            .await
            .unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(1), read_all_with_timeout(&mut client))
            .await
            .expect("OPTIONS 不应等待 Body");
        assert!(resp.starts_with("HTTP/1.1 204 "), "{resp}");
        assert!(
            resp.contains("Access-Control-Allow-Origin: http://localhost"),
            "{resp}"
        );
        let _ = server.await;
    }

    #[tokio::test]
    async fn http_body_reader_times_out_on_incomplete_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut c = TcpStream::connect(addr).await.unwrap();
            c.write_all(b"123").await.unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        });
        let (server_stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(server_stream);
        let err = read_http_body_with(&mut reader, 10, Duration::from_millis(120))
            .await
            .unwrap_err();
        assert_eq!(err, HttpBodyError::Timeout);
        let _ = client.await;
    }

    #[tokio::test]
    async fn http_conn_returns_431_for_oversize_header_and_408_for_body_timeout() {
        // 431：超长请求头行。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = Arc::new(RwLock::new(Some(Arc::new(JshMcpServer::new(Arc::new(
            DummyBackend,
        ))))));
        let tok = Arc::new(RwLock::new("jsh_mcp_test_secret_token".to_string()));
        let srv2 = srv.clone();
        let tok2 = tok.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_http_conn(stream, srv2, tok2).await;
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut big = Vec::from(&b"POST /mcp HTTP/1.1\r\nX-Big: "[..]);
        big.extend_from_slice(&vec![b'a'; MAX_HEADER_LINE_BYTES + 1024]);
        big.extend_from_slice(b"\r\n\r\n");
        let _ = client.write_all(&big).await;
        let resp = read_all_with_timeout(&mut client).await;
        assert!(resp.starts_with("HTTP/1.1 431 "), "{resp}");
        let _ = server.await;

        // 408：已鉴权请求声明请求体但迟迟不发送，短超时下应返回 408。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv3 = srv.clone();
        let tok3 = tok.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_http_conn_with_timeouts(
                stream,
                srv3,
                tok3,
                Duration::from_millis(500),
                Duration::from_millis(120),
            )
            .await;
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer jsh_mcp_test_secret_token\r\nContent-Length: 10\r\n\r\n",
            )
            .await
            .unwrap();
        let resp = read_all_with_timeout(&mut client).await;
        assert!(resp.starts_with("HTTP/1.1 408 "), "{resp}");
        let _ = server.await;

        // 401 优先于 Body 读取：未鉴权请求即使声明了 Content-Length 且不发 Body，也应立即返回 401。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv4 = srv.clone();
        let tok4 = tok.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_http_conn_with_timeouts(
                stream,
                srv4,
                tok4,
                Duration::from_millis(500),
                Duration::from_secs(10),
            )
            .await;
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 1024\r\n\r\n")
            .await
            .unwrap();
        let resp = read_all_with_timeout(&mut client).await;
        assert!(resp.starts_with("HTTP/1.1 401 "), "{resp}");
        let _ = server.await;

        // 403：非本机 Origin 触发 DNS Rebinding / CSRF 防护。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_http_conn(stream, srv, tok).await;
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let resp = read_all_with_timeout(&mut client).await;
        assert!(resp.starts_with("HTTP/1.1 403 "), "{resp}");
        let _ = server.await;
    }

    // ── 第二轮审计回归测试 ──────────────────────────────────────────────

    use jsh_core::CredentialStore as _;

    async fn spawn_test_conn_with(
        policy: HttpHostPolicy,
        header_timeout: Duration,
        body_timeout: Duration,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = Arc::new(RwLock::new(Some(Arc::new(JshMcpServer::new(Arc::new(
            DummyBackend,
        ))))));
        let tok = Arc::new(RwLock::new("jsh_mcp_test_secret_token".to_string()));
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_http_conn_with_policy(stream, srv, tok, policy, header_timeout, body_timeout)
                .await;
        });
        (addr, handle)
    }

    async fn spawn_test_conn(policy: HttpHostPolicy) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        spawn_test_conn_with(policy, Duration::from_secs(1), Duration::from_secs(1)).await
    }

    async fn raw_tcp_request(addr: SocketAddr, req: &str) -> String {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(req.as_bytes()).await.unwrap();
        read_all_with_timeout(&mut client).await
    }

    fn mcp_http_test_state_with(
        creds: Arc<dyn jsh_core::CredentialStore>,
        vault: Option<Arc<jsh_store::Vault>>,
    ) -> (AppState, std::path::PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "jsh_mcp_http_test_{}_{}_{}",
            std::process::id(),
            stamp,
            seq
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sqlite = Arc::new(jsh_store::SqliteStore::open(dir.join("test.db")).unwrap());
        let store = Arc::new(jsh_store::AppStore::new(sqlite.clone(), sqlite, creds));
        let bus = Arc::new(jsh_protocol::EventBus::new(16));
        let verifier = Arc::new(jsh_store::KnownHostsStore::open(dir.join("known_hosts")).unwrap());
        let runtime = Arc::new(crate::runtime::AppRuntime::new(
            bus.clone(),
            Some(store.clone()),
            verifier.clone(),
            Arc::new(jsh_session::SessionManager::new()),
            "mcp-http-test".into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
        ));
        let app = AppState {
            bus,
            runtime: runtime.clone(),
            store: Some(store),
            vault,
            data_dir: dir.join("data"),
            no_vault_auto_unlock: false,
            active_sid: Arc::new(std::sync::Mutex::new(None)),
            audit: Arc::new(crate::audit::AuditLogger::new(dir.join("logs"))),
            ftp_sessions: Arc::new(dashmap::DashMap::new()),
            smb_sessions: Arc::new(dashmap::DashMap::new()),
            gfx_hub: Arc::new(crate::gfx_hub::GfxHub::default()),
            known_hosts: verifier,
            transfers: runtime.transfers(),
            mcp_http: Arc::new(McpHttpManager::default()),
        };
        (app, dir)
    }

    fn mcp_http_test_state() -> (AppState, std::path::PathBuf) {
        let creds: Arc<dyn jsh_core::CredentialStore> =
            Arc::new(jsh_store::InMemoryCredentialStore::default());
        mcp_http_test_state_with(creds, None)
    }

    fn http_test_settings(enabled: bool, host: &str, port: u16) -> AppSettings {
        let mut s = AppSettings::default();
        s.mcp_http.enabled = enabled;
        s.mcp_http.host = host.to_string();
        s.mcp_http.port = port;
        s
    }

    fn free_loopback_port() -> u16 {
        for _ in 0..32 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            if port >= 1024 {
                return port;
            }
        }
        panic!("无法获取 1024 以上空闲端口");
    }

    #[test]
    fn host_and_origin_policy_handles_loopback_and_non_loopback_binds() {
        let loopback = HttpHostPolicy::loopback();
        assert!(loopback.host_allowed("127.0.0.1:18923"));
        assert!(loopback.host_allowed("localhost"));
        assert!(loopback.host_allowed("[::1]:18923"));
        assert!(!loopback.host_allowed("192.168.1.10:18923"));
        assert!(!loopback.host_allowed("evil.example"));
        assert!(loopback.origin_allowed("http://localhost:5173"));
        assert!(!loopback.origin_allowed("https://evil.example"));

        let lan_ip: IpAddr = "192.168.1.10".parse().unwrap();
        let wildcard = HttpHostPolicy {
            bind_host: "0.0.0.0".into(),
            local_ip: Some(lan_ip),
        };
        assert!(wildcard.host_allowed("192.168.1.10:18923"));
        assert!(wildcard.host_allowed("127.0.0.1:18923"));
        assert!(wildcard.host_allowed("localhost:18923"));
        assert!(!wildcard.host_allowed("evil.example"));
        assert!(!wildcard.host_allowed("192.168.1.99:18923"));
        assert!(wildcard.origin_allowed("http://192.168.1.10:18923"));
        assert!(!wildcard.origin_allowed("https://evil.example"));

        let configured = HttpHostPolicy {
            bind_host: "192.168.1.10".into(),
            local_ip: Some(lan_ip),
        };
        assert!(configured.host_allowed("192.168.1.10:18923"));
        assert!(!configured.host_allowed("10.0.0.5:18923"));
    }

    #[tokio::test]
    async fn http_conn_accepts_non_loopback_host_and_rejects_foreign_host_and_origin() {
        let policy = HttpHostPolicy {
            bind_host: "0.0.0.0".into(),
            local_ip: Some("192.168.1.10".parse().unwrap()),
        };
        // 非回环绑定：Host=本机网卡 IP 且 Origin 同源 → 允许并回显 CORS。
        let (addr, handle) = spawn_test_conn(policy.clone()).await;
        let resp = raw_tcp_request(
            addr,
            "GET /health HTTP/1.1\r\nHost: 192.168.1.10:18923\r\nOrigin: http://192.168.1.10:18923\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 "), "{resp}");
        assert!(
            resp.contains("Access-Control-Allow-Origin: http://192.168.1.10:18923"),
            "{resp}"
        );
        let _ = handle.await;

        // 外部 Host 必须拒绝（防 DNS Rebinding）。
        let (addr, handle) = spawn_test_conn(policy.clone()).await;
        let resp = raw_tcp_request(
            addr,
            "GET /health HTTP/1.1\r\nHost: evil.example:18923\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 "), "{resp}");
        let _ = handle.await;

        // 非回环绑定下外部 Origin 也必须拒绝，且不能回显 CORS。
        let (addr, handle) = spawn_test_conn(policy).await;
        let resp = raw_tcp_request(
            addr,
            "GET /health HTTP/1.1\r\nHost: 192.168.1.10:18923\r\nOrigin: https://evil.example\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 "), "{resp}");
        assert!(!resp.contains("Access-Control-Allow-Origin"), "{resp}");
        let _ = handle.await;

        // 回环绑定仍拒绝 LAN IP Host。
        let (addr, handle) = spawn_test_conn(HttpHostPolicy::loopback()).await;
        let resp = raw_tcp_request(
            addr,
            "GET /health HTTP/1.1\r\nHost: 192.168.1.10:18923\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 "), "{resp}");
        let _ = handle.await;
    }

    #[tokio::test]
    async fn cors_origin_echoed_on_post_success_and_error_responses() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        // 1) 允许 Origin 的 POST 成功响应必须回显 ACAO（200）。
        let (addr, handle) = spawn_test_conn(HttpHostPolicy::loopback()).await;
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://localhost:5173\r\nAuthorization: Bearer jsh_mcp_test_secret_token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp = raw_tcp_request(addr, &req).await;
        assert!(resp.starts_with("HTTP/1.1 200 "), "{resp}");
        assert!(
            resp.contains("Access-Control-Allow-Origin: http://localhost:5173"),
            "{resp}"
        );
        assert!(resp.contains("Vary: Origin"), "{resp}");
        let _ = handle.await;

        // 2) 无 Origin 的成功响应不得带 ACAO。
        let (addr, handle) = spawn_test_conn(HttpHostPolicy::loopback()).await;
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer jsh_mcp_test_secret_token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp = raw_tcp_request(addr, &req).await;
        assert!(resp.starts_with("HTTP/1.1 200 "), "{resp}");
        assert!(!resp.contains("Access-Control-Allow-Origin"), "{resp}");
        let _ = handle.await;

        // 3) 允许 Origin 的 401 错误响应也必须回显 ACAO + Vary。
        let (addr, handle) = spawn_test_conn(HttpHostPolicy::loopback()).await;
        let resp = raw_tcp_request(
            addr,
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://localhost\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 401 "), "{resp}");
        assert!(
            resp.contains("Access-Control-Allow-Origin: http://localhost"),
            "{resp}"
        );
        assert!(resp.contains("Vary: Origin"), "{resp}");
        let _ = handle.await;

        // 4) 允许 Origin 的 405 方法错误响应也必须回显 ACAO。
        let (addr, handle) = spawn_test_conn(HttpHostPolicy::loopback()).await;
        let resp = raw_tcp_request(
            addr,
            "GET /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://localhost\r\nAuthorization: Bearer jsh_mcp_test_secret_token\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 405 "), "{resp}");
        assert!(
            resp.contains("Access-Control-Allow-Origin: http://localhost"),
            "{resp}"
        );
        let _ = handle.await;

        // 5) 不允许的 Origin → 403 且绝不回显 ACAO。
        let (addr, handle) = spawn_test_conn(HttpHostPolicy::loopback()).await;
        let resp = raw_tcp_request(
            addr,
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 "), "{resp}");
        assert!(!resp.contains("Access-Control-Allow-Origin"), "{resp}");
        let _ = handle.await;
    }

    #[tokio::test]
    async fn cors_origin_echoed_on_body_timeout_error() {
        let (addr, handle) = spawn_test_conn_with(
            HttpHostPolicy::loopback(),
            Duration::from_secs(1),
            Duration::from_millis(120),
        )
        .await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://localhost\r\nAuthorization: Bearer jsh_mcp_test_secret_token\r\nContent-Length: 10\r\n\r\n",
            )
            .await
            .unwrap();
        let resp = read_all_with_timeout(&mut client).await;
        assert!(resp.starts_with("HTTP/1.1 408 "), "{resp}");
        assert!(
            resp.contains("Access-Control-Allow-Origin: http://localhost"),
            "{resp}"
        );
        let _ = handle.await;
    }

    #[tokio::test]
    async fn http_empty_batch_returns_invalid_request_error() {
        let (addr, handle) = spawn_test_conn(HttpHostPolicy::loopback()).await;
        let req = "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer jsh_mcp_test_secret_token\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n[]";
        let resp = raw_tcp_request(addr, req).await;
        assert!(resp.starts_with("HTTP/1.1 200 "), "{resp}");
        let (_, body) = resp.split_once("\r\n\r\n").unwrap();
        let v: Value = serde_json::from_str(body.trim()).unwrap();
        assert_eq!(v["error"]["code"], -32600, "{v}");
        let _ = handle.await;

        // 纯通知仍应返回 202 Accepted。
        let notification = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let (addr, handle) = spawn_test_conn(HttpHostPolicy::loopback()).await;
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer jsh_mcp_test_secret_token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            notification.len(),
            notification
        );
        let resp = raw_tcp_request(addr, &req).await;
        assert!(resp.starts_with("HTTP/1.1 202 "), "{resp}");
        let _ = handle.await;
    }

    #[tokio::test]
    async fn reconcile_disabled_stops_without_validating_host_or_port() {
        let (state, dir) = mcp_http_test_state();
        let manager = McpHttpManager::default();

        // 禁用态即使 host 为空 / port < 1024 也必须正常返回禁用状态。
        let invalid = http_test_settings(false, "", 80);
        let res = manager
            .reconcile(Arc::new(state.clone()), &invalid)
            .await
            .unwrap();
        assert!(!res.status.enabled && !res.status.running);

        // 先正常启动，再用非法 host/port 的禁用配置 Stop：必须无条件停止。
        let port = free_loopback_port();
        let enabled = http_test_settings(true, "127.0.0.1", port);
        let started = manager
            .reconcile(Arc::new(state.clone()), &enabled)
            .await
            .unwrap();
        assert!(started.status.running);
        let stopped = manager
            .reconcile(Arc::new(state.clone()), &invalid)
            .await
            .unwrap();
        assert!(!stopped.status.enabled);
        assert!(!stopped.status.running);
        assert!(manager.listener.lock().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconcile_bind_failure_does_not_persist_new_token() {
        let (state, dir) = mcp_http_test_state();
        let manager = McpHttpManager::default();
        // 非本机地址（TEST-NET-1）绑定必然失败，用于验证先绑定成功再落盘新 Token。
        let settings = http_test_settings(true, "203.0.113.1", 18923);
        let err = manager
            .reconcile(Arc::new(state.clone()), &settings)
            .await
            .unwrap_err();
        assert!(err.contains("绑定"), "{err}");
        let key = CredentialRef::new(MCP_HTTP_TOKEN_REF);
        assert!(
            state.store.as_ref().unwrap().credential(&key).is_err(),
            "绑定失败不得保存尚未展示的新 Token"
        );
        assert!(manager.listener.lock().unwrap().is_none());
        assert!(manager.live_token.read().await.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconcile_bind_failure_keeps_previous_listener_running() {
        let (state, dir) = mcp_http_test_state();
        let manager = McpHttpManager::default();
        let port = free_loopback_port();
        let first_settings = http_test_settings(true, "127.0.0.1", port);
        let first = manager
            .reconcile(Arc::new(state.clone()), &first_settings)
            .await
            .unwrap();
        let token = first.newly_generated_token.unwrap();
        assert!(first.status.running);

        let bad_settings = http_test_settings(true, "203.0.113.1", 18923);
        let err = manager
            .reconcile(Arc::new(state.clone()), &bad_settings)
            .await
            .unwrap_err();
        assert!(err.contains("绑定"), "{err}");

        let status = manager.status(&state, &bad_settings);
        assert!(status.running, "新地址绑定失败必须保留旧监听器");
        assert_eq!(status.bind_addr, format!("127.0.0.1:{port}"));
        assert!(status
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("绑定"));

        // 旧监听器仍可正常服务旧 Token。
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp = raw_tcp_request(format!("127.0.0.1:{port}").parse().unwrap(), &req).await;
        assert!(resp.starts_with("HTTP/1.1 200 "), "{resp}");
        manager.stop_listener();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn first_start_persists_token_after_bind_and_returns_it_once() {
        let (state, dir) = mcp_http_test_state();
        let manager = McpHttpManager::default();
        let port = free_loopback_port();
        let settings = http_test_settings(true, "127.0.0.1", port);
        let res = manager
            .reconcile(Arc::new(state.clone()), &settings)
            .await
            .unwrap();
        let tok = res
            .newly_generated_token
            .clone()
            .expect("首次启动应返回新 Token");
        assert!(tok.starts_with("jsh_mcp_"));
        let stored = state
            .store
            .as_ref()
            .unwrap()
            .credential(&CredentialRef::new(MCP_HTTP_TOKEN_REF))
            .unwrap();
        assert_eq!(stored.secret, Secret::Password(tok.clone()));
        assert!(res.status.running && res.status.has_token);
        assert_eq!(res.status.token_mask, mask_token(&tok));
        assert!(!res.status.token_locked);
        assert!(res.status.token_error.is_none());

        let again = manager
            .reconcile(Arc::new(state.clone()), &settings)
            .await
            .unwrap();
        assert!(again.newly_generated_token.is_none());
        assert!(again.status.running);
        assert_eq!(*manager.live_token.read().await, tok);
        manager.stop_listener();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn startup_audit_recorded_once_per_start_not_on_reconcile_noop_or_stop() {
        let (state, dir) = mcp_http_test_state();
        let manager = McpHttpManager::default();
        let port = free_loopback_port();
        let enabled = http_test_settings(true, "127.0.0.1", port);
        manager
            .reconcile(Arc::new(state.clone()), &enabled)
            .await
            .unwrap();
        let audit_path = state.data_dir.join("logs").join("mcp-audit.log");
        let startup_count = || {
            std::fs::read_to_string(&audit_path)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains("__startup__"))
                .count()
        };
        assert_eq!(startup_count(), 1);

        // 同地址热更新（策略/Token 刷新）不得重复写启动审计。
        manager
            .reconcile(Arc::new(state.clone()), &enabled)
            .await
            .unwrap();
        assert_eq!(startup_count(), 1);

        // 停止不得写启动审计。
        let disabled = http_test_settings(false, "127.0.0.1", port);
        manager
            .reconcile(Arc::new(state.clone()), &disabled)
            .await
            .unwrap();
        assert_eq!(startup_count(), 1);

        // 绑定失败也不得写启动审计。
        let bad = http_test_settings(true, "203.0.113.1", 18923);
        assert!(manager
            .reconcile(Arc::new(state.clone()), &bad)
            .await
            .is_err());
        assert_eq!(startup_count(), 1);
        manager.stop_listener();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn locked_vault_token_states_are_reported_and_protected() {
        let pass = "correct-horse-battery";
        let vault = Arc::new(jsh_store::Vault::in_memory().unwrap());
        vault.initialize(pass).unwrap();
        let token_ref = CredentialRef::new(MCP_HTTP_TOKEN_REF);
        vault
            .put(
                &token_ref,
                &Credential {
                    username: "mcp-http".into(),
                    secret: Secret::Password("jsh_mcp_existing_token".into()),
                },
            )
            .unwrap();
        let creds: Arc<dyn jsh_core::CredentialStore> = vault.clone();
        let (state, dir) = mcp_http_test_state_with(creds, Some(vault.clone()));
        let manager = McpHttpManager::default();
        let port = free_loopback_port();
        let settings = http_test_settings(true, "127.0.0.1", port);

        let first = manager
            .reconcile(Arc::new(state.clone()), &settings)
            .await
            .unwrap();
        assert!(first.newly_generated_token.is_none());
        assert!(first.status.running && first.status.has_token);
        assert_eq!(
            first.status.token_mask,
            mask_token("jsh_mcp_existing_token")
        );

        // 锁定保险库后：status 必须明确报告锁定而非“无 Token”。
        vault.lock().unwrap();
        let status = manager.status(&state, &settings);
        assert!(status.running);
        assert!(!status.has_token);
        assert!(status.token_locked, "锁定态必须标记 token_locked");
        assert!(status
            .token_error
            .as_deref()
            .unwrap_or_default()
            .contains("锁定"));

        let before = manager.live_token.read().await.clone();
        let err = manager
            .reconcile(Arc::new(state.clone()), &settings)
            .await
            .unwrap_err();
        assert!(err.contains("锁定") && err.contains("解锁"), "{err}");
        // 旧监听器、旧 Token 必须保持可用。
        assert_eq!(*manager.live_token.read().await, before);
        assert!(manager.status(&state, &settings).running);
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {before}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp = raw_tcp_request(format!("127.0.0.1:{port}").parse().unwrap(), &req).await;
        assert!(resp.starts_with("HTTP/1.1 200 "), "{resp}");

        // 锁定态轮换 Token：明确报错，且不改变内存中的 live Token。
        let err = manager.rotate_token(&state, &settings).await.unwrap_err();
        assert!(err.contains("锁定") && err.contains("解锁"), "{err}");
        assert_eq!(*manager.live_token.read().await, before);

        // 查看 Token：无主口令时提示锁定/主口令，有主口令可恢复原 Token 且不解锁保险库。
        let err = manager.reveal_token(&state, None).unwrap_err();
        assert!(err.contains("主口令"), "{err}");
        assert_eq!(
            manager.reveal_token(&state, Some(pass)).unwrap(),
            "jsh_mcp_existing_token"
        );
        assert!(!vault.is_unlocked());

        // 解锁后 status 恢复 has_token。
        vault.unlock(pass).unwrap();
        let status = manager.status(&state, &settings);
        assert!(status.has_token && !status.token_locked && status.token_error.is_none());
        manager.stop_listener();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
