//! 工具名命名空间、参数摘要与流式工具调用分片拼接的公共助手。
//!
//! 不同 MCP 服务器可能提供同名工具，直接暴露给模型会产生歧义：
//! 统一命名为 `server__tool` 并保留稳定反解表。名称受 Anthropic 的
//! 64 字符 / `[A-Za-z0-9_-]` 限制，超长时截断并附加来源哈希。

use std::collections::HashMap;

use crate::ToolCall;

/// 服务器与工具名之间的分隔符。
pub const TOOL_NAME_SEPARATOR: &str = "__";

/// 供应商对工具名的最大长度限制（Anthropic 为 64）。
pub const MAX_TOOL_NAME_LEN: usize = 64;

/// 按字符安全截断（多字节字符不会 panic）。
pub fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// FNV-1a 32 位哈希：只用于生成稳定的短后缀，不作为安全哈希。
fn fnv1a(data: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in data.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// 把任意名称清洗为供应商可接受的字符集（字母/数字/下划线/连字符）。
fn sanitize_part(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "tool".into()
    } else {
        cleaned
    }
}

/// `server__tool` 公开名 ↔ 来源的稳定映射。
///
/// 注册顺序不影响结果：同名冲突按已占用名称追加 `_2`、`_3`…
/// （调用方应按 (server, tool) 排序后注册，保证跨进程稳定）。
#[derive(Debug, Default)]
pub struct ToolNameMap {
    public_to_origin: HashMap<String, (String, String)>,
    origin_to_public: HashMap<(String, String), String>,
}

impl ToolNameMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// 为 (server, tool) 分配公开名；重复注册返回同一名称。
    pub fn register(&mut self, server: &str, tool: &str) -> String {
        let origin = (server.to_string(), tool.to_string());
        if let Some(existing) = self.origin_to_public.get(&origin) {
            return existing.clone();
        }
        let base = format!(
            "{}{TOOL_NAME_SEPARATOR}{}",
            sanitize_part(server),
            sanitize_part(tool)
        );
        let mut candidate = if base.chars().count() > MAX_TOOL_NAME_LEN {
            // 保留前缀 + 来源哈希，既稳定又可读。
            let suffix = format!("_{:08x}", fnv1a(&format!("{server}\u{0}{tool}")));
            let keep = MAX_TOOL_NAME_LEN - suffix.chars().count();
            format!("{}{}", truncate_chars(&base, keep), suffix)
        } else {
            base
        };
        let mut n = 2usize;
        while self.public_to_origin.contains_key(&candidate) {
            let suffix = format!("_{n}");
            let keep = MAX_TOOL_NAME_LEN - suffix.chars().count();
            candidate = format!("{}{}", truncate_chars(&candidate, keep), suffix);
            n += 1;
        }
        self.public_to_origin
            .insert(candidate.clone(), origin.clone());
        self.origin_to_public.insert(origin, candidate.clone());
        candidate
    }

    /// 公开名 → (server, tool)。
    pub fn resolve(&self, public: &str) -> Option<(&str, &str)> {
        self.public_to_origin
            .get(public)
            .map(|(s, t)| (s.as_str(), t.as_str()))
    }

    pub fn public_name(&self, server: &str, tool: &str) -> Option<&str> {
        self.origin_to_public
            .get(&(server.to_string(), tool.to_string()))
            .map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.public_to_origin.len()
    }

    pub fn is_empty(&self) -> bool {
        self.public_to_origin.is_empty()
    }
}

/// 参数键是否属于敏感类别（只用于摘要展示，命中即把值替换为 `***`）。
pub fn is_sensitive_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "secret",
        "token",
        "api_key",
        "apikey",
        "private_key",
        "privatekey",
        "credential",
        "authorization",
        "cookie",
        "密码",
        "口令",
        "私钥",
        "凭证",
    ]
    .iter()
    .any(|needle| k.contains(needle))
}

/// 递归脱敏：对象里敏感键的值替换为 `***`，数组逐项处理，其它值原样返回。
fn redact_sensitive_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, v) in map {
                if is_sensitive_key(key) {
                    out.insert(key.clone(), serde_json::Value::String("***".into()));
                } else {
                    out.insert(key.clone(), redact_sensitive_value(v));
                }
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(redact_sensitive_value).collect())
        }
        other => other.clone(),
    }
}

/// 参数摘要：脱敏敏感键、压缩长值并截断。
///
/// 这是给 UI 卡片与审计的**摘要**，绝不是完整参数；
/// 不含文件内容（值只保留短前缀）。
pub fn summarize_args(args: &str, max: usize) -> String {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return "{}".into();
    }
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(trimmed)
    else {
        // 非法 JSON：按既有脱敏规则处理整行再截断。
        return truncate_chars(&crate::redact(trimmed), max);
    };
    let mut out = serde_json::Map::new();
    for (key, value) in map {
        // 递归脱敏：嵌套对象里的 Authorization / password 等同样不能出现在卡片上。
        let value = redact_sensitive_value(&value);
        if is_sensitive_key(&key) {
            out.insert(key, serde_json::Value::String("***".into()));
            continue;
        }
        let short = match &value {
            serde_json::Value::String(s) if s.chars().count() > 120 => {
                serde_json::Value::String(format!("{}…", truncate_chars(s, 120)))
            }
            other => {
                let text = other.to_string();
                if text.chars().count() > 200 {
                    serde_json::Value::String(format!("{}…", truncate_chars(&text, 200)))
                } else {
                    other.clone()
                }
            }
        };
        out.insert(key, short);
    }
    truncate_chars(&serde_json::Value::Object(out).to_string(), max)
}

/// 流式工具调用分片拼接器。
///
/// OpenAI 的 `tool_calls` 以 `index` 分片到达；Anthropic 的 `tool_use` 以
/// content block 为单位；Ollama 一次给出完整对象。统一在这里累积，
/// 记录首次出现时已产生的事件数，最终按该位置插回事件序列以保持文本/工具顺序。
#[derive(Debug, Default)]
pub(crate) struct ToolCallAssembler {
    order: Vec<usize>,
    partial: HashMap<usize, PartialCall>,
    start: HashMap<usize, usize>,
    /// [`ToolCallAssembler::push_complete`] 的下一个唯一 index。
    next_index: usize,
}

#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCallAssembler {
    /// 追加一个分片。`at` = 该分片到达时已产生的事件数（用于排序）。
    pub fn push(
        &mut self,
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
        at: usize,
    ) {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.partial.entry(index) {
            entry.insert(PartialCall::default());
            self.order.push(index);
            self.start.insert(index, at);
        }
        let call = self.partial.get_mut(&index).expect("刚插入的分片");
        if let Some(id) = id {
            if !id.is_empty() {
                call.id = id.to_string();
            }
        }
        if let Some(name) = name {
            call.name.push_str(name);
        }
        if let Some(args) = arguments {
            call.arguments.push_str(args);
        }
    }

    /// 追加一个完整调用（供应商一条消息直接给出整个 tool_call，如 Ollama）。
    ///
    /// 每次分配新的唯一 index：若按「本行数组下标」登记，多行 tool_calls
    /// 会复用 index 0，把两个不同调用拼成一个（name/arguments 串台）。
    pub fn push_complete(
        &mut self,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
        at: usize,
    ) {
        let index = self.next_index;
        self.next_index += 1;
        self.push(index, id, name, arguments, at);
    }

    /// 收尾某个 index（Anthropic content_block_stop 用），返回完整调用。
    pub fn take(&mut self, index: usize) -> Option<ToolCall> {
        let partial = self.partial.remove(&index)?;
        self.order.retain(|i| *i != index);
        self.start.remove(&index);
        Some(finish_call(index, partial))
    }

    /// 结束流：返回 (插入位置, 完整调用)，按首次出现顺序排列。
    pub fn finish(self) -> Vec<(usize, ToolCall)> {
        let mut out: Vec<(usize, ToolCall)> = self
            .order
            .into_iter()
            .filter_map(|index| {
                let at = *self.start.get(&index)?;
                let partial = self.partial.get(&index)?;
                // partial 只读借用无法 move，重新构造完整调用。
                Some((
                    at,
                    finish_call(
                        index,
                        PartialCall {
                            id: partial.id.clone(),
                            name: partial.name.clone(),
                            arguments: partial.arguments.clone(),
                        },
                    ),
                ))
            })
            .collect();
        out.sort_by_key(|(at, _)| *at);
        out
    }
}

/// 归一化：空 id 生成稳定占位名；空参数视为 `{}`（保留非法 JSON 原样）。
fn finish_call(index: usize, partial: PartialCall) -> ToolCall {
    ToolCall {
        id: if partial.id.is_empty() {
            format!("call_{index}")
        } else {
            partial.id
        },
        name: partial.name,
        arguments: if partial.arguments.trim().is_empty() {
            "{}".into()
        } else {
            partial.arguments
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_namespaced_and_resolvable() {
        let mut map = ToolNameMap::new();
        let a = map.register("server-a", "read_file");
        let b = map.register("server-b", "read_file");
        assert_eq!(a, "server-a__read_file");
        assert_eq!(b, "server-b__read_file");
        assert_ne!(a, b);
        assert_eq!(map.resolve(&a), Some(("server-a", "read_file")));
        assert_eq!(map.resolve(&b), Some(("server-b", "read_file")));
        assert_eq!(map.public_name("server-a", "read_file"), Some(a.as_str()));
        // 重复注册返回同一名称。
        assert_eq!(map.register("server-a", "read_file"), a);
    }

    #[test]
    fn tool_names_are_sanitized_and_bounded() {
        let mut map = ToolNameMap::new();
        let name = map.register("srv with space", "tool/名");
        assert!(name.chars().count() <= MAX_TOOL_NAME_LEN);
        assert!(name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        assert_eq!(map.resolve(&name), Some(("srv with space", "tool/名")));

        // 超长名称被截断但仍可反解，且不同来源不会冲突。
        let long = "x".repeat(80);
        let n1 = map.register(&long, "t1");
        let n2 = map.register(&long, "t2");
        assert!(n1.chars().count() <= MAX_TOOL_NAME_LEN);
        assert!(n2.chars().count() <= MAX_TOOL_NAME_LEN);
        assert_ne!(n1, n2);
        assert_eq!(map.resolve(&n1), Some((long.as_str(), "t1")));
        assert_eq!(map.resolve(&n2), Some((long.as_str(), "t2")));
    }

    #[test]
    fn summarize_args_redacts_sensitive_keys() {
        let s = summarize_args(r#"{"password":"hunter2","cmd":"ls -la"}"#, 300);
        assert!(s.contains("\"password\":\"***\""), "{s}");
        assert!(!s.contains("hunter2"), "{s}");
        assert!(s.contains("ls -la"), "{s}");

        let s = summarize_args(r#"{"apiToken":"sk-abc","note":"ok"}"#, 300);
        assert!(!s.contains("sk-abc"), "{s}");
        // 嵌套对象 / 数组里的敏感键同样必须脱敏。
        let nested = summarize_args(
            r#"{"headers":{"Authorization":"Bearer xyz"},"items":[{"password":"hunter2"}]}"#,
            300,
        );
        assert!(!nested.contains("xyz"), "{nested}");
        assert!(!nested.contains("hunter2"), "{nested}");
        assert!(nested.contains("***"), "{nested}");
        assert!(!s.contains("sk-abc"), "{s}");
    }

    #[test]
    fn summarize_args_truncates_and_handles_invalid_json() {
        let s = summarize_args(&format!(r#"{{"cmd":"{}"}}"#, "a".repeat(500)), 80);
        assert!(s.chars().count() <= 80);
        let invalid = summarize_args("not json password=hunter2", 200);
        assert!(!invalid.contains("hunter2"));
    }

    #[test]
    fn assembler_joins_fragments_and_keeps_positions() {
        let mut asm = ToolCallAssembler::default();
        asm.push(0, Some("call_a"), Some("read_"), Some("{\"a\""), 1);
        asm.push(0, None, Some("file"), Some(":1}"), 1);
        asm.push(1, Some("call_b"), Some("write"), None, 3);
        let done = asm.finish();
        assert_eq!(done.len(), 2);
        assert_eq!(done[0].0, 1);
        assert_eq!(
            done[0].1,
            ToolCall {
                id: "call_a".into(),
                name: "read_file".into(),
                arguments: "{\"a\":1}".into()
            }
        );
        assert_eq!(done[1].0, 3);
        assert_eq!(done[1].1.arguments, "{}", "空参数归一为 {{}}");
    }

    #[test]
    fn push_complete_never_reuses_an_index_across_lines() {
        // Ollama 每行 NDJSON 的数组下标都从 0 开始：必须分配唯一 index。
        let mut asm = ToolCallAssembler::default();
        asm.push_complete(Some("a"), Some("read_file"), Some("{\"p\":1}"), 0);
        asm.push_complete(Some("b"), Some("write_file"), Some("{\"p\":2}"), 1);
        let done = asm.finish();
        assert_eq!(done.len(), 2, "两个调用不能被拼成一个: {done:?}");
        assert_eq!(done[0].1.name, "read_file");
        assert_eq!(done[1].1.name, "write_file");
        assert_eq!(done[1].1.arguments, "{\"p\":2}");
    }

    #[test]
    fn assembler_take_is_used_for_block_based_streams() {
        let mut asm = ToolCallAssembler::default();
        asm.push(2, Some("t1"), Some("foo"), Some("{}"), 0);
        assert_eq!(asm.take(2).map(|c| c.name), Some("foo".into()));
        assert!(asm.take(2).is_none());
    }
}
