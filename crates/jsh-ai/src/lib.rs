//! AI 层：LLM 供应商抽象、流式事件、工具调用、上下文脱敏（凭证永不进入上下文）。

pub mod access;
pub mod agent;
pub mod anthropic;
pub mod ollama;
pub mod openai;
pub mod tools;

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

/// 脱敏：遮蔽常见的密码/密钥/token 赋值模式，避免其进入 LLM 上下文。
pub fn redact(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.lines() {
        let lower = line.to_lowercase();
        let sensitive = [
            "password",
            "passwd",
            "secret",
            "token",
            "apikey",
            "api_key",
            "private_key",
            "私钥",
            "密码",
        ]
        .iter()
        .any(|k| lower.contains(k));
        let redacted_line = if sensitive {
            // 保留键名，遮蔽 =/: 之后的值
            if let Some(pos) = line.find(['=', ':']) {
                format!("{}***", &line[..=pos])
            } else {
                "***".into()
            }
        } else {
            line.to_string()
        };
        out.push_str(&redacted_line);
        out.push('\n');
    }
    out.trim_end_matches('\n').to_string()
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
