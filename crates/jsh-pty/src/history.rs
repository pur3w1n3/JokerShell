//! 命令历史存储（PTY 侧基础数据层）。
//!
//! 这里只负责命令的存取、去重、上限与前缀搜索；命令历史的采集
//! （从 OSC 133 命令块提取）与 UI 接线由 app 层完成。

use std::collections::VecDeque;
use std::io;
use std::path::Path;

/// 默认最多保存的命令条数。
pub const DEFAULT_MAX_HISTORY: usize = 1000;

/// 单次 `search` 最多返回的条数。
const SEARCH_LIMIT: usize = 20;

/// 命令历史。
///
/// - 新命令从尾部进入，搜索时从尾部（最近）往前遍历；
/// - 空命令忽略，与相邻上一条相同的命令去重；
/// - 超过 `max` 时丢弃最旧的一条。
#[derive(Debug, Clone)]
pub struct CommandHistory {
    entries: VecDeque<String>,
    max: usize,
}

impl Default for CommandHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandHistory {
    /// 创建历史，容量取默认值 1000。
    pub fn new() -> Self {
        Self::with_max(DEFAULT_MAX_HISTORY)
    }

    /// 创建历史并指定上限（`max` 至少为 1）。
    pub fn with_max(max: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            max: max.max(1),
        }
    }

    /// 压入一条命令：去空白、相邻去重、超限截断最旧记录。
    pub fn push(&mut self, cmd: String) {
        let cmd = cmd.trim().to_string();
        if cmd.is_empty() {
            return;
        }
        if self.entries.back().map(String::as_str) == Some(cmd.as_str()) {
            return;
        }
        if self.entries.len() >= self.max {
            self.entries.pop_front();
        }
        self.entries.push_back(cmd);
    }

    /// 前缀匹配，返回最近优先，最多 20 条。
    pub fn search(&self, prefix: &str) -> Vec<&str> {
        self.entries
            .iter()
            .rev()
            .filter(|cmd| cmd.starts_with(prefix))
            .take(SEARCH_LIMIT)
            .map(String::as_str)
            .collect()
    }

    /// 当前记录条数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 容量上限。
    pub fn max(&self) -> usize {
        self.max
    }

    /// 从旧到新列出全部命令（用于完整导出 / 调试）。
    pub fn all(&self) -> Vec<&str> {
        self.entries.iter().map(String::as_str).collect()
    }

    /// 清空历史。
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// 保存为纯文本（每行一条命令，`\` 与换行做转义），不引入新依赖。
    pub fn save_to_file<P: AsRef<Path>>(&self, path: P) -> io::Result<()> {
        let mut text = String::new();
        for cmd in &self.entries {
            text.push_str(&escape_line(cmd));
            text.push('\n');
        }
        std::fs::write(path, text)
    }

    /// 从纯文本载入：替换当前内容，返回载入条数。
    ///
    /// 载入过程复用 `push` 的规则（去空、相邻去重、上限截断）。
    pub fn load_from_file<P: AsRef<Path>>(&mut self, path: P) -> io::Result<usize> {
        let text = std::fs::read_to_string(path)?;
        self.clear();
        let mut loaded = 0usize;
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            match unescape_line(line) {
                Some(cmd) => {
                    let before = self.len();
                    self.push(cmd);
                    if self.len() > before {
                        loaded += 1;
                    }
                }
                None => continue,
            }
        }
        Ok(loaded)
    }
}

/// 把命令编码为单行文本：反斜杠转义为 `\\`，换行/回车转义为 `\n` / `\r`。
fn escape_line(cmd: &str) -> String {
    let mut out = String::with_capacity(cmd.len());
    for ch in cmd.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// `escape_line` 的逆操作；遇到非法转义返回 `None`。
fn unescape_line(line: &str) -> Option<String> {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_ignores_empty_and_adjacent_duplicates() {
        let mut h = CommandHistory::new();
        h.push("ls".into());
        h.push("  ls  ".into()); // trim 后与相邻相同 → 去重
        h.push("   ".into()); // 空白 → 忽略
        h.push(String::new()); // 空 → 忽略
        h.push("pwd".into());
        assert_eq!(h.all(), vec!["ls", "pwd"]);
        assert_eq!(h.len(), 2);
    }

    #[test]
    fn search_is_prefix_based_and_recent_first() {
        let mut h = CommandHistory::new();
        h.push("git status".into());
        h.push("ls -la".into());
        h.push("git log".into());
        h.push("grep foo".into());
        assert_eq!(h.search("git"), vec!["git log", "git status"]);
        assert_eq!(h.search("l"), vec!["ls -la"]);
        assert_eq!(h.search("GIT").len(), 0); // 大小写敏感
        assert!(h.search("zzz").is_empty());
    }

    #[test]
    fn adjacent_duplicate_is_only_removed_for_neighbor() {
        let mut h = CommandHistory::new();
        h.push("a".into());
        h.push("b".into());
        h.push("a".into()); // 不相邻，保留
        assert_eq!(h.all(), vec!["a", "b", "a"]);
    }

    #[test]
    fn max_capacity_drops_oldest() {
        let mut h = CommandHistory::with_max(3);
        assert_eq!(h.max(), 3);
        for i in 0..5 {
            h.push(format!("cmd{i}"));
        }
        assert_eq!(h.all(), vec!["cmd2", "cmd3", "cmd4"]);
        assert_eq!(h.len(), 3);
    }

    #[test]
    fn search_returns_at_most_twenty_recent() {
        let mut h = CommandHistory::new();
        for i in 0..30 {
            h.push(format!("c{i}"));
        }
        let hits = h.search("c");
        assert_eq!(hits.len(), SEARCH_LIMIT);
        assert_eq!(hits[0], "c29");
        assert_eq!(hits[SEARCH_LIMIT - 1], "c10");
    }

    #[test]
    fn save_and_load_roundtrip() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let mut h = CommandHistory::new();
        h.push("echo hello\\world".into());
        h.push("printf 'a\\nb'".into());
        let path = std::env::temp_dir().join(format!(
            "jsh_pty_history_{}_{}.txt",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        h.save_to_file(&path).unwrap();
        let mut loaded = CommandHistory::new();
        let n = loaded.load_from_file(&path).unwrap();
        assert_eq!(n, 2);
        assert_eq!(loaded.all(), h.all());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn escape_handles_commas_and_newlines() {
        let encoded = escape_line("a\\b\nc\rd");
        assert_eq!(encoded, "a\\\\b\\nc\\rd");
        assert_eq!(unescape_line(&encoded).as_deref(), Some("a\\b\nc\rd"));
        assert!(unescape_line("bad\\q").is_none());
    }
}
