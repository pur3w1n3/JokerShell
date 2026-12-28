//! 内置 MCP HTTP 服务端（运行在 GUI 主进程内，复用同一 `AppState`，无需启动第二个进程）：
//! - 默认监听 `127.0.0.1:18923`，可在设置中修改为任意监听地址与端口；
//! - **强制 Bearer Token 鉴权**：所有 `/mcp` 请求必须携带 `Authorization: Bearer <token>`，
//!   采用常量时间比对，缺 token 或错误一律返回 `401 Unauthorized`；
//! - Token 加密存储在凭证保险库（`CredentialStore`，AES-256-GCM / OS keyring），不写明文设置；
//!   首次生成或重置时仅完整显示一次，后续可通过输入保险库主口令校验后查看历史 Token；
//! - 所有配置（监听地址/端口、授权级别、连接范围、Token）修改后实时生效。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsh_core::{Credential, CredentialRef, Secret};
use jsh_mcp::server::JshMcpServer;
use rand::RngCore;
use serde::Serialize;
use serde_json::{json, Value};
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
}

impl Default for McpHttpManager {
    fn default() -> Self {
        Self {
            listener: Mutex::new(None),
            last_error: Mutex::new(None),
            live_server: Arc::new(RwLock::new(None)),
            live_token: Arc::new(RwLock::new(String::new())),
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

fn load_stored_token(state: &AppState) -> Option<String> {
    let store = state.store.as_ref()?;
    let cred = store
        .credential(&CredentialRef::new(MCP_HTTP_TOKEN_REF))
        .ok()?;
    match cred.secret {
        Secret::Password(s) if !s.trim().is_empty() => Some(s),
        _ => None,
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
        .map_err(|e| format!("保存 MCP Auth Token 到保险库失败: {e}"))
}

impl McpHttpManager {
    /// 构建基于当前 `AppState` 与 `AppSettings` 的实时 `JshMcpServer` 实例。
    fn build_server(state: Arc<AppState>, settings: &AppSettings) -> Arc<JshMcpServer> {
        let grants = build_grants_from_settings(settings);
        let audit_path = state.data_dir.join("logs").join("mcp-audit.log");
        let server = Arc::new(JshMcpServer::new(Arc::new(
            crate::mcp_server::AppBackend::new(state),
        )));
        grants.apply(&server);
        if let Err(e) = server.set_audit_file(&audit_path) {
            tracing::warn!("内置 MCP HTTP 审计文件不可写 {}: {e}", audit_path.display());
        }
        server
    }

    /// 按最新 `AppSettings` 实时对齐内置 MCP HTTP 服务（热更新策略/Token，或热启停监听器）。
    pub async fn reconcile(
        &self,
        state: Arc<AppState>,
        settings: &AppSettings,
    ) -> Result<McpHttpApplyResult, String> {
        let (host, port) = validate_host_port(&settings.mcp_http.host, settings.mcp_http.port)?;
        let desired_bind = format!("{host}:{port}");

        // 1) 无论开关如何，先刷新内存中的 live_server 策略（改权限/连接范围实时生效）。
        let server = Self::build_server(state.clone(), settings);
        *self.live_server.write().await = Some(server);

        if !settings.mcp_http.enabled {
            self.stop_listener();
            *self.last_error.lock().unwrap() = None;
            return Ok(McpHttpApplyResult {
                status: self.status(&state, settings),
                newly_generated_token: None,
            });
        }

        // 2) 强制 Auth：读取已有 Token；首次开启若无 Token 则自动生成并写入加密保险库（仅返回这一次）。
        let mut newly_generated = None;
        let token = match load_stored_token(&state) {
            Some(existing) => existing,
            None => {
                let fresh = generate_token();
                save_stored_token(&state, &fresh)?;
                newly_generated = Some(fresh.clone());
                fresh
            }
        };
        *self.live_token.write().await = token;

        // 3) 若监听地址未变且已在运行，无需重启端口，策略与 Token 已热更新生效。
        let already_same = {
            let guard = self.listener.lock().unwrap();
            guard
                .as_ref()
                .map(|l| l.bind_addr == desired_bind)
                .unwrap_or(false)
        };
        if already_same {
            *self.last_error.lock().unwrap() = None;
            return Ok(McpHttpApplyResult {
                status: self.status(&state, settings),
                newly_generated_token: newly_generated,
            });
        }

        // 4) 停止旧监听器并绑定新地址。
        self.stop_listener();
        let listener = match TcpListener::bind(&desired_bind).await {
            Ok(l) => l,
            Err(e) => {
                let msg = format!("绑定 {desired_bind} 失败: {e}");
                *self.last_error.lock().unwrap() = Some(msg.clone());
                return Err(msg);
            }
        };
        let actual_addr: SocketAddr = listener
            .local_addr()
            .map_err(|e| format!("读取监听地址失败: {e}"))?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let live_server = self.live_server.clone();
        let live_token = self.live_token.clone();
        let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNS));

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
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    handle_http_conn(stream, srv, tok).await;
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

    /// 停止监听（幂等）。
    pub fn stop_listener(&self) {
        if let Some(old) = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = old.shutdown_tx.send(true);
        }
    }

    /// 轮换（重新生成）Bearer Token：立即落盘到加密保险库并热替换内存 Token（旧 Token 立即失效）。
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
                .ok_or_else(|| "请输入凭证保险库主口令以查看历史 Auth Token".to_string())?;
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
        load_stored_token(state)
            .ok_or_else(|| "尚未生成 MCP Auth Token（请先开启内置 MCP HTTP 服务）".to_string())
    }

    /// 返回当前状态快照（不含明文 Token）。
    pub fn status(&self, state: &AppState, settings: &AppSettings) -> McpHttpStatus {
        let guard = self.listener.lock().unwrap();
        let running = guard.is_some();
        let bind_addr = guard
            .as_ref()
            .map(|l| l.bind_addr.clone())
            .unwrap_or_else(|| format!("{}:{}", settings.mcp_http.host, settings.mcp_http.port));
        drop(guard);

        let stored = load_stored_token(state);
        let has_token = stored.is_some();
        let token_mask = stored.as_deref().map(mask_token).unwrap_or_default();

        McpHttpStatus {
            running,
            enabled: settings.mcp_http.enabled,
            host: settings.mcp_http.host.clone(),
            port: settings.mcp_http.port,
            bind_addr,
            url: format_url(&settings.mcp_http.host, settings.mcp_http.port),
            has_token,
            token_mask,
            last_error: self.last_error.lock().unwrap().clone(),
            grant_level: settings.mcp_http.grant_level.clone(),
            allow_local_fs: settings.mcp_http.allow_local_fs,
            allowed_tags: settings.mcp_allowed_tags.clone(),
            allowed_hosts: settings.mcp_allowed_hosts.clone(),
            auth_requires_vault_passphrase: state.vault.is_some(),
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

async fn send_http_error(stream: &mut TcpStream, status: &str, message: &str) {
    let body = json!({
        "jsonrpc": "2.0",
        "error": { "code": -32600, "message": message }
    })
    .to_string();
    let _ = write_http_response(stream, status, "application/json", &body, &[]).await;
}

async fn handle_http_conn(
    stream: TcpStream,
    live_server: Arc<RwLock<Option<Arc<JshMcpServer>>>>,
    live_token: Arc<RwLock<String>>,
) {
    handle_http_conn_with_timeouts(
        stream,
        live_server,
        live_token,
        HEADER_TIMEOUT,
        BODY_TIMEOUT,
    )
    .await;
}

async fn handle_http_conn_with_timeouts(
    stream: TcpStream,
    live_server: Arc<RwLock<Option<Arc<JshMcpServer>>>>,
    live_token: Arc<RwLock<String>>,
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
            )
            .await;
            return;
        }
        Err(HttpHeadError::TooLarge(msg)) => {
            send_http_error(reader.get_mut(), "431 Request Header Fields Too Large", msg).await;
            return;
        }
        Err(HttpHeadError::BadRequest(msg)) => {
            send_http_error(reader.get_mut(), "400 Bad Request", msg).await;
            return;
        }
    };

    // 防 DNS Rebinding：校验 Host 头必须为本机回环地址。
    if let Some(host) = head.host_header.as_deref() {
        if !is_loopback_host(host) {
            send_http_error(
                reader.get_mut(),
                "403 Forbidden",
                "Forbidden: non-loopback Host header",
            )
            .await;
            return;
        }
    }

    // MCP Streamable HTTP 安全规范：存在 Origin 头时必须校验来源，拒绝非本机浏览器源。
    let allowed_origin = match head.origin_header.as_deref() {
        None => None,
        Some(origin) if is_loopback_origin(origin) => Some(origin),
        Some(_) => {
            send_http_error(
                reader.get_mut(),
                "403 Forbidden",
                "Forbidden: untrusted Origin header",
            )
            .await;
            return;
        }
    };

    if head.has_chunked_te {
        send_http_error(
            reader.get_mut(),
            "501 Not Implemented",
            "Transfer-Encoding: chunked is not supported; use Content-Length",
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
            if let Some(origin) = allowed_origin {
                extra.push(("Access-Control-Allow-Origin", origin));
            }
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
            )
            .await;
            return;
        }
        Err(HttpBodyError::Eof) => {
            send_http_error(
                reader.get_mut(),
                "400 Bad Request",
                "Incomplete request body",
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

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if let Some(rest) = h.strip_prefix("[::1]") {
        return rest.is_empty() || rest.starts_with(':');
    }
    let name = h.split(':').next().unwrap_or("");
    matches!(name, "127.0.0.1" | "localhost")
}

fn is_loopback_origin(origin: &str) -> bool {
    let o = origin.trim();
    let rest = o
        .strip_prefix("http://")
        .or_else(|| o.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    !authority.is_empty() && is_loopback_host(authority)
}

fn verify_bearer(expected: &str, auth_header: Option<&str>) -> bool {
    let supplied = auth_header
        .and_then(|h| {
            let trimmed = h.trim();
            if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                Some(trimmed[7..].trim())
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
    let cors_headers: Vec<(&str, &str)> = allowed_origin
        .map(|o| vec![("Access-Control-Allow-Origin", o), ("Vary", "Origin")])
        .unwrap_or_default();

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

    if method.eq_ignore_ascii_case("GET") {
        // 无状态 Streamable HTTP JSON 端点：对 GET /mcp 返回 405（MCP 2025-03-26 规范）。
        let _ = write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            "application/json; charset=utf-8",
            r#"{"error":"Use POST /mcp with JSON-RPC 2.0 payload"}"#,
            &[("Allow", "POST, OPTIONS")],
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
            &[("Allow", "POST, OPTIONS")],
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
            &[],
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
                &[],
            )
            .await;
            return;
        }
    };

    // 支持单条 JSON-RPC 对象与批量数组（JSON-RPC 2.0 batch）。
    let parsed: Result<Value, _> = serde_json::from_str(body_str);
    match parsed {
        Ok(Value::Array(items)) => {
            let mut responses = Vec::new();
            for item in items {
                let line = serde_json::to_string(&item).unwrap_or_default();
                if let Some(resp) = server.handle_line(&line).await {
                    responses.push(resp);
                }
            }
            if responses.is_empty() {
                let _ =
                    write_http_response(&mut stream, "202 Accepted", "application/json", "", &[])
                        .await;
            } else {
                let payload = serde_json::to_string(&Value::Array(responses)).unwrap_or_default();
                let _ = write_http_response(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &payload,
                    &[],
                )
                .await;
            }
        }
        _ => match server.handle_line(body_str).await {
            Some(resp) => {
                let payload = serde_json::to_string(&resp).unwrap_or_default();
                let _ = write_http_response(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &payload,
                    &[],
                )
                .await;
            }
            None => {
                // 通知（notifications/initialized 等无 id 请求）按规范返回 202 Accepted。
                let _ =
                    write_http_response(&mut stream, "202 Accepted", "application/json", "", &[])
                        .await;
            }
        },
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
}
