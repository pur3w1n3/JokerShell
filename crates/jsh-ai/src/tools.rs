//! 工具名命名空间、参数摘要与流式工具调用分片拼接的公共助手。
//!
//! 不同 MCP 服务器可能提供同名工具，直接暴露给模型会产生歧义：
//! 统一命名为 `server__tool` 并保留稳定反解表。名称受 Anthropic 的
//! 64 字符 / `[A-Za-z0-9_-]` 限制，超长时截断并附加来源哈希。

use std::collections::HashMap;

use jsh_core::{DomainError, Result};

use crate::ToolCall;

/// 服务器与工具名之间的分隔符。
pub const TOOL_NAME_SEPARATOR: &str = "__";

/// 传给确认卡片/UI 的参数字符上限（远高于旧 400，足够展示完整危险命令）。
pub const MAX_SUMMARY_ARGS_CHARS: usize = 16 * 1024;

/// 工具调用流式拼接上限：不同 index 数量。
pub const MAX_TOOL_CALLS: usize = 64;
/// 单个工具调用参数字节上限（同时计入所有调用的总参数上限）。
pub const MAX_TOOL_CALL_ARG_BYTES: usize = 1024 * 1024;
/// 单轮所有工具调用参数字节总上限。
pub const MAX_TOOL_CALL_TOTAL_BYTES: usize = 1024 * 1024;
/// 单个工具名/调用 id 字节上限。
const MAX_TOOL_CALL_NAME_BYTES: usize = 1024;
const MAX_TOOL_CALL_ID_BYTES: usize = 256;

/// 纯 Rust SHA-256（jsh-ai 不引入额外哈希依赖），用于参数摘要绑定。
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let o = i * 4;
            *word = u32::from_be_bytes([chunk[o], chunk[o + 1], chunk[o + 2], chunk[o + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for v in h {
        for b in v.to_be_bytes() {
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
    out
}

/// 完整参数（原始字符串）的稳定 SHA-256 摘要，用于确认卡片绑定。
pub fn args_digest(args: &str) -> String {
    sha256_hex(args.as_bytes())
}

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

/// 按分隔符/驼峰拆分参数键为小写词。
fn key_words(key: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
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

/// 参数键是否属于真实凭证类别（只用于摘要展示，命中即把值替换为 `***`）。
///
/// 仅匹配完整凭证键名/明确复合词，避免把 `maxTokens`、`key`、`sortKey`、
/// `file_hash`、`pin`、`tokenizer` 等普通参数误判为敏感而隐藏。
pub fn is_sensitive_key(key: &str) -> bool {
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
        "passphrase",
        "pwd",
        "pass",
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

fn summarize_with_digest(body: &str, original_chars: usize, digest: &str, max: usize) -> String {
    let hash_tag = format!(" [sha256:{digest}]");
    let tag_len = hash_tag.chars().count();
    let body_limit = if max > tag_len + 32 {
        max - tag_len
    } else {
        max
    };
    if body.chars().count() > body_limit {
        let marker = format!("…[已截断，完整参数 {original_chars} 字符]");
        let keep = body_limit.saturating_sub(marker.chars().count());
        format!("{}{marker}{hash_tag}", truncate_chars(body, keep))
    } else {
        format!("{body}{hash_tag}")
    }
}

/// 参数摘要：脱敏敏感键、保留完整短值（不再悄悄截断到 120 字符），
/// 总长度按 `max` 限制并在截断时给出明确标记；始终附带完整原始参数的
/// SHA-256 摘要，供确认卡片与执行前一致性校验绑定。
pub fn summarize_args(args: &str, max: usize) -> String {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return "{}".into();
    }
    let digest = args_digest(args);
    let original_chars = args.chars().count();
    let body = match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Object(map)) => {
            let mut out = serde_json::Map::new();
            for (key, value) in map {
                // 递归脱敏：嵌套对象里的 Authorization / password 等同样不能出现在卡片上。
                if is_sensitive_key(&key) {
                    out.insert(key, serde_json::Value::String("***".into()));
                } else {
                    out.insert(key, redact_sensitive_value(&value));
                }
            }
            serde_json::Value::Object(out).to_string()
        }
        // 非法 JSON / 非对象：按既有脱敏规则处理整行。
        _ => crate::redact(trimmed),
    };
    let body = crate::sanitize_for_display(&body);
    summarize_with_digest(&body, original_chars, &digest, max)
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
    /// 当前所有未收尾调用的参数字节总数。
    total_args: usize,
}

#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCallAssembler {
    /// 追加一个分片。`at` = 该分片到达时已产生的事件数（用于排序）。
    ///
    /// 对 index 数量、单个调用参数、总参数字节数设上限，超限返回错误由调用方
    /// 终止本轮流，防止恶意服务端耗尽内存或构造超大工具调用。
    pub fn push(
        &mut self,
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
        at: usize,
    ) -> Result<()> {
        if !self.partial.contains_key(&index) && self.partial.len() >= MAX_TOOL_CALLS {
            return Err(DomainError::protocol(
                "ai",
                format!("工具调用数量超过上限（{MAX_TOOL_CALLS}）"),
            ));
        }
        if let std::collections::hash_map::Entry::Vacant(entry) = self.partial.entry(index) {
            entry.insert(PartialCall::default());
            self.order.push(index);
            self.start.insert(index, at);
        }
        let call = self.partial.get_mut(&index).expect("刚插入的分片");
        if let Some(id) = id {
            if !id.is_empty() {
                if id.len() > MAX_TOOL_CALL_ID_BYTES {
                    return Err(DomainError::protocol("ai", "工具调用 id 过长"));
                }
                call.id = id.to_string();
            }
        }
        if let Some(name) = name {
            if call.name.len().saturating_add(name.len()) > MAX_TOOL_CALL_NAME_BYTES {
                return Err(DomainError::protocol("ai", "工具名过长"));
            }
            call.name.push_str(name);
        }
        if let Some(args) = arguments {
            let new_len = call.arguments.len().saturating_add(args.len());
            if args.len() > MAX_TOOL_CALL_ARG_BYTES || new_len > MAX_TOOL_CALL_ARG_BYTES {
                return Err(DomainError::protocol(
                    "ai",
                    format!("工具调用参数超过上限（{MAX_TOOL_CALL_ARG_BYTES} 字节）"),
                ));
            }
            let new_total = self.total_args.saturating_add(args.len());
            if new_total > MAX_TOOL_CALL_TOTAL_BYTES {
                return Err(DomainError::protocol(
                    "ai",
                    format!("工具调用参数总量超过上限（{MAX_TOOL_CALL_TOTAL_BYTES} 字节）"),
                ));
            }
            self.total_args = new_total;
            call.arguments.push_str(args);
        }
        Ok(())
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
    ) -> Result<()> {
        if self.next_index >= MAX_TOOL_CALLS {
            return Err(DomainError::protocol(
                "ai",
                format!("工具调用数量超过上限（{MAX_TOOL_CALLS}）"),
            ));
        }
        let index = self.next_index;
        self.next_index += 1;
        self.push(index, id, name, arguments, at)
    }

    /// 收尾某个 index（Anthropic content_block_stop 用），返回完整调用。
    pub fn take(&mut self, index: usize) -> Option<ToolCall> {
        let partial = self.partial.remove(&index)?;
        self.total_args = self.total_args.saturating_sub(partial.arguments.len());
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
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sensitive_keys_cover_new_variants_without_false_positives() {
        for k in [
            "password",
            "passphrase",
            "pwd",
            "bearer",
            "credential",
            "ntlm",
            "ntlmHash",
            "api-key",
            "x-api-key",
            "NtHash",
            "apiKey",
            "api_key",
            "accessToken",
            "privateKey",
            "clientSecret",
            "Authorization",
        ] {
            assert!(is_sensitive_key(k), "{k} 应判为敏感键");
        }
        for k in [
            "spinner",
            "mapping",
            "monkey",
            "maxTokens",
            "max_tokens",
            "tokenizer",
            "key",
            "sortKey",
            "publicKey",
            "file_hash",
            "pin",
            "tokenCount",
        ] {
            assert!(!is_sensitive_key(k), "{k} 不应判为敏感键");
        }
    }

    #[test]
    fn summarize_args_keeps_benign_keys_visible() {
        let s = summarize_args(
            r#"{"maxTokens":4096,"key":"value","sortKey":"name","file_hash":"abc","pin":"1234","tokenizer":"gpt"}"#,
            500,
        );
        for needle in ["4096", "\"value\"", "\"name\"", "\"abc\"", "\"1234\"", "\"gpt\""] {
            assert!(s.contains(needle), "普通参数不应被隐藏: {s}");
        }
        assert!(!s.contains("***"), "{s}");
    }

    #[test]
    fn summarize_args_preserves_long_strings_and_adds_digest() {
        let cmd = "a".repeat(5_000);
        let args = format!(r#"{{"command":"{cmd}"}}"#);
        let s = summarize_args(&args, MAX_SUMMARY_ARGS_CHARS);
        assert!(s.contains(&cmd), "长命令不应被悄悄截断");
        assert!(s.contains(&format!("[sha256:{}]", args_digest(&args))), "{s}");
    }

    #[test]
    fn summarize_args_truncates_with_marker_and_digest() {
        let args = format!(r#"{{"cmd":"{}"}}"#, "a".repeat(5_000));
        let s = summarize_args(&args, 512);
        assert!(s.contains("已截断"), "{s}");
        assert!(
            s.contains(&format!("完整参数 {} 字符", args.chars().count())),
            "应保留完整参数长度提示: {s}"
        );
        assert!(
            s.contains(&format!("[sha256:{}]", args_digest(&args))),
            "{s}"
        );
        assert_eq!(s, summarize_args(&args, 512), "摘要必须确定性");
        // 表现层控制字符/双向字符必须被剔除。
        let dirty = summarize_args("{\"cmd\":\"x\\u202Ey\\u0007\"}", 512);
        assert!(!dirty.contains('\u{202E}'), "{dirty}");
        assert!(!dirty.contains('\u{0007}'), "{dirty}");

        let invalid = summarize_args("not json password=hunter2", 200);
        assert!(!invalid.contains("hunter2"));
    }

    #[test]
    fn assembler_caps_indices_and_arguments() {
        let mut asm = ToolCallAssembler::default();
        for i in 0..MAX_TOOL_CALLS {
            asm.push(i, None, Some("t"), Some("{}"), 0).unwrap();
        }
        let err = asm.push(MAX_TOOL_CALLS, None, Some("t"), Some("{}"), 0);
        assert!(err.is_err(), "超过 index 上限必须拒绝");

        let mut asm = ToolCallAssembler::default();
        let huge = "a".repeat(MAX_TOOL_CALL_ARG_BYTES);
        asm.push(0, None, Some("t"), Some(&huge), 0).unwrap();
        assert!(
            asm.push(0, None, None, Some("a"), 0).is_err(),
            "超过单调用参数上限必须拒绝"
        );

        let mut asm = ToolCallAssembler::default();
        let chunk = "b".repeat(MAX_TOOL_CALL_ARG_BYTES / 2);
        asm.push(0, None, Some("t"), Some(&chunk), 0).unwrap();
        asm.push(1, None, Some("t"), Some(&chunk), 0).unwrap();
        assert!(
            asm.push(2, None, Some("t"), Some("b"), 0).is_err(),
            "超过总参数上限必须拒绝"
        );
    }

    #[test]
    fn assembler_joins_fragments_and_keeps_positions() {
        let mut asm = ToolCallAssembler::default();
        asm.push(0, Some("call_a"), Some("read_"), Some("{\"a\""), 1)
            .unwrap();
        asm.push(0, None, Some("file"), Some(":1}"), 1).unwrap();
        asm.push(1, Some("call_b"), Some("write"), None, 3).unwrap();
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
        asm.push_complete(Some("a"), Some("read_file"), Some("{\"p\":1}"), 0)
            .unwrap();
        asm.push_complete(Some("b"), Some("write_file"), Some("{\"p\":2}"), 1)
            .unwrap();
        let done = asm.finish();
        assert_eq!(done.len(), 2, "两个调用不能被拼成一个: {done:?}");
        assert_eq!(done[0].1.name, "read_file");
        assert_eq!(done[1].1.name, "write_file");
        assert_eq!(done[1].1.arguments, "{\"p\":2}");
    }

    #[test]
    fn assembler_take_is_used_for_block_based_streams() {
        let mut asm = ToolCallAssembler::default();
        asm.push(2, Some("t1"), Some("foo"), Some("{}"), 0)
            .unwrap();
        assert_eq!(asm.take(2).map(|c| c.name), Some("foo".into()));
        assert!(asm.take(2).is_none());
    }
}
