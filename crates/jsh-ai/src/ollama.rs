//! Ollama 供应商：本地 `/api/chat` 的逐行 JSON（NDJSON）流式响应。
//!
//! Ollama 不需要 api_key；每个响应行是一个完整 JSON 对象，
//! `message.content` 为增量文本，`done: true` 表示流结束。

use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use jsh_core::{DomainError, Result};
use serde::{Deserialize, Serialize};

use crate::tools::ToolCallAssembler;
use crate::{ChatMessage, ChatRequest, LlmProvider, StreamEvent, ToolSpec};

const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Ollama 供应商配置（无需 api_key；兼容 camelCase 与 snake_case）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OllamaConfig {
    #[serde(alias = "base_url")]
    pub base_url: String,
    pub model: String,
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            base_url: "http://localhost:11434".into(),
            model: "llama3.2".into(),
        }
    }
}

/// 按字符安全截断，避免 `&str[..byte_len]` 在多字节字符中间 panic。
fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 单条 NDJSON 行缓冲上限，防止服务端持续发送无换行数据耗尽内存。
const MAX_LINE_BUFFER: usize = 1024 * 1024;

/// 逐行（NDJSON）解码器：以原始字节累积，只在拿到完整的一行后才 UTF-8 解码，
/// 避免网络 chunk 切在多字节字符中间产生 U+FFFD。
#[derive(Default)]
struct LineDecoder {
    raw: Vec<u8>,
    /// 已消费行起点。
    start: usize,
    /// 下次扫描换行的起始索引，避免每个 chunk 从头 O(n²) 重扫。
    scan_from: usize,
}

impl LineDecoder {
    fn push(&mut self, bytes: &[u8]) -> Result<()> {
        let pending = self.raw.len().saturating_sub(self.start);
        if pending.saturating_add(bytes.len()) > MAX_LINE_BUFFER {
            return Err(DomainError::protocol(
                "ai",
                "Ollama 行缓冲超过上限（服务端未发送换行）",
            ));
        }
        self.raw.extend_from_slice(bytes);
        Ok(())
    }

    /// 取出下一非空行；内部跳过空行，避免空行阻断后续处理。
    fn next_line(&mut self) -> Option<String> {
        loop {
            let from = self.scan_from.max(self.start).min(self.raw.len());
            let pos = self.raw[from..].iter().position(|&b| b == b'\n');
            let Some(pos) = pos else {
                self.scan_from = self.raw.len();
                return None;
            };
            let end = from + pos + 1;
            let line = self.raw[self.start..end].to_vec();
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
            let text = String::from_utf8_lossy(&line)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }

    /// 流结束时处理没有换行结尾的残留行。
    fn finish(&mut self) -> Option<String> {
        let tail = &self.raw[self.start.min(self.raw.len())..];
        if tail.is_empty() {
            self.raw.clear();
            self.start = 0;
            self.scan_from = 0;
            return None;
        }
        let line = tail.to_vec();
        self.raw.clear();
        self.start = 0;
        self.scan_from = 0;
        let text = String::from_utf8_lossy(&line)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }
}

/// 记录 Done，避免重复追加。
#[cfg(test)]
fn mark_done(events: &mut Vec<StreamEvent>) {
    if !events.iter().any(|e| matches!(e, StreamEvent::Done)) {
        events.push(StreamEvent::Done);
    }
}

/// 解析一行 NDJSON。返回 `true` 表示流应停止（error 或 done）。
fn event_from_line(
    line: &str,
    events: &mut Vec<StreamEvent>,
    assembler: &mut ToolCallAssembler,
) -> bool {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    if let Some(err) = json.get("error") {
        let msg = err
            .as_str()
            .map(str::to_string)
            .or_else(|| {
                err.get("message")
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "Ollama 流式响应返回错误".into());
        events.push(StreamEvent::Error(msg));
        return true;
    }
    if let Some(thinking) = json["message"]["thinking"].as_str() {
        if !thinking.is_empty() {
            events.push(StreamEvent::Thinking(thinking.to_string()));
        }
    }
    if let Some(content) = json["message"]["content"].as_str() {
        if !content.is_empty() {
            events.push(StreamEvent::Token(content.to_string()));
        }
    }
    // Ollama 的工具调用随 message.tool_calls 给出（arguments 通常是对象）。
    // 同一条消息可能有多个调用；按数组下标拼接，arguments 统一转成字符串。
    if let Some(calls) = json["message"]["tool_calls"].as_array() {
        for call in calls {
            let args = match &call["function"]["arguments"] {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            };
            // 唯一 index：不同 NDJSON 行里的下标会重复。
            if let Err(e) = assembler.push_complete(
                call["id"].as_str(),
                call["function"]["name"].as_str(),
                Some(&args),
                events.len(),
            ) {
                events.push(StreamEvent::Error(format!("工具调用数据无效: {e}")));
                return true;
            }
        }
    }
    json["done"].as_bool() == Some(true)
}

/// 处理 NDJSON 流中的完整行；返回 `true` 表示流已结束（done 或 error）。
fn process_ndjson_lines(
    decoder: &mut LineDecoder,
    assembler: &mut ToolCallAssembler,
    batch: &mut Vec<StreamEvent>,
    on_event: &(dyn Fn(StreamEvent) + Send + Sync),
) -> bool {
    while let Some(line) = decoder.next_line() {
        batch.clear();
        let finished = event_from_line(&line, batch, assembler);
        for ev in batch.drain(..) {
            if !matches!(ev, StreamEvent::Done) {
                on_event(ev);
            }
        }
        if finished {
            for (_, call) in std::mem::take(assembler).finish() {
                on_event(StreamEvent::ToolCall(call));
            }
            on_event(StreamEvent::Done);
            return true;
        }
    }
    false
}

/// 把已拼接的工具调用按首次出现位置插回事件序列。
#[cfg(test)]
fn flush_tool_calls(events: &mut Vec<StreamEvent>, assembler: &mut ToolCallAssembler) {
    let done = std::mem::take(assembler).finish();
    for (at, call) in done.into_iter().rev() {
        let at = at.min(events.len());
        events.insert(at, StreamEvent::ToolCall(call));
    }
}

/// Ollama 工具声明（与 OpenAI function 格式一致）。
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

/// Ollama 流式供应商。
pub struct OllamaProvider {
    config: OllamaConfig,
    client: reqwest::Client,
}

impl OllamaProvider {
    pub fn new(config: OllamaConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(600))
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
                    let imgs: Vec<&str> = images.iter().map(|i| i.base64.as_str()).collect();
                    serde_json::json!({
                        "role": "user",
                        "content": text,
                        "images": imgs,
                    })
                }
                ChatMessage::Assistant(s) => {
                    serde_json::json!({ "role": "assistant", "content": s })
                }
                ChatMessage::AssistantToolCalls { text, calls } => {
                    // Ollama 的 arguments 是对象而非字符串；非法 JSON 退回空对象
                    // （原始参数在工具结果错误里仍可被模型看到）。
                    let tool_calls: Vec<serde_json::Value> = calls
                        .iter()
                        .map(|c| {
                            let arguments = serde_json::from_str::<serde_json::Value>(&c.arguments)
                                .ok()
                                .filter(serde_json::Value::is_object)
                                .unwrap_or_else(|| serde_json::json!({}));
                            serde_json::json!({
                                "function": { "name": c.name, "arguments": arguments },
                            })
                        })
                        .collect();
                    serde_json::json!({
                        "role": "assistant",
                        "content": text,
                        "tool_calls": tool_calls,
                    })
                }
                ChatMessage::ToolResult(r) => serde_json::json!({
                    "role": "tool",
                    "content": r.content,
                    "tool_name": r.name,
                }),
            })
            .collect()
    }
}

#[async_trait]
impl LlmProvider for OllamaProvider {
    fn name(&self) -> &str {
        "ollama"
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
        let url = format!("{}/api/chat", self.config.base_url.trim_end_matches('/'));
        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": Self::to_wire(&request.messages),
            "stream": true,
        });
        if !request.tools.is_empty() {
            body["tools"] = tools_to_wire(&request.tools);
        }
        if request.thinking_effort != crate::ThinkingEffort::Off {
            body["think"] = serde_json::json!(true);
        }

        let response = crate::send_with_safe_redirects(
            &self.client,
            &url,
            false,
            "请求 Ollama 失败",
            |client, url| client.post(url).json(&body),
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
                format!("Ollama 返回错误 {status}: {}", truncate_chars(&text, 200)),
            ));
        }
        if response
            .content_length()
            .is_some_and(|n| n > crate::MAX_AI_STREAM_BYTES as u64)
        {
            return Err(DomainError::protocol(
                "ai",
                "Ollama 流式响应超过大小上限",
            ));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut mode = if content_type.contains("ndjson") || content_type.contains("jsonl") {
            ResponseMode::Ndjson
        } else if content_type.contains("json") {
            ResponseMode::Json
        } else {
            ResponseMode::Sniff
        };

        let mut stream = response.bytes_stream();
        let mut decoder = LineDecoder::default();
        let mut assembler = ToolCallAssembler::default();
        let mut batch = Vec::new();
        let mut total_bytes = 0usize;
        let mut sniff_buf: Vec<u8> = Vec::new();
        let mut json_buf: Vec<u8> = Vec::new();
        loop {
            // 空闲保护：服务端长时间不推送数据时不能无限挂起调用方。
            let chunk = match tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await {
                Ok(Some(chunk)) => chunk
                    .map_err(|e| DomainError::network("ai", format!("读取流失败: {e}"), true))?,
                Ok(None) => break,
                Err(_) => {
                    return Err(DomainError::network(
                        "ai",
                        "Ollama 流式响应超时（空闲无数据）",
                        true,
                    ))
                }
            };
            total_bytes = total_bytes.saturating_add(chunk.len());
            if total_bytes > crate::MAX_AI_STREAM_BYTES {
                return Err(DomainError::protocol(
                    "ai",
                    "Ollama 流式响应超过大小上限",
                ));
            }
            match mode {
                ResponseMode::Sniff => {
                    sniff_buf.extend_from_slice(&chunk);
                    if let Some(pos) = sniff_buf.iter().position(|&b| b == b'\n') {
                        let first_line = String::from_utf8_lossy(&sniff_buf[..=pos]);
                        if serde_json::from_str::<serde_json::Value>(first_line.trim()).is_ok() {
                            mode = ResponseMode::Ndjson;
                            decoder.push(&sniff_buf)?;
                            sniff_buf.clear();
                        } else {
                            mode = ResponseMode::Json;
                            json_buf.append(&mut sniff_buf);
                        }
                    }
                }
                ResponseMode::Ndjson => decoder.push(&chunk)?,
                ResponseMode::Json => json_buf.extend_from_slice(&chunk),
            }
            if mode == ResponseMode::Ndjson
                && process_ndjson_lines(&mut decoder, &mut assembler, &mut batch, on_event)
            {
                return Ok(());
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
            let text = String::from_utf8_lossy(&json_buf).into_owned();
            if serde_json::from_str::<serde_json::Value>(&text).is_err() {
                on_event(StreamEvent::Error(
                    "Ollama 返回了无法解析的响应内容".into(),
                ));
                return Ok(());
            }
            let mut events = Vec::new();
            event_from_line(&text, &mut events, &mut assembler);
            let has_error = events
                .iter()
                .any(|ev| matches!(ev, StreamEvent::Error(_)));
            for ev in events {
                if !matches!(ev, StreamEvent::Done) {
                    on_event(ev);
                }
            }
            for (_, call) in assembler.finish() {
                on_event(StreamEvent::ToolCall(call));
            }
            if !has_error {
                on_event(StreamEvent::Done);
            }
            return Ok(());
        }
        if let Some(line) = decoder.finish() {
            batch.clear();
            let finished = event_from_line(&line, &mut batch, &mut assembler);
            for ev in batch.drain(..) {
                if !matches!(ev, StreamEvent::Done) {
                    on_event(ev);
                }
            }
            if finished {
                for (_, call) in std::mem::take(&mut assembler).finish() {
                    on_event(StreamEvent::ToolCall(call));
                }
                on_event(StreamEvent::Done);
                return Ok(());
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
    Ndjson,
    Json,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{MockRequest, MockResponse, MockServer};
    use crate::ToolCall;
    use std::sync::Arc;

    #[test]
    fn default_config() {
        let cfg = OllamaConfig::default();
        assert_eq!(cfg.base_url, "http://localhost:11434");
        assert!(OllamaProvider::new(cfg).is_ok());
    }

    #[test]
    fn to_wire_maps_roles() {
        let msgs = vec![
            ChatMessage::System("sys".into()),
            ChatMessage::User("hi".into()),
            ChatMessage::Assistant("yo".into()),
        ];
        let wire = OllamaProvider::to_wire(&msgs);
        assert_eq!(wire[0]["role"], "system");
        assert_eq!(wire[1]["role"], "user");
        assert_eq!(wire[2]["role"], "assistant");
    }

    #[test]
    fn parses_ndjson_tokens_and_done() {
        let mut events = Vec::new();
        let mut asm = ToolCallAssembler::default();
        assert!(!event_from_line(
            r#"{"message":{"role":"assistant","content":"你"},"done":false}"#,
            &mut events,
            &mut asm
        ));
        assert!(event_from_line(
            r#"{"message":{"role":"assistant","content":""},"done":true}"#,
            &mut events,
            &mut asm
        ));
        flush_tool_calls(&mut events, &mut asm);
        mark_done(&mut events);
        assert_eq!(
            events,
            vec![StreamEvent::Token("你".into()), StreamEvent::Done]
        );
    }

    #[test]
    fn reports_error_line() {
        let mut events = Vec::new();
        assert!(event_from_line(
            r#"{"error":"model not found"}"#,
            &mut events,
            &mut ToolCallAssembler::default()
        ));
        assert_eq!(events, vec![StreamEvent::Error("model not found".into())]);
    }

    #[test]
    fn line_decoder_preserves_utf8_split_across_chunks() {
        let full = "{\"message\":{\"content\":\"中文\"},\"done\":false}\n";
        let bytes = full.as_bytes();
        let zh_start = bytes
            .windows("中".len())
            .position(|w| w == "中".as_bytes())
            .unwrap();
        let mut decoder = LineDecoder::default();
        decoder.push(&bytes[..zh_start + 1]).unwrap();
        assert!(decoder.next_line().is_none());
        decoder.push(&bytes[zh_start + 1..]).unwrap();
        let line = decoder.next_line().unwrap();
        let mut events = Vec::new();
        event_from_line(&line, &mut events, &mut ToolCallAssembler::default());
        assert_eq!(events, vec![StreamEvent::Token("中文".to_string())]);
    }

    #[test]
    fn line_decoder_skips_blank_lines() {
        let mut decoder = LineDecoder::default();
        decoder.push(b"\n\n{\"done\":true}\n").unwrap();
        assert_eq!(decoder.next_line().as_deref(), Some("{\"done\":true}"));
        assert!(decoder.next_line().is_none());
    }

    #[test]
    fn line_decoder_rejects_overlong_unterminated_line() {
        let mut decoder = LineDecoder::default();
        let chunk = vec![b'z'; 64 * 1024];
        let mut rejected = false;
        for _ in 0..(MAX_LINE_BUFFER / chunk.len() + 2) {
            if let Err(e) = decoder.push(&chunk) {
                assert!(e.to_string().contains("上限"), "{e}");
                rejected = true;
                break;
            }
        }
        assert!(rejected, "超过 MAX_LINE_BUFFER 必须返回错误");
    }

    #[test]
    fn parses_tool_calls_with_object_arguments() {
        let mut events = Vec::new();
        let mut asm = ToolCallAssembler::default();
        event_from_line(
            r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"srv__read_file","arguments":{"path":"a.txt"}}},{"function":{"name":"srv__stat","arguments":{}}}]},"done":false}"#,
            &mut events,
            &mut asm,
        );
        flush_tool_calls(&mut events, &mut asm);
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "call_0".into(),
                    name: "srv__read_file".into(),
                    arguments: "{\"path\":\"a.txt\"}".into(),
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "srv__stat".into(),
                    arguments: "{}".into(),
                }),
            ]
        );
    }

    #[test]
    fn tool_calls_keep_order_relative_to_text() {
        let mut events = Vec::new();
        let mut asm = ToolCallAssembler::default();
        event_from_line(
            r#"{"message":{"content":"先读文件","tool_calls":[{"function":{"name":"srv__read","arguments":{"p":1}}}]},"done":false}"#,
            &mut events,
            &mut asm,
        );
        event_from_line(
            r#"{"message":{"content":"然后总结"},"done":false}"#,
            &mut events,
            &mut asm,
        );
        flush_tool_calls(&mut events, &mut asm);
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| match e {
                StreamEvent::Token(_) => "text",
                StreamEvent::ToolCall(_) => "tool",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["text", "tool", "text"]);
    }

    fn test_provider(base_url: &str) -> OllamaProvider {
        OllamaProvider::new(OllamaConfig {
            base_url: base_url.to_string(),
            model: "test".into(),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn follows_same_origin_redirect_and_parses_plain_json_response() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_handler = seen.clone();
        let server = MockServer::start(move |req: MockRequest| {
            seen_handler.lock().unwrap().push(req.path.clone());
            if req.path == "/api/chat" {
                MockResponse::redirect(301, "/v2/api/chat")
            } else if req.body.contains("error-test") {
                MockResponse::json(200, r#"{"error":"model not found"}"#)
            } else {
                MockResponse::json(
                    200,
                    "{\n  \"model\": \"test\",\n  \"message\": {\n    \"role\": \"assistant\",\n    \"content\": \"hello\",\n    \"tool_calls\": [{\"function\":{\"name\":\"srv__read_file\",\"arguments\":{\"path\":\"a\"}}}]\n  },\n  \"done\": true\n}",
                )
            }
        })
        .await;
        let provider = test_provider(&server.base_url);
        let events = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User("hi".into())]))
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![
                StreamEvent::Token("hello".into()),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_0".into(),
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
            vec![StreamEvent::Error("model not found".into())]
        );
        let seen = seen.lock().unwrap();
        assert!(seen.contains(&"/v2/api/chat".to_string()), "{seen:?}");
    }

    #[tokio::test]
    async fn parses_ndjson_stream_over_http() {
        let server = MockServer::start(|_req: MockRequest| {
            MockResponse::new(200)
                .header("Content-Type", "application/x-ndjson")
                .body(
                    "{\"message\":{\"content\":\"a\"},\"done\":false}\n\
                     {\"message\":{\"content\":\"b\"},\"done\":true}\n",
                )
        })
        .await;
        let provider = test_provider(&server.base_url);
        let events = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User("hi".into())]))
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![
                StreamEvent::Token("a".into()),
                StreamEvent::Token("b".into()),
                StreamEvent::Done
            ]
        );
    }

    #[test]
    fn tools_wire_format_and_tool_messages() {
        let tools = vec![ToolSpec {
            name: "srv__ping".into(),
            description: "ping".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        let wire = tools_to_wire(&tools);
        assert_eq!(wire[0]["type"], "function");
        assert_eq!(wire[0]["function"]["name"], "srv__ping");

        let msgs = vec![
            ChatMessage::AssistantToolCalls {
                text: "调用".into(),
                calls: vec![ToolCall {
                    id: "call_0".into(),
                    name: "srv__ping".into(),
                    arguments: "{\"n\":1}".into(),
                }],
            },
            ChatMessage::ToolResult(crate::ToolResult {
                call_id: "call_0".into(),
                name: "srv__ping".into(),
                content: "pong".into(),
                is_error: false,
            }),
        ];
        let wire = OllamaProvider::to_wire(&msgs);
        assert_eq!(wire[0]["tool_calls"][0]["function"]["arguments"]["n"], 1);
        assert_eq!(wire[1]["role"], "tool");
        assert_eq!(wire[1]["tool_name"], "srv__ping");
    }
}
