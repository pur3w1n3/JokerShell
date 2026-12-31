//! OpenAI 兼容 LLM 供应商（真实 HTTP + SSE 流式，见 docs 05 §3.2）。
//! 支持任意 OpenAI 兼容端点（OpenAI / 本地 Ollama / vLLM 等），通过 base_url 配置。
//! 上下文由 ContextBuilder 脱敏后传入，凭证不进入上下文。

use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use jsh_core::{DomainError, Result};
use serde::{Deserialize, Serialize};

use crate::tools::ToolCallAssembler;
use crate::{ChatMessage, ChatRequest, LlmProvider, StreamEvent, ToolSpec};

/// OpenAI 兼容供应商配置（同时兼容前端 camelCase 与旧配置 snake_case）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenAiConfig {
    #[serde(alias = "base_url")]
    pub base_url: String,
    #[serde(alias = "api_key")]
    pub api_key: String,
    pub model: String,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4o-mini".into(),
        }
    }
}

/// 按**字符**安全截断，避免 `&str[..byte_len]` 在多字节字符中间 panic。
fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 单条 SSE 事件缓冲上限，防止服务端持续发送无空行分隔的数据耗尽内存。
const MAX_SSE_BUFFER: usize = 1024 * 1024;

/// 增量 SSE 解码器。
///
/// 以原始字节累积，只在拿到完整的空行分隔块后才做 UTF-8 解码：
/// - 网络 chunk 可能在多字节 UTF-8 字符中间切断，逐 chunk `from_utf8_lossy`
///   会产生 U+FFFD 并永久破坏 token；`\n`/`\r` 是 ASCII，不会出现在多字节
///   字符内部，因此按空行切分得到的块边界一定是字符边界。
/// - 同时兼容 `\n\n` 与 `\r\n\r\n` 两种空行写法。
#[derive(Default)]
struct SseDecoder {
    raw: Vec<u8>,
    /// 已消费块起点（raw[..start] 不再属于未处理数据）。
    start: usize,
    /// 下次扫描分隔符的起始索引，避免每个 chunk 从头 O(n²) 重扫。
    scan_from: usize,
}

impl SseDecoder {
    fn push(&mut self, bytes: &[u8]) -> Result<()> {
        let pending = self.raw.len().saturating_sub(self.start);
        if pending.saturating_add(bytes.len()) > MAX_SSE_BUFFER {
            return Err(DomainError::protocol(
                "ai",
                "SSE 流式缓冲超过上限（服务端未发送事件空行分隔）",
            ));
        }
        self.raw.extend_from_slice(bytes);
        Ok(())
    }

    /// 取出一个完整的 SSE 块（含空行分隔符）并解码。
    fn next_block(&mut self) -> Option<String> {
        let from = self.scan_from.max(self.start).min(self.raw.len());
        let lf = self.raw[from..]
            .windows(2)
            .position(|w| w == b"\n\n")
            .map(|p| from + p + 2);
        let crlf = self.raw[from..]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| from + p + 4);
        let end = match (lf, crlf) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => {
                // 仅保留末尾 3 字节重叠（CRLFCRLF 最长 4 字节）供跨 chunk 分隔符匹配。
                self.scan_from = self.raw.len().saturating_sub(3).max(self.start);
                return None;
            }
        };
        let block = self.raw[self.start..end].to_vec();
        self.start = end;
        self.scan_from = self.start;
        if self.start >= self.raw.len() {
            self.raw.clear();
            self.start = 0;
            self.scan_from = 0;
        } else if self.start >= 64 * 1024 {
            self.raw.drain(..self.start);
            self.scan_from = self.scan_from.saturating_sub(self.start);
            self.start = 0;
        }
        Some(String::from_utf8_lossy(&block).into_owned())
    }

    /// 流结束时处理没有空行结尾的残留块。
    fn finish(&mut self) -> Option<String> {
        let tail = &self.raw[self.start.min(self.raw.len())..];
        if tail.is_empty() {
            self.raw.clear();
            self.start = 0;
            self.scan_from = 0;
            return None;
        }
        let block = tail.to_vec();
        self.raw.clear();
        self.start = 0;
        self.scan_from = 0;
        Some(String::from_utf8_lossy(&block).into_owned())
    }
}

/// 解析一个 SSE 块，追加事件。返回 `true` 表示遇到流中错误帧，应停止读取。
///
/// `tool_calls` 是增量分片（index/id/function.name/arguments），交给
/// `assembler` 累积；文本 token 与工具调用的相对顺序由 `events.len()` 记录。
fn events_from_block(
    block: &str,
    events: &mut Vec<StreamEvent>,
    assembler: &mut ToolCallAssembler,
) -> bool {
    for line in block.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            events.push(StreamEvent::Done);
            continue;
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        // 流建立后服务端仍可能下发 {"error":...}，必须上报而非静默丢弃。
        if let Some(err) = json.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("LLM 流式响应返回错误");
            events.push(StreamEvent::Error(msg.to_string()));
            return true;
        }
        let delta = &json["choices"][0]["delta"];
        if let Some(thinking) = delta["reasoning_content"]
            .as_str()
            .or_else(|| delta["reasoning"].as_str())
        {
            if !thinking.is_empty() {
                events.push(StreamEvent::Thinking(thinking.to_string()));
            }
        }
        if let Some(token) = delta["content"].as_str() {
            if !token.is_empty() {
                events.push(StreamEvent::Token(token.to_string()));
            }
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for call in calls {
                let index = call["index"].as_u64().unwrap_or(0) as usize;
                if let Err(e) = assembler.push(
                    index,
                    call["id"].as_str(),
                    call["function"]["name"].as_str(),
                    call["function"]["arguments"].as_str(),
                    events.len(),
                ) {
                    events.push(StreamEvent::Error(format!("工具调用数据无效: {e}")));
                    return true;
                }
            }
        }
    }
    false
}

/// 解析非流式 OpenAI chat/completions JSON 响应（部分网关忽略 `stream:true`）。
fn events_from_json_response(body: &str) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
        events.push(StreamEvent::Error(
            "LLM 返回了非流式响应，但内容不是合法 JSON".into(),
        ));
        return events;
    };
    if let Some(err) = json.get("error") {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .or_else(|| err.as_str())
            .unwrap_or("LLM 返回错误");
        events.push(StreamEvent::Error(msg.to_string()));
        return events;
    }
    let Some(choices) = json.get("choices").and_then(|c| c.as_array()) else {
        events.push(StreamEvent::Error(
            "LLM 返回的 JSON 响应缺少 choices".into(),
        ));
        return events;
    };
    let Some(first) = choices.first() else {
        events.push(StreamEvent::Error(
            "LLM 返回的 JSON 响应 choices 为空".into(),
        ));
        return events;
    };
    let message = &first["message"];
    if let Some(thinking) = message["reasoning_content"]
        .as_str()
        .or_else(|| message["reasoning"].as_str())
    {
        if !thinking.is_empty() {
            events.push(StreamEvent::Thinking(thinking.to_string()));
        }
    }
    if let Some(content) = message["content"].as_str() {
        if !content.is_empty() {
            events.push(StreamEvent::Token(content.to_string()));
        }
    } else if let Some(parts) = message["content"].as_array() {
        for part in parts {
            if let Some(text) = part["text"].as_str() {
                if !text.is_empty() {
                    events.push(StreamEvent::Token(text.to_string()));
                }
            }
        }
    } else if let Some(text) = first["text"].as_str() {
        if !text.is_empty() {
            events.push(StreamEvent::Token(text.to_string()));
        }
    }
    if let Some(calls) = message["tool_calls"].as_array() {
        let mut assembler = ToolCallAssembler::default();
        for call in calls {
            let args = match &call["function"]["arguments"] {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            };
            if let Err(e) = assembler.push_complete(
                call["id"].as_str(),
                call["function"]["name"].as_str(),
                Some(&args),
                events.len(),
            ) {
                events.push(StreamEvent::Error(format!("工具调用数据无效: {e}")));
                return events;
            }
        }
        for (_, call) in assembler.finish() {
            events.push(StreamEvent::ToolCall(call));
        }
    }
    events.push(StreamEvent::Done);
    events
}

fn emit_sse_blocks(
    decoder: &mut SseDecoder,
    assembler: &mut ToolCallAssembler,
    batch: &mut Vec<StreamEvent>,
    on_event: &(dyn Fn(StreamEvent) + Send + Sync),
) -> (bool, bool) {
    let mut done = false;
    while let Some(block) = decoder.next_block() {
        batch.clear();
        let had_error = events_from_block(&block, batch, assembler);
        for ev in batch.drain(..) {
            if matches!(ev, StreamEvent::Done) {
                done = true;
            } else {
                on_event(ev);
            }
        }
        if had_error {
            return (done, true);
        }
        if done {
            break;
        }
    }
    (done, false)
}

/// OpenAI 工具声明：`{"type":"function","function":{name,description,parameters}}`。
fn tools_to_wire(tools: &[ToolSpec]) -> serde_json::Value {
    serde_json::Value::Array(
        tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    }
                })
            })
            .collect(),
    )
}

/// OpenAI 兼容流式供应商。
pub struct OpenAiProvider {
    config: OpenAiConfig,
    client: reqwest::Client,
}

impl OpenAiProvider {
    pub fn new(config: OpenAiConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(600))
            // 不跟随重定向，避免 Authorization 头被转发到其它主机。
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| DomainError::protocol("ai", format!("创建 HTTP 客户端失败: {e}")))?;
        Ok(Self { config, client })
    }

    fn to_wire(messages: &[ChatMessage]) -> Vec<serde_json::Value> {
        messages
            .iter()
            .map(|m| match m {
                ChatMessage::System(s) => serde_json::json!({ "role": "system", "content": s }),
                ChatMessage::User(s) => serde_json::json!({ "role": "user", "content": s }),
                ChatMessage::UserWithImages { text, images } => {
                    let mut parts = Vec::with_capacity(images.len() + 1);
                    if !text.is_empty() {
                        parts.push(serde_json::json!({ "type": "text", "text": text }));
                    }
                    for img in images {
                        let url = format!("data:{};base64,{}", img.mime_type, img.base64);
                        parts.push(serde_json::json!({
                            "type": "image_url",
                            "image_url": { "url": url },
                        }));
                    }
                    serde_json::json!({ "role": "user", "content": parts })
                }
                ChatMessage::Assistant(s) => {
                    serde_json::json!({ "role": "assistant", "content": s })
                }
                ChatMessage::AssistantToolCalls { text, calls } => {
                    // OpenAI 要求 assistant 的 tool_calls 与随后 tool 消息的
                    // tool_call_id 一一对应；content 为空时用 null 而不是空串。
                    let tool_calls: Vec<serde_json::Value> = calls
                        .iter()
                        .map(|c| {
                            serde_json::json!({
                                "id": c.id,
                                "type": "function",
                                "function": { "name": c.name, "arguments": c.arguments },
                            })
                        })
                        .collect();
                    serde_json::json!({
                        "role": "assistant",
                        "content": if text.is_empty() { serde_json::Value::Null } else { serde_json::json!(text) },
                        "tool_calls": tool_calls,
                    })
                }
                ChatMessage::ToolResult(r) => serde_json::json!({
                    "role": "tool",
                    "tool_call_id": r.call_id,
                    "content": r.content,
                }),
            })
            .collect()
    }
}

#[async_trait]
impl LlmProvider for OpenAiProvider {
    fn name(&self) -> &str {
        "openai-compatible"
    }

    fn supports_tools(&self) -> bool {
        true
    }

    async fn chat_stream(&self, request: &ChatRequest) -> Result<Vec<StreamEvent>> {
        let events = std::sync::Mutex::new(Vec::new());
        self.chat_stream_live(request, &|ev| {
            events.lock().unwrap_or_else(|e| e.into_inner()).push(ev);
        })
        .await?;
        Ok(events.into_inner().unwrap_or_else(|e| e.into_inner()))
    }

    async fn chat_stream_live(
        &self,
        request: &ChatRequest,
        on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<()> {
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": Self::to_wire(&request.messages),
            "stream": true,
        });
        if !request.tools.is_empty() {
            body["tools"] = tools_to_wire(&request.tools);
            body["tool_choice"] = serde_json::json!("auto");
        }
        if request.thinking_effort != crate::ThinkingEffort::Off {
            body["reasoning_effort"] = serde_json::json!(request.thinking_effort.as_str());
        }

        let raw_key = self.config.api_key.trim();
        let key = raw_key
            .strip_prefix("Bearer ")
            .or_else(|| raw_key.strip_prefix("bearer "))
            .unwrap_or(raw_key)
            .trim();
        let has_auth = !key.is_empty();
        let response = crate::send_with_safe_redirects(
            &self.client,
            &url,
            has_auth,
            "请求 LLM 失败",
            |client, url| {
                let mut request = client
                    .post(url)
                    .json(&body)
                    .header("Content-Type", "application/json");
                if has_auth {
                    request = request.bearer_auth(key);
                }
                request
            },
        )
        .await?;
        if !response.status().is_success() {
            let status = response.status();
            let bytes =
                crate::read_response_prefix_limited(response, crate::MAX_AI_ERROR_BODY_BYTES)
                    .await;
            let text = String::from_utf8_lossy(&bytes);
            return Err(DomainError::protocol(
                "ai",
                format!("LLM 返回错误 {status}: {}", truncate_chars(&text, 200)),
            ));
        }
        if response
            .content_length()
            .is_some_and(|n| n > crate::MAX_AI_STREAM_BYTES as u64)
        {
            return Err(DomainError::protocol("ai", "LLM 流式响应超过大小上限"));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        // 即使 Content-Type 标成 event-stream，也先嗅探首字节：部分网关在 HTTP 200
        // 下直接回普通 JSON（含 {"error":...}），不能当成空 SSE 流吞掉。
        let mut mode = if content_type.contains("json") && !content_type.contains("event-stream") {
            ResponseMode::Json
        } else {
            ResponseMode::Sniff
        };

        let mut stream = response.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut assembler = ToolCallAssembler::default();
        let mut batch = Vec::new();
        let mut total_bytes = 0usize;
        let mut sniff_buf: Vec<u8> = Vec::new();
        let mut json_buf: Vec<u8> = Vec::new();
        let mut done_stream = false;
        // 空闲超时：连接建立后服务端长时间不发送数据时，不能无限挂起调用方。
        const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
        loop {
            let chunk = match tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await {
                Ok(Some(chunk)) => chunk
                    .map_err(|e| DomainError::network("ai", format!("读取流失败: {e}"), true))?,
                Ok(None) => break,
                Err(_) => {
                    return Err(DomainError::network(
                        "ai",
                        "LLM 流式响应超时（空闲无数据）",
                        true,
                    ))
                }
            };
            total_bytes = total_bytes.saturating_add(chunk.len());
            if total_bytes > crate::MAX_AI_STREAM_BYTES {
                return Err(DomainError::protocol("ai", "LLM 流式响应超过大小上限"));
            }
            match mode {
                ResponseMode::Sniff => {
                    sniff_buf.extend_from_slice(&chunk);
                    if let Some(first) = sniff_buf.iter().copied().find(|b| !b.is_ascii_whitespace())
                    {
                        if first == b'{' || first == b'[' {
                            mode = ResponseMode::Json;
                            json_buf.append(&mut sniff_buf);
                        } else {
                            mode = ResponseMode::Sse;
                            decoder.push(&sniff_buf)?;
                            sniff_buf.clear();
                            let (done, stopped) = emit_sse_blocks(
                                &mut decoder,
                                &mut assembler,
                                &mut batch,
                                on_event,
                            );
                            if stopped {
                                return Ok(());
                            }
                            done_stream = done;
                        }
                    }
                }
                ResponseMode::Json => json_buf.extend_from_slice(&chunk),
                ResponseMode::Sse => {
                    decoder.push(&chunk)?;
                    let (done, stopped) =
                        emit_sse_blocks(&mut decoder, &mut assembler, &mut batch, on_event);
                    if stopped {
                        return Ok(());
                    }
                    done_stream = done;
                }
            }
            if done_stream {
                break;
            }
        }
        if mode == ResponseMode::Sniff {
            if sniff_buf.iter().all(|b| b.is_ascii_whitespace()) {
                on_event(StreamEvent::Done);
                return Ok(());
            }
            mode = ResponseMode::Json;
            json_buf.append(&mut sniff_buf);
        }
        if mode == ResponseMode::Json {
            let events = events_from_json_response(&String::from_utf8_lossy(&json_buf));
            let has_error = events
                .iter()
                .any(|ev| matches!(ev, StreamEvent::Error(_)));
            for ev in events {
                if !matches!(ev, StreamEvent::Done) {
                    on_event(ev);
                }
            }
            if !has_error {
                on_event(StreamEvent::Done);
            }
            return Ok(());
        }
        if let Some(block) = decoder.finish() {
            batch.clear();
            events_from_block(&block, &mut batch, &mut assembler);
            for ev in batch.drain(..) {
                if !matches!(ev, StreamEvent::Done) {
                    on_event(ev);
                }
            }
        }
        for (_, call) in assembler.finish() {
            on_event(StreamEvent::ToolCall(call));
        }
        on_event(StreamEvent::Done);
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponseMode {
    Sniff,
    Sse,
    Json,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{MockRequest, MockResponse, MockServer};
    use crate::ToolCall;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    #[test]
    fn to_wire_maps_roles() {
        let msgs = vec![
            ChatMessage::System("sys".into()),
            ChatMessage::User("hi".into()),
            ChatMessage::Assistant("yo".into()),
        ];
        let wire = OpenAiProvider::to_wire(&msgs);
        assert_eq!(wire[0]["role"], "system");
        assert_eq!(wire[1]["role"], "user");
        assert_eq!(wire[2]["role"], "assistant");
    }

    #[test]
    fn default_config() {
        let cfg = OpenAiConfig::default();
        assert!(cfg.base_url.contains("openai.com"));
        assert!(OpenAiProvider::new(cfg).is_ok());
    }

    #[test]
    fn truncate_chars_is_multibyte_safe() {
        let s = "中".repeat(10);
        assert_eq!(truncate_chars(&s, 5), "中".repeat(5));
        // 旧写法 &s[..5] 会在多字节字符中间 panic。
        assert_eq!(truncate_chars(&s, 0), "");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }

    #[test]
    fn decoder_preserves_utf8_split_across_chunks() {
        let full = "data: {\"choices\":[{\"delta\":{\"content\":\"中文\"}}]}\n\n";
        let bytes = full.as_bytes();
        let zh_start = bytes
            .windows("中".len())
            .position(|w| w == "中".as_bytes())
            .unwrap();
        // 在「中」的第一个字节之后切断，模拟网络分包切在 UTF-8 字符中间。
        let mut decoder = SseDecoder::default();
        decoder.push(&bytes[..zh_start + 1]).unwrap();
        assert!(decoder.next_block().is_none());
        decoder.push(&bytes[zh_start + 1..]).unwrap();
        let block = decoder.next_block().unwrap();
        assert!(
            block.contains("中文"),
            "跨 chunk 的多字节字符被破坏: {block}"
        );

        let mut events = Vec::new();
        assert!(!events_from_block(
            &block,
            &mut events,
            &mut ToolCallAssembler::default()
        ));
        assert_eq!(events, vec![StreamEvent::Token("中文".to_string())]);
    }

    #[test]
    fn decoder_handles_crlf_sse() {
        let mut decoder = SseDecoder::default();
        decoder
            .push(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\r\n\r\n")
            .unwrap();
        let block = decoder.next_block().unwrap();
        let mut events = Vec::new();
        assert!(!events_from_block(
            &block,
            &mut events,
            &mut ToolCallAssembler::default()
        ));
        assert_eq!(events, vec![StreamEvent::Token("ok".to_string())]);
    }

    #[test]
    fn decoder_handles_lf_sse_and_done() {
        let mut decoder = SseDecoder::default();
        decoder
            .push(b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\ndata: [DONE]\n\n")
            .unwrap();
        let mut events = Vec::new();
        while let Some(block) = decoder.next_block() {
            events_from_block(&block, &mut events, &mut ToolCallAssembler::default());
        }
        assert_eq!(
            events,
            vec![StreamEvent::Token("a".to_string()), StreamEvent::Done]
        );
    }

    #[test]
    fn stream_error_frame_is_reported() {
        let mut events = Vec::new();
        let stopped = events_from_block(
            "data: {\"error\":{\"message\":\"rate limited\"}}\n\n",
            &mut events,
            &mut ToolCallAssembler::default(),
        );
        assert!(stopped);
        assert_eq!(events, vec![StreamEvent::Error("rate limited".to_string())]);
    }

    #[test]
    fn decoder_finishes_trailing_block_without_blank_line() {
        let mut decoder = SseDecoder::default();
        decoder
            .push(b"data: {\"choices\":[{\"delta\":{\"content\":\"tail\"}}]}")
            .unwrap();
        assert!(decoder.next_block().is_none());
        let block = decoder.finish().unwrap();
        let mut events = Vec::new();
        events_from_block(&block, &mut events, &mut ToolCallAssembler::default());
        assert_eq!(events, vec![StreamEvent::Token("tail".to_string())]);
    }

    #[test]
    fn decoder_rejects_overlong_unterminated_buffer() {
        // 回归：服务端持续发送无空行分隔的数据时，缓冲必须在上限处返回错误而非无限增长。
        let mut decoder = SseDecoder::default();
        let chunk = vec![b'x'; 64 * 1024];
        let mut rejected = false;
        for _ in 0..(MAX_SSE_BUFFER / chunk.len() + 2) {
            if let Err(e) = decoder.push(&chunk) {
                assert!(e.to_string().contains("上限"), "{e}");
                rejected = true;
                break;
            }
        }
        assert!(rejected, "超过 MAX_SSE_BUFFER 必须返回错误");
    }

    #[test]
    fn decoder_finds_delimiters_split_across_chunks_incrementally() {
        let mut decoder = SseDecoder::default();
        for part in [
            b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\r".as_slice(),
            b"\n\r".as_slice(),
            b"\n".as_slice(),
            b"data: {\"choices\":[{\"delta\":{\"content\":\"b\"}}]}\n".as_slice(),
            b"\n".as_slice(),
        ] {
            decoder.push(part).unwrap();
        }
        let mut events = Vec::new();
        while let Some(block) = decoder.next_block() {
            events_from_block(&block, &mut events, &mut ToolCallAssembler::default());
        }
        assert_eq!(
            events,
            vec![
                StreamEvent::Token("a".to_string()),
                StreamEvent::Token("b".to_string())
            ]
        );
    }

    /// 解析一串 SSE 块并像真实流一样在结束时插回工具调用。
    fn parse_blocks(blocks: &[&str]) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let mut assembler = ToolCallAssembler::default();
        for block in blocks {
            events_from_block(block, &mut events, &mut assembler);
        }
        for (at, call) in assembler.finish().into_iter().rev() {
            let at = at.min(events.len());
            events.insert(at, StreamEvent::ToolCall(call));
        }
        events
    }

    #[test]
    fn tool_call_fragments_are_joined_per_index() {
        let events = parse_blocks(&[
            r#"data: {"choices":[{"delta":{"content":"好的，"}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read_","arguments":"{\"path\""}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"file","arguments":":\"a.txt\"}"}}]}}]}"#,
        ]);
        assert_eq!(
            events,
            vec![
                StreamEvent::Token("好的，".into()),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_a".into(),
                    name: "read_file".into(),
                    arguments: "{\"path\":\"a.txt\"}".into(),
                }),
            ]
        );
    }

    #[test]
    fn multiple_tool_calls_and_text_keep_arrival_order() {
        let events = parse_blocks(&[
            r#"data: {"choices":[{"delta":{"content":"先查两个文件"}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"stat","arguments":"{\"p\":1}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"然后总结"}}]}"#,
        ]);
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| match e {
                StreamEvent::Thinking(_) => "think",
                StreamEvent::Token(_) => "text",
                StreamEvent::ToolCall(_) => "tool",
                StreamEvent::Done => "done",
                StreamEvent::Error(_) => "err",
            })
            .collect();
        // 工具调用按首次分片的位置插回：两段文本之间。
        assert_eq!(kinds, vec!["text", "tool", "tool", "text"]);
        match &events[1] {
            StreamEvent::ToolCall(c) => assert_eq!(c.id, "c1"),
            _ => panic!("第二个事件应为工具调用"),
        }
    }

    #[test]
    fn parses_reasoning_content_and_encodes_images() {
        let events = parse_blocks(&[
            r#"data: {"choices":[{"delta":{"reasoning_content":"先分析错误日志"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"结论如下"}}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(
            events,
            vec![
                StreamEvent::Thinking("先分析错误日志".into()),
                StreamEvent::Token("结论如下".into()),
                StreamEvent::Done,
            ]
        );
        let wire = OpenAiProvider::to_wire(&[ChatMessage::UserWithImages {
            text: "看图".into(),
            images: vec![crate::ImageAttachment {
                mime_type: "image/png".into(),
                base64: "AAAA".into(),
            }],
        }]);
        assert_eq!(wire[0]["content"][0]["type"], "text");
        assert_eq!(wire[0]["content"][1]["type"], "image_url");
        assert_eq!(
            wire[0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
    }

    #[test]
    fn empty_arguments_normalize_and_invalid_json_is_preserved() {
        let events = parse_blocks(&[
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"ping"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"broken","arguments":"{\"x\":"}}]}}]}"#,
        ]);
        match &events[0] {
            StreamEvent::ToolCall(c) => assert_eq!(c.arguments, "{}", "空参数应归一为 {{}}"),
            _ => panic!("应为工具调用"),
        }
        match &events[1] {
            StreamEvent::ToolCall(c) => assert_eq!(c.arguments, "{\"x\":", "非法 JSON 原样保留"),
            _ => panic!("应为工具调用"),
        }
    }

    #[test]
    fn tools_wire_format_matches_openai() {
        let tools = vec![ToolSpec {
            name: "srv__read_file".into(),
            description: "读取文件".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
            }),
        }];
        let wire = tools_to_wire(&tools);
        assert_eq!(wire[0]["type"], "function");
        assert_eq!(wire[0]["function"]["name"], "srv__read_file");
        assert_eq!(wire[0]["function"]["parameters"]["required"][0], "path");
    }

    fn test_provider(base_url: &str, api_key: &str) -> OpenAiProvider {
        OpenAiProvider::new(OpenAiConfig {
            base_url: base_url.to_string(),
            api_key: api_key.to_string(),
            model: "test-model".into(),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn follows_same_origin_redirect_and_preserves_auth() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let seen_handler = seen.clone();
        let server = MockServer::start(move |req: MockRequest| {
            let auth = req
                .headers
                .get("authorization")
                .cloned()
                .unwrap_or_default();
            seen_handler
                .lock()
                .unwrap()
                .push((req.path.clone(), auth));
            match req.path.as_str() {
                "/v1/chat/completions" => MockResponse::redirect(307, "/v2/chat/completions"),
                "/v2/chat/completions" => MockResponse::json(
                    200,
                    r#"{"choices":[{"message":{"role":"assistant","content":"redirected"}}]}"#,
                ),
                _ => MockResponse::new(404),
            }
        })
        .await;
        let provider = test_provider(&format!("{}/v1", server.base_url), "secret-key");
        let events = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User("hi".into())]))
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![
                StreamEvent::Token("redirected".into()),
                StreamEvent::Done
            ]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[1].0, "/v2/chat/completions");
        assert_eq!(seen[1].1, "Bearer secret-key");
    }

    #[tokio::test]
    async fn rejects_cross_origin_redirect_without_leaking_api_key() {
        let target_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits = target_hits.clone();
        let target = MockServer::start(move |_req: MockRequest| {
            hits.fetch_add(1, Ordering::SeqCst);
            MockResponse::json(
                200,
                r#"{"choices":[{"message":{"content":"leaked"}}]}"#,
            )
        })
        .await;
        let target_url = format!("{}/v1/chat/completions", target.base_url);
        let source = MockServer::start(move |_req: MockRequest| {
            MockResponse::redirect(307, &target_url)
        })
        .await;
        let provider = test_provider(&format!("{}/v1", source.base_url), "secret-key");
        let err = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User("hi".into())]))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("不同源") && msg.contains("API Key"), "{msg}");
        assert_eq!(target_hits.load(Ordering::SeqCst), 0, "目标源不应收到请求");
    }

    #[tokio::test]
    async fn large_error_body_is_truncated_not_dropped() {
        let body = format!("upstream failure detail {}", "x".repeat(70 * 1024));
        let server = MockServer::start(move |_req: MockRequest| {
            MockResponse::new(500)
                .header("Content-Type", "text/plain")
                .body(body.clone())
        })
        .await;
        let provider = test_provider(&format!("{}/v1", server.base_url), "k");
        let err = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User("hi".into())]))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("upstream failure detail"), "{err}");
        assert!(err.contains("500"), "{err}");
    }

    #[tokio::test]
    async fn parses_normal_json_response_and_error_when_stream_ignored() {
        let server = MockServer::start(|req: MockRequest| {
            if req.body.contains("error-test") {
                MockResponse::json(200, r#"{"error":{"message":"model unavailable"}}"#)
            } else {
                MockResponse::json(
                    200,
                    r#"{"choices":[{"message":{"role":"assistant","content":"ok","tool_calls":[{"id":"call_1","type":"function","function":{"name":"srv__read_file","arguments":"{\"path\":\"a\"}"}}]}}]}"#,
                )
            }
        })
        .await;
        let provider = test_provider(&format!("{}/v1", server.base_url), "k");
        let events = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User("hi".into())]))
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![
                StreamEvent::Token("ok".into()),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "srv__read_file".into(),
                    arguments: "{\"path\":\"a\"}".into(),
                }),
                StreamEvent::Done,
            ]
        );
        let err_events = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User(
                "error-test".into(),
            )]))
            .await
            .unwrap();
        assert_eq!(
            err_events,
            vec![StreamEvent::Error("model unavailable".into())]
        );
    }

    #[tokio::test]
    async fn parses_real_sse_over_http_and_json_error_with_sse_content_type() {
        let server = MockServer::start(|req: MockRequest| {
            if req.body.contains("error-test") {
                MockResponse::new(200)
                    .header("Content-Type", "text/event-stream")
                    .body(r#"{"error":{"message":"gateway error"}}"#)
            } else {
                MockResponse::new(200)
                    .header("Content-Type", "text/event-stream")
                    .body(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"流\"}}]}\n\n\
                         data: [DONE]\n\n",
                    )
            }
        })
        .await;
        let provider = test_provider(&format!("{}/v1", server.base_url), "k");
        let events = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User("hi".into())]))
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![StreamEvent::Token("流".into()), StreamEvent::Done]
        );
        let err_events = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User(
                "error-test".into(),
            )]))
            .await
            .unwrap();
        assert_eq!(
            err_events,
            vec![StreamEvent::Error("gateway error".into())]
        );
    }

    #[test]
    fn assistant_tool_calls_and_results_map_to_wire() {
        let msgs = vec![
            ChatMessage::AssistantToolCalls {
                text: String::new(),
                calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: "srv__read_file".into(),
                    arguments: "{\"path\":\"a\"}".into(),
                }],
            },
            ChatMessage::ToolResult(crate::ToolResult {
                call_id: "call_1".into(),
                name: "srv__read_file".into(),
                content: "hello".into(),
                is_error: false,
            }),
        ];
        let wire = OpenAiProvider::to_wire(&msgs);
        assert_eq!(wire[0]["role"], "assistant");
        assert!(wire[0]["content"].is_null());
        assert_eq!(wire[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(
            wire[0]["tool_calls"][0]["function"]["name"],
            "srv__read_file"
        );
        assert_eq!(wire[1]["role"], "tool");
        assert_eq!(wire[1]["tool_call_id"], "call_1");
    }
}
