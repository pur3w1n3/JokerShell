//! 内置 MCP HTTP 服务端（运行在 GUI 主进程内，复用同一 `AppState`，无需启动第二个进程）：
//! - 默认监听 `127.0.0.1:18923`，可在设置中修改为任意监听地址与端口；
//! - **强制 Bearer Token 鉴权**：所有 `/mcp` 请求必须携带 `Authorization: Bearer <token>`，
//!   采用常量时间比对，缺 token 或错误一律返回 `401 Unauthorized`；
//! - Token 加密存储在凭证保险库（`CredentialStore`，AES-256-GCM / OS keyring），不写明文设置；
//!   首次生成或重置时仅完整显示一次，后续可通过输入保险库主口令校验后查看历史 Token；
//! - 所有配置（监听地址/端口、授权级别、连接范围、Token）修改后实时生效。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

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
                                let srv = live_server.clone();
                                let tok = live_token.clone();
                                tokio::spawn(async move {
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

        *self.listener.lock().unwrap() = Some(RunningListener {
            bind_addr: desired_bind,
            shutdown_tx,
        });
        *self.last_error.lock().unwrap() = None;

        Ok(McpHttpApplyResult {
            status: self.status(&state, settings),
            newly_generated_token: newly_generated,
        })
    }

    /// 停止监听（幂等）。
    pub fn stop_listener(&self) {
        if let Some(old) = self.listener.lock().unwrap().take() {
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
            vault
                .verify_passphrase(pass)
                .map_err(|_| "主口令不正确，无法查看历史 Auth Token".to_string())?;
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

async fn handle_http_conn(
    stream: TcpStream,
    live_server: Arc<RwLock<Option<Arc<JshMcpServer>>>>,
    live_token: Arc<RwLock<String>>,
) {
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        reader.read_line(&mut req_line),
    )
    .await
    {
        Ok(Ok(0)) | Err(_) => return,
        Ok(Err(_)) => return,
        Ok(Ok(_)) => {}
    }

    let mut parts = req_line.trim().split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/");

    let mut content_length: usize = 0;
    let mut auth_header: Option<String> = None;
    let mut expect_continue = false;

    for _ in 0..MAX_HEADER_LINES {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "content-length" => {
                    content_length = val.parse().unwrap_or(0);
                }
                "authorization" => {
                    auth_header = Some(val.to_string());
                }
                "expect" if val.eq_ignore_ascii_case("100-continue") => {
                    expect_continue = true;
                }
                _ => {}
            }
        }
    }

    if content_length > MAX_BODY_BYTES {
        let _ = write_http_response(
            reader.get_mut(),
            "413 Payload Too Large",
            "application/json",
            r#"{"jsonrpc":"2.0","error":{"code":-32600,"message":"Request body too large"}}"#,
            &[],
        )
        .await;
        return;
    }

    if expect_continue {
        let _ = reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).await.is_err() {
        return;
    }

    let stream = reader.into_inner();
    dispatch_http(stream, method, path, auth_header.as_deref(), &body, live_server, live_token).await;
}

async fn dispatch_http(
    mut stream: TcpStream,
    method: &str,
    path: &str,
    auth_header: Option<&str>,
    body: &[u8],
    live_server: Arc<RwLock<Option<Arc<JshMcpServer>>>>,
    live_token: Arc<RwLock<String>>,
) {
    // CORS 预检
    if method.eq_ignore_ascii_case("OPTIONS") {
        let _ = write_http_response(&mut stream, "204 No Content", "text/plain", "", &[]).await;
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
        let _ = write_http_response(&mut stream, "200 OK", "application/json; charset=utf-8", &payload, &[]).await;
        return;
    }

    if path != "/mcp" && path != "/" {
        let _ = write_http_response(
            &mut stream,
            "404 Not Found",
            "application/json; charset=utf-8",
            r#"{"error":"Not Found; MCP endpoint is POST /mcp"}"#,
            &[],
        )
        .await;
        return;
    }

    // 强制 Bearer Token 鉴权（常量时间比对）
    let expected = live_token.read().await.clone();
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
    if expected.is_empty() || !ct_eq(expected.as_bytes(), supplied.as_bytes()) {
        let _ = write_http_response(
            &mut stream,
            "401 Unauthorized",
            "application/json; charset=utf-8",
            r#"{"jsonrpc":"2.0","error":{"code":-32001,"message":"Unauthorized: missing or invalid Bearer token"}}"#,
            &[("WWW-Authenticate", "Bearer realm=\"JokerShell MCP\"")],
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
                let _ = write_http_response(&mut stream, "202 Accepted", "application/json", "", &[]).await;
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
                let _ = write_http_response(&mut stream, "202 Accepted", "application/json", "", &[]).await;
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
         Access-Control-Allow-Origin: *\r\n\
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
        async fn call_tool(&self, tool: &str, _args: &Value, _ctx: &CallContext) -> JshResult<Value> {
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
}
