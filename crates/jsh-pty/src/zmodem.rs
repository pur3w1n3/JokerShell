//! Zmodem / trzsz **检测层**（不是完整传输状态机）。
//!
//! 本模块只做「流式字节 → 传输信号」的识别：在服务端输出中辨认出
//! `rz` / `sz` / `trz` / `tsz` 命令及其握手标记，向上层报告一次事件，
//! 让 app/UI 决定如何接线（真正的二进制传输仍由外部工具 trzx/zmodem 完成）。
//!
//! 设计要点：
//! - `feed` 可多次调用，跨 chunk 的命令/标记也能识别（内部保留尾部滚动缓冲）。
//! - 每个信号**只报告一次**，用状态标志去重，避免同一命令被反复触发。
//! - 不拦截、不修改字节流：调用方仍把原始字节喂给终端网格。

/// 检测到的传输意图信号。
///
/// 语义以「客户端该做什么」为准：
/// - `ZmodemSend`：服务端执行 `rz`，客户端应发送文件；
/// - `ZmodemReceive`：服务端执行 `sz` 并发出 ZMODEM 头，客户端应接收文件；
/// - `TrzszSend`：服务端执行 `trz`，客户端应发送文件；
/// - `TrzszReceive`：服务端执行 `tsz`，客户端应接收文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferSignal {
    ZmodemSend,
    ZmodemReceive,
    TrzszSend,
    TrzszReceive,
}

/// 流式 Zmodem / trzsz 检测器。
///
/// 典型用法：
/// ```
/// use jsh_pty::zmodem::{TransferSignal, ZmodemDetector};
/// let mut d = ZmodemDetector::new();
/// assert!(d.feed(b"hello\r\n").is_empty());
/// assert_eq!(d.feed(b"rz\r"), vec![TransferSignal::ZmodemSend]);
/// assert!(d.feed(b"rz\r").is_empty()); // 去重
/// ```
pub struct ZmodemDetector {
    /// 最近字节的滚动缓冲，用来处理跨 feed 分片的命令/标记。
    tail: Vec<u8>,
    /// 缓冲上限，防止长时间会话无界增长。
    max_tail: usize,

    // 已见过的命令标志（持久，不随 tail 裁剪而丢失）。
    seen_sz_command: bool,
    seen_trz_command: bool,
    seen_tsz_command: bool,

    // 已上报信号（去重）。
    reported_zmodem_send: bool,
    reported_zmodem_receive: bool,
    reported_trzsz_send: bool,
    reported_trzsz_receive: bool,
}

impl Default for ZmodemDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl ZmodemDetector {
    /// 创建检测器，默认保留最近 64 KiB 字节用于跨分片匹配。
    pub fn new() -> Self {
        Self {
            tail: Vec::new(),
            max_tail: 64 * 1024,
            seen_sz_command: false,
            seen_trz_command: false,
            seen_tsz_command: false,
            reported_zmodem_send: false,
            reported_zmodem_receive: false,
            reported_trzsz_send: false,
            reported_trzsz_receive: false,
        }
    }

    /// 用自定义尾部缓冲大小创建检测器（主要用于测试）。
    pub fn with_tail_capacity(max_tail: usize) -> Self {
        let mut this = Self::new();
        this.max_tail = max_tail.max(256);
        this
    }

    /// 喂入一段服务端输出字节，返回**本次新产生**的传输信号（可能为空）。
    ///
    /// 同一个信号在检测器生命周期内只会返回一次。
    pub fn feed(&mut self, data: &[u8]) -> Vec<TransferSignal> {
        if data.is_empty() {
            return Vec::new();
        }
        self.tail.extend_from_slice(data);
        let mut out = Vec::new();

        // 1) ZmodemSend：服务端执行 `rz`（`rz\r`、`rz\n`、`rz -e` 等）。
        if !self.reported_zmodem_send && has_command_token(&self.tail, b"rz") {
            self.reported_zmodem_send = true;
            out.push(TransferSignal::ZmodemSend);
        }

        // 2) ZmodemReceive：`sz <file>` 之后出现 ZMODEM 头 `**B` + 十六进制。
        if !self.seen_sz_command && has_command_token(&self.tail, b"sz") {
            self.seen_sz_command = true;
        }
        if !self.reported_zmodem_receive && self.seen_sz_command && has_zmodem_header(&self.tail) {
            self.reported_zmodem_receive = true;
            out.push(TransferSignal::ZmodemReceive);
        }

        // 3) trzsz：`trz` / `tsz` 命令 + `\x1e` 分隔或 `TS` 前缀标记。
        if !self.seen_trz_command && has_command_token(&self.tail, b"trz") {
            self.seen_trz_command = true;
        }
        if !self.seen_tsz_command && has_command_token(&self.tail, b"tsz") {
            self.seen_tsz_command = true;
        }
        let has_trzsz_marker = has_record_separator(&self.tail) || has_ts_prefix(&self.tail);

        // 命令词后跟换行/空白/\x1e（或正好落在分片末尾）即视为命令已发出；
        // 再配合 trzsz 标记可增强判定，但命令本身也足以作为检测信号。
        if !self.reported_trzsz_send
            && self.seen_trz_command
            && (has_trzsz_marker || has_command_token(&self.tail, b"trz"))
        {
            self.reported_trzsz_send = true;
            out.push(TransferSignal::TrzszSend);
        }
        if !self.reported_trzsz_receive
            && self.seen_tsz_command
            && (has_trzsz_marker || has_command_token(&self.tail, b"tsz"))
        {
            self.reported_trzsz_receive = true;
            out.push(TransferSignal::TrzszReceive);
        }

        // 裁剪尾部缓冲：信号已确认，历史字节不再需要。
        if self.tail.len() > self.max_tail {
            let excess = self.tail.len() - self.max_tail;
            self.tail.drain(..excess);
        }

        out
    }

    /// 清空所有状态（用于会话重启）。
    pub fn reset(&mut self) {
        self.tail.clear();
        self.seen_sz_command = false;
        self.seen_trz_command = false;
        self.seen_tsz_command = false;
        self.reported_zmodem_send = false;
        self.reported_zmodem_receive = false;
        self.reported_trzsz_send = false;
        self.reported_trzsz_receive = false;
    }
}

/// 词边界：空白、行结束以及 trzsz 的 `\x1e`（RS）。
#[inline]
fn is_boundary(b: u8) -> bool {
    b.is_ascii_whitespace() || b == b'\x1e'
}

/// 判断 `token` 是否作为独立命令词出现：前后都是边界（或位于数据首尾）。
fn has_command_token(haystack: &[u8], token: &[u8]) -> bool {
    let n = haystack.len();
    let m = token.len();
    if m == 0 || n < m {
        return false;
    }
    for i in 0..=(n - m) {
        if &haystack[i..i + m] == token {
            let before_ok = i == 0 || is_boundary(haystack[i - 1]);
            let after_ok = i + m == n || is_boundary(haystack[i + m]);
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// 检测 `\x1e`（RS，trzsz 帧分隔标记）。
fn has_record_separator(haystack: &[u8]) -> bool {
    haystack.contains(&b'\x1e')
}

/// 检测 `TS` 前缀（trzsz 特有标记，要求出现在词首）。
fn has_ts_prefix(haystack: &[u8]) -> bool {
    const TS: &[u8] = b"TS";
    let n = haystack.len();
    if n < TS.len() {
        return false;
    }
    for i in 0..=(n - TS.len()) {
        if &haystack[i..i + TS.len()] == TS && (i == 0 || is_boundary(haystack[i - 1])) {
            return true;
        }
    }
    false
}

/// 检测 ZMODEM 头：`**B` 后跟至少 4 个十六进制字符（ZRQINIT 帧等）。
fn has_zmodem_header(haystack: &[u8]) -> bool {
    const HEADER: &[u8] = b"**B";
    const MIN_HEX: usize = 4;
    if haystack.len() < HEADER.len() + MIN_HEX {
        return false;
    }
    for i in 0..=(haystack.len() - HEADER.len() - MIN_HEX) {
        if &haystack[i..i + HEADER.len()] == HEADER {
            let rest = &haystack[i + HEADER.len()..];
            if rest.iter().take_while(|b| b.is_ascii_hexdigit()).count() >= MIN_HEX {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_zmodem_send_once() {
        let mut d = ZmodemDetector::new();
        assert!(d.feed(b"hello\r\n").is_empty());
        assert_eq!(d.feed(b"rz\r"), vec![TransferSignal::ZmodemSend]);
        assert!(d.feed(b"data").is_empty());
        // 重复喂入不重复上报。
        assert!(d.feed(b"rz\r").is_empty());
        assert!(d.feed(b"rz -e\r").is_empty());
    }

    #[test]
    fn detects_zmodem_receive() {
        let mut d = ZmodemDetector::new();
        assert!(d.feed(b"sz file\r\n").is_empty());
        assert_eq!(d.feed(b"**B00000000"), vec![TransferSignal::ZmodemReceive]);
        assert!(d.feed(b"**B00000000").is_empty());
    }

    #[test]
    fn detects_zmodem_send_with_rz_e() {
        let mut d = ZmodemDetector::new();
        assert_eq!(d.feed(b"rz -e\r\n"), vec![TransferSignal::ZmodemSend]);
    }

    #[test]
    fn detects_trzsz_send_and_receive() {
        let mut d = ZmodemDetector::new();
        // 仅命令词即可触发；`trz` → TrzszSend。
        assert_eq!(d.feed(b"trz"), vec![TransferSignal::TrzszSend]);
        assert!(d.feed(b"trz").is_empty());

        // 命令 + \x1e / TS 标记组合触发 tsz。
        let mut d2 = ZmodemDetector::new();
        let got = d2.feed(b"tsz\r\nfile\x1eTS...");
        assert!(
            got.contains(&TransferSignal::TrzszReceive),
            "期望 TrzszReceive，实际 {got:?}"
        );
        assert!(d2.feed(b"tsz\r\nfile\x1eTS...").is_empty());
    }

    #[test]
    fn detects_trzsz_with_ts_marker_only() {
        let mut d = ZmodemDetector::new();
        let got = d.feed(b"trz\r\nTShello");
        assert!(
            got.contains(&TransferSignal::TrzszSend),
            "期望 TrzszSend，实际 {got:?}"
        );
    }

    #[test]
    fn detects_across_chunk_boundaries() {
        let mut d = ZmodemDetector::new();
        assert!(d.feed(b"hello\r\nr").is_empty());
        assert_eq!(d.feed(b"z\r"), vec![TransferSignal::ZmodemSend]);

        let mut d2 = ZmodemDetector::new();
        assert!(d2.feed(b"sz f").is_empty());
        assert_eq!(
            d2.feed(b"ile\r\n**B0000"),
            vec![TransferSignal::ZmodemReceive]
        );
    }

    #[test]
    fn no_false_positive_on_plain_text() {
        let mut d = ZmodemDetector::new();
        assert!(d.feed(b"just some ordinary terminal output\r\n").is_empty());
        assert!(d.feed(b"the word trzip is not a command\r\n").is_empty());
        assert!(d.feed(b"**B without prior sz command\r\n").is_empty());
    }

    #[test]
    fn reset_clears_dedup_state() {
        let mut d = ZmodemDetector::new();
        assert_eq!(d.feed(b"rz\r"), vec![TransferSignal::ZmodemSend]);
        assert!(d.feed(b"rz\r").is_empty());
        d.reset();
        assert_eq!(d.feed(b"rz\r"), vec![TransferSignal::ZmodemSend]);
    }
}
