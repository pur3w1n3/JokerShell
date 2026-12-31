//! Anthropic (Claude) 供应商：Messages API + SSE 流式。
//!
//! 与 OpenAI 兼容协议不同，Anthropic 把 system 提示放在顶层 `system` 字段，
//! 并用 `event: content_block_delta` / `delta.text` 传递增量文本。
//! 网络调用带连接/总超时与 SSE 空闲超时，错误统一返回 `DomainError`。

use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use jsh_core::{DomainError, Result};
use serde::{Deserialize, Serialize};

use crate::tools::ToolCallAssembler;
use crate::{ChatMessage, ChatRequest, LlmProvider, StreamEvent, ToolSpec};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Anthropic 供应商配置（同时兼容前端 camelCase 与旧配置 snake_case）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AnthropicConfig {
    #[serde(alias = "base_url")]
    pub base_url: String,
    #[serde(alias = "api_key")]
    pub api_key: String,
    pub model: String,
    /// 本次响应允许生成的最大 token 数（Anthropic 必填）。
    #[serde(alias = "max_tokens")]
    pub max_tokens: u32,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.anthropic.com/v1".into(),
            api_key: String::new(),
            model: "claude-3-5-sonnet-latest".into(),
            max_tokens: 4096,
        }
    }
}

/// 按字符安全截断，避免 `&str[..byte_len]` 在多字节字符中间 panic。
fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 单条 SSE 事件缓冲上限，防止服务端持续发送无空行分隔的数据耗尽内存。
const MAX_SSE_BUFFER: usize = 1024 * 1024;

/// 只在收到完整空行分隔的 SSE 块后才做 UTF-8 解码，避免跨 chunk 切断多字节字符。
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
                "Anthropic SSE 流式缓冲超过上限（服务端未发送事件空行分隔）",
            ));
        }
        self.raw.extend_from_slice(bytes);
        Ok(())
    }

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

/// 记录 Done，避免重复追加。
fn mark_done(events: &mut Vec<StreamEvent>) {
    if !events.iter().any(|e| matches!(e, StreamEvent::Done)) {
        events.push(StreamEvent::Done);
    }
}

/// 解析一个 SSE 块。返回 `true` 表示遇到错误帧，应停止读取。
///
/// 工具调用是 `content_block_start`（tool_use）+ 若干
/// `input_json_delta`（partial_json）+ `content_block_stop`，
/// 在 stop 时按块顺序产出完整调用。
fn events_from_block(
    block: &str,
    events: &mut Vec<StreamEvent>,
    assembler: &mut ToolCallAssembler,
) -> bool {
    let mut event_name = "";
    for line in block.lines() {
        if let Some(name) = line.strip_prefix("event:") {
            event_name = name.trim();
            continue;
        }
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            mark_done(events);
            continue;
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };

        // 错误可能以 {"error":{...}} 或 event: error 两种形式出现。
        if let Some(err) = json.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .or_else(|| err.as_str())
                .unwrap_or("Anthropic 流式响应返回错误");
            events.push(StreamEvent::Error(msg.to_string()));
            return true;
        }

        // event 行优先，缺失时退回 JSON 的 type 字段。
        let kind = json["type"].as_str().unwrap_or(event_name);
        let index = json["index"].as_u64().unwrap_or(0) as usize;
        match kind {
            "content_block_start" => {
                let cb = &json["content_block"];
                if cb["type"].as_str() == Some("tool_use") {
                    // 流式下 input 通常为空对象，真正参数在 input_json_delta 里。
                    let input = &cb["input"];
                    let initial =
                        if input.is_object() && input.as_object().is_some_and(|o| !o.is_empty()) {
                            Some(input.to_string())
                        } else {
                            None
                        };
                    if let Err(e) = assembler.push(
                        index,
                        cb["id"].as_str(),
                        cb["name"].as_str(),
                        initial.as_deref(),
                        events.len(),
                    ) {
                        events.push(StreamEvent::Error(format!("工具调用数据无效: {e}")));
                        return true;
                    }
                }
            }
            "content_block_delta" => {
                let dtype = json["delta"]["type"].as_str();
                if dtype == Some("thinking_delta") {
                    if let Some(thinking) = json["delta"]["thinking"].as_str() {
                        if !thinking.is_empty() {
                            events.push(StreamEvent::Thinking(thinking.to_string()));
                        }
                    }
                } else if let Some(text) = json["delta"]["text"].as_str() {
                    if !text.is_empty() {
                        events.push(StreamEvent::Token(text.to_string()));
                    }
                } else if dtype == Some("input_json_delta") {
                    if let Some(partial) = json["delta"]["partial_json"].as_str() {
                        if let Err(e) =
                            assembler.push(index, None, None, Some(partial), events.len())
                        {
                            events.push(StreamEvent::Error(format!("工具调用数据无效: {e}")));
                            return true;
                        }
                    }
                }
            }
            "content_block_stop" => {
                if let Some(call) = assembler.take(index) {
                    events.push(StreamEvent::ToolCall(call));
                }
            }
            "message_stop" => mark_done(events),
            "error" => {
                let msg = json["error"]["message"]
                    .as_str()
                    .unwrap_or("Anthropic 流式响应返回错误");
                events.push(StreamEvent::Error(msg.to_string()));
                return true;
            }
            _ => {}
        }
    }
    false
}

/// 解析非流式 Anthropic Messages JSON 响应（部分网关忽略 `stream:true`）。
fn events_from_json_response(body: &str) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
        events.push(StreamEvent::Error(
            "Anthropic 返回了非流式响应，但内容不是合法 JSON".into(),
        ));
        return events;
    };
    if let Some(err) = json.get("error") {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .or_else(|| err.as_str())
            .unwrap_or("Anthropic 返回错误");
        events.push(StreamEvent::Error(msg.to_string()));
        return events;
    }
    let Some(blocks) = json.get("content").and_then(|c| c.as_array()) else {
        events.push(StreamEvent::Error(
            "Anthropic 返回的 JSON 响应缺少 content".into(),
        ));
        return events;
    };
    let mut assembler = ToolCallAssembler::default();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                if let Some(text) = block["text"].as_str() {
                    if !text.is_empty() {
                        events.push(StreamEvent::Token(text.to_string()));
                    }
                }
            }
            Some("thinking") => {
                if let Some(thinking) = block["thinking"].as_str() {
                    if !thinking.is_empty() {
                        events.push(StreamEvent::Thinking(thinking.to_string()));
                    }
                }
            }
            Some("tool_use") => {
                let input = &block["input"];
                let args = if input.is_object() && input.as_object().is_some_and(|o| !o.is_empty())
                {
                    input.to_string()
                } else if let Some(s) = input.as_str() {
                    s.to_string()
                } else {
                    "{}".to_string()
                };
                if let Err(e) = assembler.push_complete(
                    block["id"].as_str(),
                    block["name"].as_str(),
                    Some(&args),
                    events.len(),
                ) {
                    events.push(StreamEvent::Error(format!("工具调用数据无效: {e}")));
                    return events;
                }
            }
            _ => {}
        }
    }
    for (_, call) in assembler.finish() {
        events.push(StreamEvent::ToolCall(call));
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

/// Anthropic 工具声明：`{"name","description","input_schema"}`。
/// 最后一个工具附加 `cache_control: ephemeral` 以命中 Anthropic Prompt Caching。
fn tools_to_wire(tools: &[ToolSpec]) -> serde_json::Value {
    let last_idx = tools.len().saturating_sub(1);
    serde_json::Value::Array(
        tools
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut obj = serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                });
                if i == last_idx {
                    obj["cache_control"] = serde_json::json!({"type": "ephemeral"});
                }
                obj
            })
            .collect(),
    )
}

/// Anthropic Messages API 流式供应商。
pub struct AnthropicProvider {
    config: AnthropicConfig,
    client: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(config: AnthropicConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(600))
            // 不跟随重定向：避免 x-api-key 被转发到其它源。
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| DomainError::protocol("ai", format!("创建 HTTP 客户端失败: {e}")))?;
        Ok(Self { config, client })
    }

    /// Anthropic 把 system 消息抽到顶层，其余映射为 role/content。
    /// 工具调用/结果按 Messages API 的 content block 协议编码；
    /// 连续的 tool_result 合并进同一个 user 消息。
    fn to_wire(messages: &[ChatMessage]) -> (Option<String>, Vec<serde_json::Value>) {
        let mut systems = Vec::new();
        let mut wire: Vec<serde_json::Value> = Vec::new();
        for m in messages {
            match m {
                ChatMessage::System(s) => systems.push(s.clone()),
                ChatMessage::User(s) => {
                    wire.push(serde_json::json!({"role": "user", "content": s}))
                }
                ChatMessage::UserWithImages { text, images } => {
                    let mut content = Vec::with_capacity(images.len() + 1);
                    for img in images {
                        content.push(serde_json::json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": img.mime_type,
                                "data": img.base64,
                            }
                        }));
                    }
                    if !text.is_empty() {
                        content.push(serde_json::json!({"type": "text", "text": text}));
                    }
                    wire.push(serde_json::json!({"role": "user", "content": content}));
                }
                ChatMessage::Assistant(s) => {
                    wire.push(serde_json::json!({"role": "assistant", "content": s}));
                }
                ChatMessage::AssistantToolCalls { text, calls } => {
                    let mut content = Vec::new();
                    if !text.is_empty() {
                        content.push(serde_json::json!({"type": "text", "text": text}));
                    }
                    for c in calls {
                        // Anthropic 要求 tool_use.input 是对象：非法 JSON 时退回空对象，
                        // 原始参数仍保留在工具结果/UI 中，模型可从错误信息重试。
                        let input = serde_json::from_str::<serde_json::Value>(&c.arguments)
                            .ok()
                            .filter(serde_json::Value::is_object)
                            .unwrap_or_else(|| serde_json::json!({}));
                        content.push(serde_json::json!({
                            "type": "tool_use",
                            "id": c.id,
                            "name": c.name,
                            "input": input,
                        }));
                    }
                    wire.push(serde_json::json!({"role": "assistant", "content": content}));
                }
                ChatMessage::ToolResult(r) => {
                    let block = serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": r.call_id,
                        "content": r.content,
                        "is_error": r.is_error,
                    });
                    if let Some(last) = wire.last_mut() {
                        if last["role"] == "user" {
                            if let Some(arr) = last["content"].as_array_mut() {
                                arr.push(block);
                                continue;
                            }
                        }
                    }
                    wire.push(serde_json::json!({"role": "user", "content": [block]}));
                }
            }
        }
        let system = if systems.is_empty() {
            None
        } else {
            Some(systems.join("\n"))
        };
        (system, wire)
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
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
        let url = format!("{}/messages", self.config.base_url.trim_end_matches('/'));
        let (system, wire) = Self::to_wire(&request.messages);
        let mut max_tokens = self.config.max_tokens;
        let thinking_budget = request.thinking_effort.anthropic_budget();
        if let Some(budget) = thinking_budget {
            // Anthropic 要求开启 extended thinking 时 max_tokens > budget_tokens。
            if max_tokens <= budget {
                max_tokens = budget + 2048;
            }
        }
        let mut body = serde_json::json!({
            "model": self.config.model,
            "max_tokens": max_tokens,
            "messages": wire,
            "stream": true,
        });
        if let Some(budget) = thinking_budget {
            body["thinking"] = serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget,
            });
        }
        if let Some(system) = system {
            body["system"] = serde_json::json!([{
                "type": "text",
                "text": system,
                "cache_control": { "type": "ephemeral" }
            }]);
        }
        if !request.tools.is_empty() {
            body["tools"] = tools_to_wire(&request.tools);
            body["tool_choice"] = serde_json::json!({"type": "auto"});
        }

        let has_auth = !self.config.api_key.trim().is_empty();
        let api_key = self.config.api_key.clone();
        let response = crate::send_with_safe_redirects(
            &self.client,
            &url,
            has_auth,
            "请求 Anthropic 失败",
            |client, url| {
                client
                    .post(url)
                    .json(&body)
                    .header("x-api-key", &api_key)
                    .header("anthropic-version", ANTHROPIC_VERSION)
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
                format!(
                    "Anthropic 返回错误 {status}: {}",
                    truncate_chars(&text, 200)
                ),
            ));
        }
        if response
            .content_length()
            .is_some_and(|n| n > crate::MAX_AI_STREAM_BYTES as u64)
        {
            return Err(DomainError::protocol(
                "ai",
                "Anthropic 流式响应超过大小上限",
            ));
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
        loop {
            // 空闲保护：服务端长时间不推送数据时不能无限挂起调用方。
            let chunk = match tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await {
                Ok(Some(chunk)) => chunk
                    .map_err(|e| DomainError::network("ai", format!("读取流失败: {e}"), true))?,
                Ok(None) => break,
                Err(_) => {
                    return Err(DomainError::network(
                        "ai",
                        "Anthropic 流式响应超时（空闲无数据）",
                        true,
                    ))
                }
            };
            total_bytes = total_bytes.saturating_add(chunk.len());
            if total_bytes > crate::MAX_AI_STREAM_BYTES {
                return Err(DomainError::protocol(
                    "ai",
                    "Anthropic 流式响应超过大小上限",
                ));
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
    fn default_config() {
        let cfg = AnthropicConfig::default();
        assert_eq!(cfg.base_url, "https://api.anthropic.com/v1");
        assert_eq!(cfg.model, "claude-3-5-sonnet-latest");
        assert!(cfg.max_tokens > 0);
        assert!(AnthropicProvider::new(cfg).is_ok());
    }

    #[test]
    fn to_wire_extracts_system() {
        let msgs = vec![
            ChatMessage::System("sys".into()),
            ChatMessage::User("hi".into()),
            ChatMessage::Assistant("yo".into()),
        ];
        let (system, wire) = AnthropicProvider::to_wire(&msgs);
        assert_eq!(system.as_deref(), Some("sys"));
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0]["role"], "user");
        assert_eq!(wire[1]["role"], "assistant");
    }

    #[test]
    fn parses_content_block_delta_and_message_stop() {
        let mut events = Vec::new();
        let stopped = events_from_block(
            "event: content_block_delta\n\
             data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"你\"}}\n\n",
            &mut events,
            &mut ToolCallAssembler::default(),
        );
        assert!(!stopped);
        let mut events2 = events.clone();
        events_from_block(
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            &mut events2,
            &mut ToolCallAssembler::default(),
        );
        assert_eq!(
            events2,
            vec![StreamEvent::Token("你".into()), StreamEvent::Done]
        );
    }

    #[test]
    fn handles_done_and_error_events() {
        let mut events = Vec::new();
        assert!(!events_from_block(
            "data: [DONE]\n\n",
            &mut events,
            &mut ToolCallAssembler::default()
        ));
        assert_eq!(events, vec![StreamEvent::Done]);

        let mut err_events = Vec::new();
        let stopped = events_from_block(
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"overloaded\"}}\n\n",
            &mut err_events,
            &mut ToolCallAssembler::default(),
        );
        assert!(stopped);
        assert_eq!(err_events, vec![StreamEvent::Error("overloaded".into())]);
    }

    #[test]
    fn decoder_preserves_utf8_split_across_chunks() {
        let full = "event: content_block_delta\ndata: {\"delta\":{\"text\":\"中文\"}}\n\n";
        let bytes = full.as_bytes();
        let zh_start = bytes
            .windows("中".len())
            .position(|w| w == "中".as_bytes())
            .unwrap();
        let mut decoder = SseDecoder::default();
        decoder.push(&bytes[..zh_start + 1]).unwrap();
        assert!(decoder.next_block().is_none());
        decoder.push(&bytes[zh_start + 1..]).unwrap();
        let block = decoder.next_block().unwrap();
        let mut events = Vec::new();
        events_from_block(&block, &mut events, &mut ToolCallAssembler::default());
        assert_eq!(events, vec![StreamEvent::Token("中文".to_string())]);
    }

    #[test]
    fn decoder_rejects_overlong_unterminated_buffer() {
        let mut decoder = SseDecoder::default();
        let chunk = vec![b'y'; 64 * 1024];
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

    /// 解析一串 SSE 块（保持块顺序，工具调用在 content_block_stop 时产出）。
    fn parse_blocks(blocks: &[&str]) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let mut assembler = ToolCallAssembler::default();
        for block in blocks {
            events_from_block(block, &mut events, &mut assembler);
        }
        events
    }

    #[test]
    fn tool_use_block_with_input_json_delta_fragments() {
        let events = parse_blocks(&[
            "event: content_block_start\n\
             data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n\
             data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"我来读取\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n\
             data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"srv__read_file\",\"input\":{}}}\n\n",
            "event: content_block_delta\n\
             data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
            "event: content_block_delta\n\
             data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.txt\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        ]);
        assert_eq!(
            events,
            vec![
                StreamEvent::Token("我来读取".into()),
                StreamEvent::ToolCall(ToolCall {
                    id: "toolu_1".into(),
                    name: "srv__read_file".into(),
                    arguments: "{\"path\":\"a.txt\"}".into(),
                }),
            ]
        );
    }

    #[test]
    fn multiple_tool_blocks_and_empty_input() {
        let events = parse_blocks(&[
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"a\",\"input\":{}}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"b\",\"input\":{}}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        ]);
        assert_eq!(events.len(), 2);
        match (&events[0], &events[1]) {
            (StreamEvent::ToolCall(a), StreamEvent::ToolCall(b)) => {
                assert_eq!(a.arguments, "{}", "空 input 归一为 {{}}");
                assert_eq!(b.arguments, "{\"x\":", "非法/未完成 JSON 原样保留");
            }
            _ => panic!("应为两个工具调用: {events:?}"),
        }
    }

    #[test]
    fn tools_wire_format_matches_anthropic() {
        let tools = vec![ToolSpec {
            name: "srv__stat".into(),
            description: "查看属性".into(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
        }];
        let wire = tools_to_wire(&tools);
        assert_eq!(wire[0]["name"], "srv__stat");
        assert_eq!(wire[0]["input_schema"]["type"], "object");
    }

    fn test_provider(base_url: &str, api_key: &str) -> AnthropicProvider {
        AnthropicProvider::new(AnthropicConfig {
            base_url: base_url.to_string(),
            api_key: api_key.to_string(),
            model: "claude-test".into(),
            max_tokens: 256,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn follows_same_origin_redirect_and_rejects_cross_origin_with_key() {
        let seen_key = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_handler = seen_key.clone();
        let server = MockServer::start(move |req: MockRequest| {
            seen_handler
                .lock()
                .unwrap()
                .push(req.headers.get("x-api-key").cloned().unwrap_or_default());
            if req.path == "/v1/messages" {
                MockResponse::redirect(302, "/v2/messages")
            } else {
                MockResponse::json(
                    200,
                    r#"{"type":"message","role":"assistant","content":[{"type":"text","text":"ok"}]}"#,
                )
            }
        })
        .await;
        let provider = test_provider(&format!("{}/v1", server.base_url), "anthropic-secret");
        let events = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User("hi".into())]))
            .await
            .unwrap();
        assert_eq!(events, vec![StreamEvent::Token("ok".into()), StreamEvent::Done]);
        let seen = seen_key.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], "anthropic-secret");

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_handler = hits.clone();
        let target = MockServer::start(move |_req: MockRequest| {
            hits_handler.fetch_add(1, Ordering::SeqCst);
            MockResponse::json(200, r#"{"content":[{"type":"text","text":"leak"}]}"#)
        })
        .await;
        let target_url = format!("{}/v1/messages", target.base_url);
        let source = MockServer::start(move |_req: MockRequest| {
            MockResponse::redirect(307, &target_url)
        })
        .await;
        let provider = test_provider(&format!("{}/v1", source.base_url), "anthropic-secret");
        let err = provider
            .chat_stream(&ChatRequest::text(vec![ChatMessage::User("hi".into())]))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("不同源"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn parses_normal_json_message_and_error_when_stream_ignored() {
        let server = MockServer::start(|req: MockRequest| {
            if req.body.contains("error-test") {
                MockResponse::json(
                    200,
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#,
                )
            } else {
                MockResponse::json(
                    200,
                    r#"{"type":"message","role":"assistant","content":[{"type":"thinking","thinking":"think"},{"type":"text","text":"hello"},{"type":"tool_use","id":"toolu_1","name":"srv__stat","input":{"path":"a"}}]}"#,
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
                StreamEvent::Thinking("think".into()),
                StreamEvent::Token("hello".into()),
                StreamEvent::ToolCall(ToolCall {
                    id: "toolu_1".into(),
                    name: "srv__stat".into(),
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
        assert_eq!(err_events, vec![StreamEvent::Error("overloaded".into())]);
    }

    #[test]
    fn tool_use_and_results_roundtrip_in_wire() {
        let msgs = vec![
            ChatMessage::AssistantToolCalls {
                text: "查一下".into(),
                calls: vec![
                    ToolCall {
                        id: "t1".into(),
                        name: "srv__a".into(),
                        arguments: "{\"p\":1}".into(),
                    },
                    ToolCall {
                        id: "t2".into(),
                        name: "srv__b".into(),
                        arguments: "not-json".into(),
                    },
                ],
            },
            ChatMessage::ToolResult(crate::ToolResult {
                call_id: "t1".into(),
                name: "srv__a".into(),
                content: "ok".into(),
                is_error: false,
            }),
            ChatMessage::ToolResult(crate::ToolResult {
                call_id: "t2".into(),
                name: "srv__b".into(),
                content: "boom".into(),
                is_error: true,
            }),
        ];
        let (_, wire) = AnthropicProvider::to_wire(&msgs);
        assert_eq!(wire.len(), 2, "连续 tool_result 合并进同一个 user 消息");
        let blocks = wire[0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["input"]["p"], 1);
        assert_eq!(
            blocks[2]["input"],
            serde_json::json!({}),
            "非法参数退回空对象"
        );
        let results = wire[1]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["type"], "tool_result");
        assert_eq!(results[0]["tool_use_id"], "t1");
        assert_eq!(results[1]["is_error"], true);
    }
}
