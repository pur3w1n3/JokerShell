//! AI 层：LLM 供应商抽象、流式事件、工具调用、上下文脱敏（凭证永不进入上下文）。

pub mod access;
pub mod agent;
pub mod anthropic;
pub mod ollama;
pub mod openai;
pub mod tools;

#[cfg(test)]
pub(crate) mod test_util;

pub use access::{AiAccessPolicy, AiAction};
pub use agent::{
    run_agent, AgentEvent, AgentLimits, AgentOutcome, AgentToolHost, Authorization, ResolvedTool,
    ToolCallStatus, ToolCallView,
};
pub use anthropic::{AnthropicConfig, AnthropicProvider};
pub use ollama::{OllamaConfig, OllamaProvider};
pub use openai::{OpenAiConfig, OpenAiProvider};
pub use tools::{ToolNameMap, MAX_TOOL_NAME_LEN, TOOL_NAME_SEPARATOR};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use jsh_core::{DomainError, Result};

/// 统一的 AI 供应商配置：app 层只需保存这一个枚举即可切换协议。
///
/// 以 `type` 作为内部标签序列化，例如：
/// `{"type":"Anthropic","base_url":"...","api_key":"...","model":"...","max_tokens":4096}`
/// `{"type":"Echo"}`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AiProviderConfig {
    OpenAI(OpenAiConfig),
    Anthropic(AnthropicConfig),
    Ollama(OllamaConfig),
    Echo,
}

impl AiProviderConfig {
    /// 构造供应商；HTTP 客户端初始化失败时返回 `DomainError`。
    pub fn try_build(&self) -> Result<Arc<dyn LlmProvider>> {
        Ok(match self {
            Self::OpenAI(c) => Arc::new(OpenAiProvider::new(c.clone())?),
            Self::Anthropic(c) => Arc::new(AnthropicProvider::new(c.clone())?),
            Self::Ollama(c) => Arc::new(OllamaProvider::new(c.clone())?),
            Self::Echo => Arc::new(EchoProvider),
        })
    }

    /// 构造供应商的便捷方法（客户端初始化失败时 panic，正常配置不会失败）。
    pub fn build(&self) -> Arc<dyn LlmProvider> {
        self.try_build()
            .expect("创建 AI Provider 失败：HTTP 客户端初始化错误")
    }
}

/// 思考/推理强度档位（兼容 OpenAI `reasoning_effort`、Anthropic `thinking.budget_tokens`、Ollama `think`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingEffort {
    #[default]
    Off,
    Low,
    Medium,
    High,
}

impl ThinkingEffort {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Anthropic extended thinking 预算 token 数；关闭时返回 None。
    pub fn anthropic_budget(&self) -> Option<u32> {
        match self {
            Self::Off => None,
            Self::Low => Some(2048),
            Self::Medium => Some(8192),
            Self::High => Some(16384),
        }
    }
}

/// 多模态图片附件（base64 编码 + MIME 类型，如 `image/png`、`image/jpeg`、`image/webp`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageAttachment {
    #[serde(alias = "mime_type")]
    pub mime_type: String,
    pub base64: String,
}

/// LLM 聊天消息。
///
/// 除普通文本外还承载工具调用协议与多模态图片：
/// - [`ChatMessage::UserWithImages`]：带图片附件的用户消息；
/// - [`ChatMessage::AssistantToolCalls`]：助手一轮回复（文本 + 一个或多个工具调用），
///   回填时必须原样带上，供应商才能把工具结果关联到调用；
/// - [`ChatMessage::ToolResult`]：工具执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatMessage {
    System(String),
    User(String),
    UserWithImages {
        text: String,
        images: Vec<ImageAttachment>,
    },
    Assistant(String),
    /// 助手一轮回复中的文本 + 工具调用（OpenAI `tool_calls` / Anthropic `tool_use`）。
    AssistantToolCalls {
        text: String,
        calls: Vec<ToolCall>,
    },
    /// 工具执行结果（作为 tool 消息回填给模型）。
    ToolResult(ToolResult),
}

/// 一个可供模型调用的工具声明（JSON Schema）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// 对模型暴露的稳定工具名（`server__tool` 命名空间化，见 [`ToolNameMap`]）。
    pub name: String,
    pub description: String,
    /// 参数的 JSON Schema（对象）。
    pub input_schema: serde_json::Value,
}

/// 模型发起的一次工具调用。`arguments` 保留原始 JSON 字符串：
/// 分片拼接后可能不是合法 JSON，由调用方负责解析与报错。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// 回填给模型的工具执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub name: String,
    pub content: String,
    pub is_error: bool,
}

/// 一次聊天请求：消息列表 + 本轮可用的工具 + 思考强度。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatRequest {
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub thinking_effort: ThinkingEffort,
}

impl ChatRequest {
    /// 纯文本请求（不带工具）。
    pub fn text(messages: Vec<ChatMessage>) -> Self {
        Self {
            messages,
            tools: Vec::new(),
            thinking_effort: ThinkingEffort::Off,
        }
    }

    /// 带工具声明的请求。
    pub fn with_tools(messages: Vec<ChatMessage>, tools: Vec<ToolSpec>) -> Self {
        Self {
            messages,
            tools,
            thinking_effort: ThinkingEffort::Off,
        }
    }

    /// 设置思考强度。
    pub fn with_thinking(mut self, thinking_effort: ThinkingEffort) -> Self {
        self.thinking_effort = thinking_effort;
        self
    }
}

/// 流式响应事件。思考、文本与工具调用按到达顺序排列（一轮可有多个工具调用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// 思考/推理过程增量（OpenAI reasoning_content / Anthropic thinking_delta / Ollama thinking）。
    Thinking(String),
    Token(String),
    /// 一个完整工具调用（分片已拼接、参数为空时归一为 `{}`）。
    ToolCall(ToolCall),
    Done,
    Error(String),
}

/// LLM 供应商抽象（多实现：OpenAI 兼容 / Anthropic / Ollama / 回显）。
#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn name(&self) -> &str;

    /// 该供应商是否支持工具调用。不支持时请求里的 tools 不发送（由供应商实现记录/忽略）。
    fn supports_tools(&self) -> bool {
        false
    }

    async fn chat_stream(&self, request: &ChatRequest) -> Result<Vec<StreamEvent>>;

    /// 真流式接口：每解析出增量事件即刻回调 `on_event`，避免等整段响应结束后才吐字。
    /// 默认回落到 `chat_stream`（供回显或测试桩直接复用）。
    async fn chat_stream_live(
        &self,
        request: &ChatRequest,
        on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<()> {
        for ev in self.chat_stream(request).await? {
            on_event(ev);
        }
        Ok(())
    }
}

/// 纯文本请求的便捷封装（无工具）。
pub async fn chat_text(
    provider: &dyn LlmProvider,
    messages: &[ChatMessage],
) -> Result<Vec<StreamEvent>> {
    provider
        .chat_stream(&ChatRequest::text(messages.to_vec()))
        .await
}

/// 协作式取消令牌：Agent 循环、在途工具与确认等待共用。
/// `cancelled()` 可重复等待；取消后立即返回（不会丢失唤醒）。
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

#[derive(Default)]
struct CancelInner {
    flag: AtomicBool,
    notify: tokio::sync::Notify,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.inner.flag.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::SeqCst)
    }

    /// 一直等待到被取消；已取消时立即返回。
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        // 先登记 waiter 再复查标志，避免 cancel() 恰好发生在两步之间导致永久挂起。
        let notified = self.inner.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// 会话上下文（仅脱敏元信息，不含任何明文凭证）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionContext {
    pub host: String,
    pub os: String,
    pub recent_commands: Vec<String>,
    pub selected_text: String,
}

/// 上下文组装器：只收集白名单字段，并对敏感模式做脱敏。
pub struct ContextBuilder;

impl ContextBuilder {
    /// 组装系统提示 + 用户提示；对主机/命令/选中文本做敏感信息清洗。
    pub fn build(ctx: &SessionContext, question: &str) -> Vec<ChatMessage> {
        let system = "你是会话内助手。仅依据提供的脱敏元信息回答，不要臆测凭证。";
        let host = redact(&ctx.host);
        let os = redact(&ctx.os);
        let cmds: Vec<String> = ctx.recent_commands.iter().map(|c| redact(c)).collect();
        let selected = redact(&ctx.selected_text);

        let mut body = String::new();
        if !host.is_empty() {
            body.push_str(&format!("主机: {host}\n"));
        }
        if !os.is_empty() {
            body.push_str(&format!("系统: {os}\n"));
        }
        if !cmds.is_empty() {
            body.push_str(&format!("最近命令: {}\n", cmds.join("; ")));
        }
        if !selected.is_empty() {
            body.push_str(&format!("选中内容: {selected}\n"));
        }
        body.push_str(&format!("用户问题: {}", redact(question)));

        vec![ChatMessage::System(system.into()), ChatMessage::User(body)]
    }

    /// 组装带图片附件的上下文；无图片时与 [`Self::build`] 等价。
    pub fn build_with_images(
        ctx: &SessionContext,
        question: &str,
        images: Vec<ImageAttachment>,
    ) -> Vec<ChatMessage> {
        let mut msgs = Self::build(ctx, question);
        if !images.is_empty() {
            if let Some(ChatMessage::User(text)) = msgs.pop() {
                msgs.push(ChatMessage::UserWithImages { text, images });
            }
        }
        msgs
    }
}

/// 单次 HTTP 错误响应体读取上限（错误只展示前 200 字符，避免恶意服务端耗尽内存）。
pub const MAX_AI_ERROR_BODY_BYTES: usize = 64 * 1024;
/// 单次流式响应累计字节上限（防止恶意/异常服务端无限推送）。
pub const MAX_AI_STREAM_BYTES: usize = 32 * 1024 * 1024;

/// 以字节上限读取 HTTP 响应体。超过 `limit` 立即返回协议错误（不无限缓冲）。
pub async fn read_response_limited(
    response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>> {
    use futures::StreamExt;
    if let Some(len) = response.content_length() {
        if len > limit as u64 {
            return Err(DomainError::protocol(
                "ai",
                format!("AI 响应体过大（{len} 字节，上限 {limit}）"),
            ));
        }
    }
    let mut stream = response.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            DomainError::network("ai", format!("读取 AI 响应失败: {e}"), true)
        })?;
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(DomainError::protocol(
                "ai",
                format!("AI 响应体超过上限（{limit} 字节）"),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// 读取错误响应体的前 `limit` 字节：超过上限时截断而不是丢弃全部诊断信息。
/// 网络读取中途出错也保留已读到的前缀。
pub async fn read_response_prefix_limited(
    response: reqwest::Response,
    limit: usize,
) -> Vec<u8> {
    use futures::StreamExt;
    let mut out = Vec::new();
    if limit == 0 {
        return out;
    }
    let mut stream = response.bytes_stream();
    while out.len() < limit {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let Ok(chunk) = chunk else {
            break;
        };
        let take = chunk.len().min(limit - out.len());
        out.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    out
}

/// 安全跟随 LLM 网关重定向的最大跳数（trailing slash / HTTP→HTTPS 等）。
pub const MAX_AI_REDIRECT_HOPS: usize = 5;

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    let host_eq = match (a.host_str(), b.host_str()) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        _ => false,
    };
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && host_eq
        && a.port_or_known_default() == b.port_or_known_default()
}

fn origin_label(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or("");
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

/// 同源重定向，或同主机的 HTTP→HTTPS 加密升级（网关常见），允许保留凭证。
fn credentials_redirect_allowed(from: &reqwest::Url, to: &reqwest::Url) -> bool {
    if same_origin(from, to) {
        return true;
    }
    if from.scheme().eq_ignore_ascii_case("http") && to.scheme().eq_ignore_ascii_case("https") {
        return match (from.host_str(), to.host_str()) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        };
    }
    false
}

/// 带安全策略的 HTTP 发送：
/// - 仅允许 http/https；
/// - 有界跟随 301/302/303/307/308（最多 [`MAX_AI_REDIRECT_HOPS`] 跳）；
/// - 同源重定向保留凭证头；若重定向到不同源且请求携带凭证，直接给出可行动错误，
///   绝不把 Authorization / x-api-key 等 API key 泄露到其它源。
pub(crate) async fn send_with_safe_redirects<F>(
    client: &reqwest::Client,
    start_url: &str,
    sends_credentials: bool,
    failure_label: &str,
    mut build: F,
) -> Result<reqwest::Response>
where
    F: FnMut(&reqwest::Client, reqwest::Url) -> reqwest::RequestBuilder,
{
    let mut url = reqwest::Url::parse(start_url).map_err(|e| {
        DomainError::protocol("ai", format!("AI 服务地址无效（{start_url}）: {e}"))
    })?;
    for hop in 0..=MAX_AI_REDIRECT_HOPS {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DomainError::protocol(
                "ai",
                format!(
                    "AI 服务地址协议不受支持（{}），仅允许 http/https",
                    url.scheme()
                ),
            ));
        }
        let response = build(client, url.clone()).send().await.map_err(|e| {
            DomainError::network("ai", format!("{failure_label}: {e}"), true)
        })?;
        let status = response.status();
        if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let Some(location) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|l| !l.is_empty())
        else {
            return Ok(response);
        };
        let next = url.join(location).map_err(|e| {
            DomainError::protocol(
                "ai",
                format!("AI 服务返回无效重定向地址（{location}）: {e}"),
            )
        })?;
        if !matches!(next.scheme(), "http" | "https") {
            return Err(DomainError::protocol(
                "ai",
                format!(
                    "AI 服务重定向到不受支持的协议（{}），仅允许 http/https",
                    next.scheme()
                ),
            ));
        }
        if !credentials_redirect_allowed(&url, &next) && sends_credentials {
            return Err(DomainError::protocol(
                "ai",
                format!(
                    "AI 服务重定向到不同源（{} → {}），为避免泄露 API Key 已拒绝跟随；\
                     请将 base_url 直接配置为最终地址或修正网关重定向",
                    origin_label(&url),
                    origin_label(&next)
                ),
            ));
        }
        if hop == MAX_AI_REDIRECT_HOPS {
            return Err(DomainError::protocol(
                "ai",
                format!(
                    "AI 服务重定向次数过多（超过 {MAX_AI_REDIRECT_HOPS} 次），请检查 base_url 或网关配置"
                ),
            ));
        }
        url = next;
    }
    Err(DomainError::protocol(
        "ai",
        format!("AI 服务重定向次数过多（超过 {MAX_AI_REDIRECT_HOPS} 次）"),
    ))
}

/// 是否为 Unicode 双向控制字符（可伪造显示顺序，展示外部文本前必须剔除）。
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// 展示文本清洗：移除控制字符（保留换行/制表）与双向控制/零宽字符。
pub fn sanitize_for_display(input: &str) -> String {
    input
        .chars()
        .filter(|&c| {
            if c == '\n' || c == '\t' {
                true
            } else if c.is_control() {
                false
            } else {
                !is_bidi_control(c) && c != '\u{200B}' && c != '\u{FEFF}'
            }
        })
        .collect()
}

/// 把键名拆成小写词：支持下划线/连字符/点号分隔与驼峰边界。
fn key_words(key: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in key.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        cur.push(ch.to_ascii_lowercase());
        prev_lower = ch.is_ascii_lowercase();
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// 判断赋值左侧的键名是否属于真实凭证字段。
///
/// 只匹配完整键名或明确的凭证复合词，避免把 `auth.example.com`、
/// `let hash = ...`、`maxTokens`、`sortKey`、`key`、`tokenizer` 等普通
/// 代码/日志/主机名误判为凭证。
fn key_is_sensitive(key: &str) -> bool {
    let key = key.trim().trim_matches(['"', '\'']);
    let key = key.trim_start_matches(['-', '$']);
    if key.is_empty() {
        return false;
    }
    let lower = key.to_ascii_lowercase();
    if ["密码", "口令", "私钥", "凭证", "密钥", "令牌"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return true;
    }
    let compact: String = lower.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if compact.is_empty() {
        return false;
    }
    const EXACT: &[&str] = &[
        "password",
        "passwd",
        "pwd",
        "pass",
        "passphrase",
        "secret",
        "token",
        "apikey",
        "xapikey",
        "privatekey",
        "privatekeyid",
        "accesskey",
        "accesskeyid",
        "secretkey",
        "awssecretaccesskey",
        "awsaccesskeyid",
        "clientsecret",
        "credential",
        "credentials",
        "authorization",
        "proxyauthorization",
        "cookie",
        "cookies",
        "setcookie",
        "ntlm",
        "ntlmhash",
        "nthash",
        "lmhash",
        "bearer",
        "pin",
        "accesstoken",
        "refreshtoken",
        "idtoken",
        "authtoken",
        "apitoken",
        "sessiontoken",
        "securitytoken",
        "bearertoken",
    ];
    if EXACT.contains(&compact.as_str()) {
        return true;
    }
    if compact.contains("apikey")
        || compact.contains("privatekey")
        || compact.contains("accesskey")
        || compact.contains("secretkey")
        || compact.contains("clientsecret")
    {
        return true;
    }
    let words = key_words(key);
    if words.iter().any(|w| {
        matches!(
            w.as_str(),
            "password"
                | "passwd"
                | "passphrase"
                | "pwd"
                | "secret"
                | "credential"
                | "credentials"
                | "authorization"
                | "cookie"
                | "cookies"
                | "ntlm"
                | "nthash"
                | "lmhash"
                | "pin"
        )
    }) {
        return true;
    }
    if words.iter().any(|w| w == "token") {
        const COUNT_LIKE: &[&str] = &[
            "count", "limit", "length", "max", "min", "size", "budget", "usage", "stats",
        ];
        if !words.iter().any(|w| COUNT_LIKE.contains(&w.as_str())) {
            return true;
        }
    }
    if words.iter().any(|w| w == "key") {
        let credential_qualifier = words.iter().any(|w| {
            matches!(
                w.as_str(),
                "api" | "private" | "secret" | "access" | "auth" | "session" | "signing" | "encryption"
            )
        });
        if credential_qualifier {
            return true;
        }
    }
    false
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '$')
}

/// 提取 `=` / `:` 左侧紧邻的键名（支持引号包裹的 JSON/YAML 键与 CLI `--flag`）。
fn extract_key_before(trimmed: &str) -> Option<String> {
    let trimmed = trimmed.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    let last = trimmed.chars().next_back()?;
    if last == '"' || last == '\'' {
        let without_last = &trimmed[..trimmed.len() - last.len_utf8()];
        let start = without_last.rfind(last)?;
        let inner = &without_last[start + last.len_utf8()..];
        return if inner.is_empty() {
            None
        } else {
            Some(inner.to_string())
        };
    }
    let start = trimmed
        .char_indices()
        .rev()
        .find(|(_, c)| !is_key_char(*c))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let key = &trimmed[start..];
    if key.is_empty() {
        None
    } else {
        Some(key.to_string())
    }
}

/// 查找行内真实的凭证键赋值（`password=...`、`api_key: ...`、`"token": ...` 等），
/// 返回截至分隔符的前缀（用于追加 `***`）。
fn sensitive_assignment_prefix(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    for (idx, ch) in line.char_indices() {
        if ch != '=' && ch != ':' {
            continue;
        }
        if ch == '=' {
            if matches!(bytes.get(idx + 1), Some(b'=') | Some(b'>')) {
                continue;
            }
            if idx > 0 && matches!(bytes[idx - 1], b'=' | b'!' | b'<' | b'>' | b':') {
                continue;
            }
        }
        let left = &line[..idx];
        let trimmed = left.trim_end();
        let Some(key) = extract_key_before(trimmed) else {
            continue;
        };
        if key_is_sensitive(&key) {
            return Some(line[..=idx].to_string());
        }
    }
    None
}

fn is_pem_private_begin(line: &str) -> bool {
    line.contains("-----BEGIN") && line.contains("PRIVATE KEY")
}

fn is_pem_private_end(line: &str) -> bool {
    line.contains("-----END") && line.contains("PRIVATE KEY")
}

fn leading_indent(line: &str) -> usize {
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .count()
}

/// YAML/JSON 敏感键的值为多行块时：行尾是 `:` / `{` / `[` 或块标量标记。
fn starts_multiline_value(line: &str) -> bool {
    let t = line.trim_end();
    if t.ends_with(':') || t.ends_with('{') || t.ends_with('[') {
        return true;
    }
    if let Some(pos) = t.rfind([':', '=']) {
        let rest = t[pos + 1..].trim().trim_matches(['"', '\'']);
        matches!(rest, "|" | "|-" | "|+" | ">" | ">-" | ">+")
    } else {
        false
    }
}

fn is_32_hex(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `/etc/shadow` 风格：`user:$6$...:...` 或锁定哈希 `user:!:` / `user:*:`。
fn looks_like_shadow_line(line: &str) -> bool {
    if line.matches(':').count() < 4 {
        return false;
    }
    let mut parts = line.split(':');
    let Some(user) = parts.next() else {
        return false;
    };
    let Some(hash) = parts.next() else {
        return false;
    };
    !user.is_empty()
        && !user.chars().any(char::is_whitespace)
        && (hash.starts_with('$')
            || matches!(hash, "!" | "*" | "!!" | "*LK*")
            || hash.starts_with("!$"))
}

/// secretsdump / NTDS 风格：`DOMAIN\user:RID:LM(32hex):NT(32hex):::`。
fn looks_like_ntds_line(line: &str) -> bool {
    if line.matches(':').count() < 4 {
        return false;
    }
    let parts: Vec<&str> = line.split(':').collect();
    if parts.len() < 5 {
        return false;
    }
    let lm = parts.get(2).copied().unwrap_or("");
    let nt = parts.get(3).copied().unwrap_or("");
    (is_32_hex(lm) && is_32_hex(nt)) || (lm.is_empty() && is_32_hex(nt))
}

fn is_inline_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

/// 行内敏感令牌：Bearer token、AWS Access Key ID、JWT、常见 API key 前缀。
fn redact_inline_secrets(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // Bearer <token>：只遮蔽看起来像真实 token 的值，不动普通文本。
        if bytes[i..].len() >= 6 && bytes[i..i + 6].eq_ignore_ascii_case(b"Bearer") {
            let before_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let after_word = bytes.get(i + 6).copied();
            if before_ok && matches!(after_word, Some(b' ') | Some(b'\t')) {
                let mut start = i + 6;
                while start < bytes.len() && matches!(bytes[start], b' ' | b'\t') {
                    start += 1;
                }
                let mut end = start;
                while end < bytes.len() && is_inline_token_byte(bytes[end]) {
                    end += 1;
                }
                let token_len = end - start;
                let looks_secret = token_len >= 8
                    || (token_len >= 6
                        && bytes[start..end].iter().any(|b| {
                            b.is_ascii_digit()
                                || matches!(b, b'.' | b'_' | b'-' | b'+' | b'/' | b'=')
                        }));
                if looks_secret {
                    out.push_str(&line[i..start]);
                    out.push_str("***");
                    i = end;
                    continue;
                }
            }
        }
        if bytes[i..].starts_with(b"AKIA") {
            let mut end = i + 4;
            while end < bytes.len()
                && end < i + 20
                && (bytes[end].is_ascii_uppercase() || bytes[end].is_ascii_digit())
            {
                end += 1;
            }
            let boundary = end == bytes.len()
                || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
            if end == i + 20 && boundary {
                out.push_str("***");
                i = end;
                continue;
            }
        }
        // 常见 API key 前缀（OpenAI / GitHub）；要求足够长度与词边界，避免误伤。
        let api_prefix_len = if bytes[i..].starts_with(b"sk-") {
            Some(2)
        } else if bytes[i..].starts_with(b"ghp_")
            || bytes[i..].starts_with(b"github_pat_")
        {
            Some(3)
        } else {
            None
        };
        if let Some(prefix_len) = api_prefix_len {
            let before_ok =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let mut end = i;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            let min_len = if prefix_len == 2 { 12 } else { 20 };
            if before_ok && end - i >= min_len {
                out.push_str("***");
                i = end;
                continue;
            }
        }
        if bytes[i..].starts_with(b"eyJ") {
            let mut end = i;
            while end < bytes.len() {
                let b = bytes[end];
                if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' {
                    end += 1;
                } else {
                    break;
                }
            }
            let token = &line[i..end];
            let parts: Vec<&str> = token.split('.').collect();
            if parts.len() == 3
                && parts.iter().all(|p| p.len() >= 4)
                && token.len() >= 20
                && parts[0].starts_with("eyJ")
            {
                out.push_str("***");
                i = end;
                continue;
            }
        }
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 遮蔽 URL userinfo 中的密码（`scheme://user:password@host`）。
fn redact_url_credentials(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = rest.find("://") {
        out.push_str(&rest[..pos + 3]);
        let after = &rest[pos + 3..];
        let end = after
            .find(|c: char| {
                matches!(c, '/' | '?' | '#' | '"' | '\'') || c.is_whitespace()
            })
            .unwrap_or(after.len());
        let authority = &after[..end];
        if let Some(at) = authority.rfind('@') {
            let userinfo = &authority[..at];
            if let Some(colon) = userinfo.find(':') {
                out.push_str(&userinfo[..=colon]);
                out.push_str("***");
                out.push_str(&authority[at..]);
                rest = &after[end..];
                continue;
            }
        }
        out.push_str(authority);
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// 脱敏：遮蔽常见的密码/密钥/token 赋值模式、私钥块与已知凭证格式，
/// 避免其进入 LLM 上下文。只按真实凭证键名/格式匹配，避免误伤普通代码与日志。
pub fn redact(input: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_pem = false;
    let mut block_indent: Option<usize> = None;
    for line in input.lines() {
        if in_pem {
            if is_pem_private_end(line) {
                in_pem = false;
            }
            continue;
        }
        if is_pem_private_begin(line) {
            out.push("***".into());
            if !is_pem_private_end(line) {
                in_pem = true;
            }
            continue;
        }
        if let Some(indent) = block_indent {
            if line.trim().is_empty() {
                out.push(String::new());
                continue;
            }
            if leading_indent(line) > indent {
                out.push("***".into());
                continue;
            }
            block_indent = None;
        }
        if looks_like_shadow_line(line) || looks_like_ntds_line(line) {
            out.push("***".into());
            continue;
        }
        if let Some(prefix) = sensitive_assignment_prefix(line) {
            // 保留键名，遮蔽 =/: 之后的值。
            out.push(format!("{prefix}***"));
            if starts_multiline_value(line) {
                block_indent = Some(leading_indent(line));
            }
            continue;
        }
        out.push(redact_url_credentials(&redact_inline_secrets(line)));
    }
    out.join("\n")
}

/// 演示供应商：回显式流式输出，用于测试流式链路（无需网络/密钥）。
pub struct EchoProvider;

#[async_trait]
impl LlmProvider for EchoProvider {
    fn name(&self) -> &str {
        "echo"
    }

    async fn chat_stream(&self, request: &ChatRequest) -> Result<Vec<StreamEvent>> {
        let last = request
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                ChatMessage::User(s) => Some(s.as_str()),
                ChatMessage::UserWithImages { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .ok_or_else(|| DomainError::user("没有用户消息"))?;
        let mut events = Vec::new();
        for ch in last.chars() {
            events.push(StreamEvent::Token(ch.to_string()));
        }
        events.push(StreamEvent::Done);
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_password_value() {
        assert_eq!(redact("password=hunter2"), "password=***");
        assert_eq!(redact("api_key: sk-abc123"), "api_key:***");
    }

    #[test]
    fn redact_keeps_normal_text() {
        assert_eq!(redact("ls -la /home"), "ls -la /home");
        // 普通日志里的 key=value 不应被过度脱敏（不在敏感键列表内）。
        assert_eq!(redact("sort key=value count=3"), "sort key=value count=3");
    }

    #[test]
    fn redact_pem_private_key_block() {
        let input = "before\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ==\nAAAA\n-----END OPENSSH PRIVATE KEY-----\nafter";
        let out = redact(input);
        assert!(!out.contains("b3BlbnNzaC1rZXktdjE"), "{out}");
        assert!(!out.contains("AAAA"), "{out}");
        assert!(out.contains("before"));
        assert!(out.contains("after"));
        assert!(out.contains("***"));
    }

    #[test]
    fn redact_pem_without_end_drops_rest() {
        let out = redact("x\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\nsecretmaterial");
        assert!(!out.contains("secretmaterial"), "{out}");
        assert!(!out.contains("MIIEow"), "{out}");
    }

    #[test]
    fn redact_shadow_and_ntds_hashes() {
        let shadow = "root:$6$saltsalt$abcdefghijklmnopqrstuv:19000:0:99999:7:::";
        let out = redact(shadow);
        assert_eq!(out, "***");
        assert!(!out.contains("$6$"));

        let ntds = r"CORP\admin:1000:aad3b435b51404eeaad3b435b51404ee:31d6cfe0d16ae931b73c59d7e0c089c0:::";
        let out = redact(ntds);
        assert_eq!(out, "***");
        assert!(!out.contains("31d6cfe0d16ae931b73c59d7e0c089c0"));

        let empty_lm = r"admin:1000::31d6cfe0d16ae931b73c59d7e0c089c0:::";
        assert!(!redact(empty_lm).contains("31d6cfe0d16ae931b73c59d7e0c089c0"));
    }

    #[test]
    fn redact_authorization_and_headers() {
        let auth = redact("Authorization: Bearer abcdef.ghijkl.mnopqr");
        assert!(!auth.contains("abcdef.ghijkl.mnopqr"), "{auth}");
        let proxy = redact("Proxy-Authorization: Basic dXNlcjpwYXNz");
        assert!(!proxy.contains("dXNlcjpwYXNz"), "{proxy}");
        let cookie = redact("Cookie: session=abc123; theme=dark");
        assert!(!cookie.contains("abc123"), "{cookie}");
    }

    #[test]
    fn redact_aws_keys_and_jwt_tokens() {
        let aws = redact("AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE");
        assert!(!aws.contains("AKIAIOSFODNN7EXAMPLE"), "{aws}");
        // 行内（非敏感键名）出现的 AWS key ID / JWT 也必须遮蔽。
        let inline_aws = redact("leaked AKIAIOSFODNN7EXAMPLE in log");
        assert!(!inline_aws.contains("AKIAIOSFODNN7EXAMPLE"), "{inline_aws}");
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        let out = redact(&format!("leaked {jwt} here"));
        assert!(!out.contains(jwt), "{out}");
        assert!(out.contains("***"), "{out}");
    }

    #[test]
    fn redact_multiline_yaml_and_json_sensitive_blocks() {
        let yaml = "password: |\n  supersecret\n  another-secret\nnext: ok";
        let out = redact(yaml);
        assert!(!out.contains("supersecret"), "{out}");
        assert!(!out.contains("another-secret"), "{out}");
        assert!(out.contains("next: ok"), "{out}");

        let yaml_header = "db:\n  secret:\n    hunter2\n  user: alice";
        let out = redact(yaml_header);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(out.contains("user: alice"), "{out}");

        let json = "{\n  \"password\": {\n    \"value\": \"hunter2\"\n  },\n  \"ok\": true\n}";
        let out = redact(json);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(out.contains("\"ok\": true"), "{out}");
    }

    #[test]
    fn redact_new_sensitive_key_variants() {
        for line in [
            "passphrase: correct horse",
            "pwd=hunter2",
            "pin=1234",
            "ntlm=deadbeef",
            "x-api-key: sk-live-123",
            "\"password\": \"hunter2\"",
            "export TOKEN=abc123",
            "let password = \"hunter2\";",
        ] {
            let out = redact(line);
            assert!(!out.contains("hunter2"), "{line} -> {out}");
            assert!(!out.contains("correct horse"), "{line} -> {out}");
            assert!(!out.contains("1234"), "{line} -> {out}");
            assert!(!out.contains("deadbeef"), "{line} -> {out}");
            assert!(!out.contains("sk-live-123"), "{line} -> {out}");
            assert!(!out.contains("abc123"), "{line} -> {out}");
        }
    }

    #[test]
    fn redact_preserves_benign_code_logs_hosts_and_benign_blocks() {
        for line in [
            "auth.example.com",
            "prod-auth-01",
            "let hash = sha256(data);",
            "let maxTokens = 4096;",
            "maxTokens: 4096",
            "sortKey: name",
            "key: value",
            "tokenizer = load()",
            "file_hash=abcdef",
            "curl https://api.example.com/v1/models",
            "the tokenizer uses maxTokens",
        ] {
            assert_eq!(redact(line), line, "不应误脱敏普通文本: {line}");
        }
        // 非敏感键（hash/key/tokenizer）后的 YAML 缩进块不得被整体擦除。
        let yaml = "hash:\n  sha256: abc123\nkey:\n  name: sortKey\nnext: ok";
        assert_eq!(redact(yaml), yaml);
    }

    #[test]
    fn redact_still_masks_real_credentials() {
        let cases = [
            ("Bearer abcdefghijklmnop", "abcdefghijklmnop"),
            ("header Bearer abc123", "abc123"),
            ("header Bearer sk-live-abcdefghijklmnop", "sk-live-abcdefghijklmnop"),
            ("postgres://alice:hunter2@db.example.com/app", "hunter2"),
            ("apiKey=sk-proj-1234567890abcdef", "sk-proj-1234567890abcdef"),
            ("client_secret: top-secret-value", "top-secret-value"),
            ("private_key = \"-----BEGIN\"", "BEGIN"),
            ("password: hunter2", "hunter2"),
            ("authorization: Bearer xyz12345678", "xyz12345678"),
        ];
        for (line, secret) in cases {
            let out = redact(line);
            assert!(!out.contains(secret), "{line} -> {out}");
            assert!(out.contains("***"), "{line} -> {out}");
        }
    }

    #[test]
    fn sanitize_for_display_strips_controls_and_bidi() {
        let dirty = "ok\u{0007}\u{202E}evil\u{2066}\u{200B}\u{FEFF}\nline2\tend";
        let clean = sanitize_for_display(dirty);
        assert_eq!(clean, "okevil\nline2\tend");
    }

    #[test]
    fn context_builder_redacts_and_includes_whitelist() {
        let ctx = SessionContext {
            host: "server1".into(),
            os: "Ubuntu 22.04".into(),
            recent_commands: vec!["export TOKEN=abc123".into()],
            selected_text: String::new(),
        };
        let msgs = ContextBuilder::build(&ctx, "解释这个错误");
        assert!(matches!(msgs[0], ChatMessage::System(_)));
        let body = match &msgs[1] {
            ChatMessage::User(s) => s,
            _ => "",
        };
        assert!(body.contains("server1"));
        assert!(body.contains("Ubuntu"));
        assert!(!body.contains("abc123"));
        assert!(body.contains("TOKEN=***"));
    }

    #[tokio::test]
    async fn echo_provider_streams() {
        let msgs = ContextBuilder::build(&SessionContext::default(), "hi");
        let events = EchoProvider
            .chat_stream(&ChatRequest::text(msgs))
            .await
            .unwrap();
        assert!(events.len() >= 2);
        assert_eq!(events.last().unwrap(), &StreamEvent::Done);
    }

    #[test]
    fn provider_config_serde_roundtrip() {
        let cfg = AiProviderConfig::Anthropic(AnthropicConfig::default());
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"type\":\"Anthropic\""));
        let back: AiProviderConfig = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, AiProviderConfig::Anthropic(_)));

        let echo = AiProviderConfig::Echo;
        let json = serde_json::to_string(&echo).unwrap();
        assert_eq!(json, r#"{"type":"Echo"}"#);
        let back: AiProviderConfig = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, AiProviderConfig::Echo));
    }

    #[test]
    fn provider_config_builds_each_variant() {
        assert_eq!(AiProviderConfig::Echo.build().name(), "echo");
        assert_eq!(
            AiProviderConfig::OpenAI(OpenAiConfig::default())
                .build()
                .name(),
            "openai-compatible"
        );
        assert_eq!(
            AiProviderConfig::Anthropic(AnthropicConfig::default())
                .build()
                .name(),
            "anthropic"
        );
        assert_eq!(
            AiProviderConfig::Ollama(OllamaConfig::default())
                .build()
                .name(),
            "ollama"
        );
    }
}
