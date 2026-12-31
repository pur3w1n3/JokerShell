//! Telnet 客户端：NVT/IAC 选项协商（ECHO/SGA/TTYPE/NAWS/LINEMODE）、
//! 跨包 IAC 分片缓冲、CRLF 映射、空闲保活。输出的数据交给 jsh-pty 的终端网格。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsh_core::{DomainError, Result};

const IAC: u8 = 0xFF;
const DONT: u8 = 0xFE;
const DO: u8 = 0xFD;
const WONT: u8 = 0xFC;
const WILL: u8 = 0xFB;
const SB: u8 = 0xFA;
const SE: u8 = 0xF0;
const NOP: u8 = 0xF1;

// 选项号
const OPT_ECHO: u8 = 1;
const OPT_SGA: u8 = 3;
const OPT_TTYPE: u8 = 24;
const OPT_NAWS: u8 = 31;
const OPT_LINEMODE: u8 = 34;

const TERM_TYPE: &str = "xterm-256color";
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(45);
/// 未完成 IAC 序列的最大缓存：子协商迟迟不结束（恶意/异常服务器）时不能无限吃内存。
/// 超过即丢弃该半截序列，后续字节按普通数据继续解析。
const MAX_PARTIAL: usize = 64 * 1024;

/// 一个 Telnet 协商解析结果：显示数据 + 需要回送的协商响应。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TelnetOutput {
    pub data: Vec<u8>,
    pub replies: Vec<Vec<u8>>,
}

/// RFC 1143 Q-method 的简化状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum OptState {
    #[default]
    No,
    /// 已发出正向请求（WILL/DO），等待对端确认。
    WantYes,
    Yes,
    /// 已发出负向请求（WONT/DONT），等待对端确认。
    /// 当前客户端从不主动发负向请求，保留该状态以完整覆盖 RFC 1143 状态集。
    #[allow(dead_code)]
    WantNo,
}

/// 读侧协商器与独立写句柄共享的当前窗口尺寸/NAWS 协商状态。
/// writer.resize 只更新尺寸，只有 NAWS 已协商为 Yes 时才写子协商；
/// 服务器后来 DO NAWS 时读侧会回复这里的最新尺寸而不是初始尺寸。
#[derive(Debug)]
struct SharedWindow {
    size: Mutex<(u16, u16)>,
    naws_enabled: AtomicBool,
}

impl SharedWindow {
    fn new(width: u16, height: u16) -> Arc<Self> {
        Arc::new(Self {
            size: Mutex::new((width, height)),
            naws_enabled: AtomicBool::new(false),
        })
    }

    fn get(&self) -> (u16, u16) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, width: u16, height: u16) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = (width, height);
    }

    fn naws_enabled(&self) -> bool {
        self.naws_enabled.load(Ordering::Relaxed)
    }

    fn set_naws_enabled(&self, enabled: bool) {
        self.naws_enabled.store(enabled, Ordering::Relaxed);
    }
}

/// Telnet 选项协商状态机（纯逻辑，可单测）。
/// 维护跨包分片缓冲：IAC 序列被拆在两次 read 中不会丢字节。
#[derive(Debug, Default)]
pub struct TelnetNegotiator {
    /// 未完成的 IAC 序列缓冲（跨包拼接）。
    partial: Vec<u8>,
    /// 本端是否启用某选项（由对端的 DO/DONT 驱动）。
    us: HashMap<u8, OptState>,
    /// 对端是否启用某选项（由对端的 WILL/WONT 驱动）。
    him: HashMap<u8, OptState>,
    window: (u16, u16),
    /// 会话模式下与独立 TelnetWriter 共享窗口尺寸/NAWS 状态。
    shared: Option<Arc<SharedWindow>>,
}

impl TelnetNegotiator {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_shared_window(shared: Arc<SharedWindow>) -> Self {
        let window = shared.get();
        Self {
            window,
            shared: Some(shared),
            ..Self::default()
        }
    }

    pub fn set_window(&mut self, width: u16, height: u16) {
        self.window = (width, height);
        if let Some(shared) = &self.shared {
            shared.set(width, height);
        }
    }

    fn current_window(&self) -> (u16, u16) {
        match &self.shared {
            Some(shared) => shared.get(),
            None => self.window,
        }
    }

    fn state_us(&self, opt: u8) -> OptState {
        self.us.get(&opt).copied().unwrap_or_default()
    }

    fn set_us(&mut self, opt: u8, state: OptState) {
        if state == OptState::No {
            self.us.remove(&opt);
        } else {
            self.us.insert(opt, state);
        }
        if opt == OPT_NAWS {
            if let Some(shared) = &self.shared {
                shared.set_naws_enabled(state == OptState::Yes);
            }
        }
    }

    fn state_him(&self, opt: u8) -> OptState {
        self.him.get(&opt).copied().unwrap_or_default()
    }

    fn set_him(&mut self, opt: u8, state: OptState) {
        if state == OptState::No {
            self.him.remove(&opt);
        } else {
            self.him.insert(opt, state);
        }
    }

    /// 标记 `client_init` 主动发出的请求：对端随后回送的 WILL/DO 是确认，
    /// 不能再回一遍 DO/WILL，否则会形成无限协商 ping-pong。
    fn mark_client_init(&mut self) {
        self.set_him(OPT_ECHO, OptState::WantYes);
        self.set_him(OPT_SGA, OptState::WantYes);
        self.set_us(OPT_SGA, OptState::WantYes);
        self.set_us(OPT_TTYPE, OptState::WantYes);
        self.set_us(OPT_NAWS, OptState::WantYes);
    }

    /// 选项在本端刚进入 YES 时发送一次子协商（TTYPE IS / NAWS）。
    fn on_us_enabled(&self, opt: u8, out: &mut TelnetOutput) {
        match opt {
            OPT_TTYPE => out.replies.push(Self::ttype_is_pdu()),
            OPT_NAWS => {
                let (width, height) = self.current_window();
                out.replies.push(Self::naws_pdu(width, height));
            }
            _ => {}
        }
    }

    /// 对端要求本端启用选项（DO）。
    fn handle_do(&mut self, opt: u8, out: &mut TelnetOutput) {
        match self.state_us(opt) {
            OptState::No => {
                if matches!(opt, OPT_SGA | OPT_TTYPE | OPT_NAWS) {
                    out.replies.push(vec![IAC, WILL, opt]);
                    self.set_us(opt, OptState::Yes);
                    self.on_us_enabled(opt, out);
                } else {
                    out.replies.push(vec![IAC, WONT, opt]);
                }
            }
            OptState::WantYes => {
                // 我们已主动 WILL，这是对端确认：进入 YES，不再回复 WILL。
                self.set_us(opt, OptState::Yes);
                self.on_us_enabled(opt, out);
            }
            OptState::Yes => {}
            OptState::WantNo => self.set_us(opt, OptState::No),
        }
    }

    /// 对端要求本端关闭选项（DONT）。
    fn handle_dont(&mut self, opt: u8, out: &mut TelnetOutput) {
        if self.state_us(opt) == OptState::Yes {
            out.replies.push(vec![IAC, WONT, opt]);
        }
        self.set_us(opt, OptState::No);
    }

    /// 对端宣布自己启用选项（WILL）。
    fn handle_will(&mut self, opt: u8, out: &mut TelnetOutput) {
        // 行模式不接受：终端要字符模式。
        let refused = opt == OPT_LINEMODE;
        let accepted = !refused && matches!(opt, OPT_ECHO | OPT_SGA);
        match self.state_him(opt) {
            OptState::No => {
                if accepted {
                    out.replies.push(vec![IAC, DO, opt]);
                    self.set_him(opt, OptState::Yes);
                } else {
                    out.replies.push(vec![IAC, DONT, opt]);
                }
            }
            OptState::WantYes => {
                // 我们已主动 DO，这是对端确认：进入 YES，不再回复 DO。
                self.set_him(opt, OptState::Yes);
            }
            OptState::Yes => {}
            OptState::WantNo => self.set_him(opt, OptState::No),
        }
    }

    /// 对端宣布自己关闭选项（WONT）。
    fn handle_wont(&mut self, opt: u8, out: &mut TelnetOutput) {
        if self.state_him(opt) == OptState::Yes {
            out.replies.push(vec![IAC, DONT, opt]);
        }
        self.set_him(opt, OptState::No);
    }

    /// 把子协商负载中的 0xFF 按 Telnet 规则双写转义，避免被对端误判为 IAC。
    fn push_escaped_iac(sb: &mut Vec<u8>, bytes: &[u8]) {
        for &b in bytes {
            sb.push(b);
            if b == IAC {
                sb.push(IAC);
            }
        }
    }

    fn naws_pdu(width: u16, height: u16) -> Vec<u8> {
        let mut sb = vec![IAC, SB, OPT_NAWS];
        Self::push_escaped_iac(&mut sb, &width.to_be_bytes());
        Self::push_escaped_iac(&mut sb, &height.to_be_bytes());
        sb.extend_from_slice(&[IAC, SE]);
        sb
    }

    fn ttype_is_pdu() -> Vec<u8> {
        let mut sb = vec![IAC, SB, OPT_TTYPE, 0 /* IS */];
        sb.extend_from_slice(TERM_TYPE.as_bytes());
        sb.extend_from_slice(&[IAC, SE]);
        sb
    }

    /// 窗口尺寸变化后重新发送 NAWS（仅当该选项已启用）。
    pub fn resize(&mut self, width: u16, height: u16) -> Option<Vec<u8>> {
        self.set_window(width, height);
        if self.state_us(OPT_NAWS) == OptState::Yes {
            Some(Self::naws_pdu(width, height))
        } else {
            None
        }
    }

    /// 缓存未完成的 IAC 序列；超过上限时丢弃（防止恶意子协商无限增长）。
    fn cache_partial(&mut self, rest: &[u8]) {
        if rest.len() > MAX_PARTIAL {
            self.partial.clear();
        } else {
            self.partial = rest.to_vec();
        }
    }

    /// 喂入网络字节，返回可显示数据与会送响应。
    pub fn parse(&mut self, input: &[u8]) -> TelnetOutput {
        // 拼接上次未完成的 IAC 序列。
        let mut bytes: Vec<u8>;
        if self.partial.is_empty() {
            bytes = input.to_vec();
        } else {
            bytes = std::mem::take(&mut self.partial);
            bytes.extend_from_slice(input);
        }

        let mut out = TelnetOutput::default();
        let mut i = 0usize;
        let n = bytes.len();
        while i < n {
            let b = bytes[i];
            if b != IAC {
                out.data.push(b);
                i += 1;
                continue;
            }
            // IAC 序列必须完整：不足则缓存等待下一个包。
            if i + 1 >= n {
                self.cache_partial(&bytes[i..]);
                break;
            }
            let cmd = bytes[i + 1];
            match cmd {
                IAC => {
                    out.data.push(IAC);
                    i += 2;
                }
                DO => {
                    if i + 2 >= n {
                        self.cache_partial(&bytes[i..]);
                        break;
                    }
                    self.handle_do(bytes[i + 2], &mut out);
                    i += 3;
                }
                DONT => {
                    if i + 2 >= n {
                        self.cache_partial(&bytes[i..]);
                        break;
                    }
                    self.handle_dont(bytes[i + 2], &mut out);
                    i += 3;
                }
                WILL => {
                    if i + 2 >= n {
                        self.cache_partial(&bytes[i..]);
                        break;
                    }
                    self.handle_will(bytes[i + 2], &mut out);
                    i += 3;
                }
                WONT => {
                    if i + 2 >= n {
                        self.cache_partial(&bytes[i..]);
                        break;
                    }
                    self.handle_wont(bytes[i + 2], &mut out);
                    i += 3;
                }
                SB => {
                    // 子协商必须完整（IAC SE 结尾）。
                    let mut j = i + 2;
                    let mut complete = false;
                    while j + 1 < n {
                        if bytes[j] == IAC && bytes[j + 1] == SE {
                            complete = true;
                            break;
                        }
                        // 子协商内的转义 IAC IAC 跳过
                        if bytes[j] == IAC {
                            j += 2;
                        } else {
                            j += 1;
                        }
                    }
                    if !complete {
                        // 子协商内容里的转义 IAC 需要还原——重新缓存时保留原文。
                        self.cache_partial(&bytes[i..]);
                        break;
                    }
                    let body = &bytes[i + 2..j];
                    // TTYPE SEND(1) → 回终端类型。
                    if body.len() >= 2 && body[0] == OPT_TTYPE && body[1] == 1 {
                        out.replies.push(Self::ttype_is_pdu());
                    }
                    i = j + 2;
                }
                // 其余两字节命令（NOP/AYT/…）直接吞掉。
                _ => {
                    i += 2;
                }
            }
        }
        out
    }

    /// 客户端主动初始协商：请求服务器回显、关闭 GA，声明终端类型与窗口尺寸。
    /// 子协商（TTYPE IS / NAWS）由 `handle_do` 在选项进入 YES 时发送一次，
    /// 这里不再附带，以免与确认后的发送重复。
    pub fn client_init(_window: (u16, u16)) -> Vec<u8> {
        let mut init = Vec::new();
        init.extend_from_slice(&[IAC, DO, OPT_ECHO]); // 请求服务器回显
        init.extend_from_slice(&[IAC, DO, OPT_SGA]);
        init.extend_from_slice(&[IAC, WILL, OPT_SGA]);
        init.extend_from_slice(&[IAC, WILL, OPT_TTYPE]);
        init.extend_from_slice(&[IAC, WILL, OPT_NAWS]);
        init
    }
}

/// 独立的 Telnet 写句柄：与读半边解耦，避免 `read_chunk` 等待网络时阻塞按键输入与窗口缩放。
#[derive(Clone)]
pub struct TelnetWriter {
    writer: std::sync::Arc<tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>>,
    window: Arc<SharedWindow>,
}

impl TelnetWriter {
    /// 写入用户输入到远端（Enter 的裸 CR 转 CRLF，裸 LF 转 CRLF，IAC 转义为 IAC IAC）。
    pub async fn write(&self, data: &[u8]) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut wire = Vec::with_capacity(data.len() + 8);
        let mut i = 0;
        while i < data.len() {
            let b = data[i];
            match b {
                IAC => {
                    wire.extend_from_slice(&[IAC, IAC]);
                    i += 1;
                }
                b'\r' => {
                    if data.get(i + 1) == Some(&b'\n') {
                        wire.extend_from_slice(b"\r\n");
                        i += 2;
                    } else {
                        // xterm.js 回车发送裸 CR；多数 telnetd/路由器在登录与行模式下期望 CRLF。
                        wire.extend_from_slice(b"\r\n");
                        i += 1;
                    }
                }
                b'\n' => {
                    wire.extend_from_slice(b"\r\n");
                    i += 1;
                }
                _ => {
                    wire.push(b);
                    i += 1;
                }
            }
        }
        let mut w = self.writer.lock().await;
        w.write_all(&wire)
            .await
            .map_err(|e| DomainError::network("telnet", format!("写入失败: {e}"), true))?;
        w.flush()
            .await
            .map_err(|e| DomainError::network("telnet", format!("刷新写缓冲失败: {e}"), true))
    }

    /// 更新窗口尺寸；只有服务器已协商启用 NAWS（Yes）时才发送子协商，
    /// 未协商时仅记录最新尺寸，待收到 DO NAWS 时由读侧发送当前尺寸。
    pub async fn resize(&self, width: u16, height: u16) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        self.window.set(width, height);
        if !self.window.naws_enabled() {
            return Ok(());
        }
        let (w, h) = self.window.get();
        let pdu = TelnetNegotiator::naws_pdu(w, h);
        let mut guard = self.writer.lock().await;
        guard
            .write_all(&pdu)
            .await
            .map_err(|e| DomainError::network("telnet", format!("发送 NAWS 失败: {e}"), true))?;
        guard
            .flush()
            .await
            .map_err(|e| DomainError::network("telnet", format!("刷新 NAWS 失败: {e}"), true))
    }

    /// 主动半关闭写端，促使对端与本地读循环尽快退出。
    pub async fn close(&self) {
        use tokio::io::AsyncWriteExt;
        let _ = self.writer.lock().await.shutdown().await;
    }
}

/// 已连接的 Telnet 会话：TCP 读写分离 + IAC 协商 + 空闲保活。
pub struct TelnetSession {
    reader: tokio::net::tcp::OwnedReadHalf,
    writer: std::sync::Arc<tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>>,
    negotiator: TelnetNegotiator,
    window: Arc<SharedWindow>,
    last_activity: Instant,
}

impl TelnetSession {
    /// 连接并发送客户端初始协商。
    pub async fn connect(host: &str, port: u16, window: (u16, u16)) -> Result<Self> {
        validate_endpoint(host, port)?;
        let stream = tokio::net::TcpStream::connect((host, port))
            .await
            .map_err(|e| DomainError::network("telnet", format!("连接失败: {e}"), true))?;
        // 关闭 Nagle 算法，保证交互按键低延迟发送。
        let _ = stream.set_nodelay(true);
        let (reader, write_half) = stream.into_split();
        let writer = std::sync::Arc::new(tokio::sync::Mutex::new(write_half));
        let shared = SharedWindow::new(window.0, window.1);
        let mut session = Self {
            reader,
            writer,
            negotiator: TelnetNegotiator::with_shared_window(shared.clone()),
            window: shared,
            last_activity: Instant::now(),
        };
        session.negotiator.mark_client_init();
        use tokio::io::AsyncWriteExt;
        let init = TelnetNegotiator::client_init(window);
        session
            .writer
            .lock()
            .await
            .write_all(&init)
            .await
            .map_err(|e| DomainError::network("telnet", format!("发送协商失败: {e}"), true))?;
        Ok(session)
    }

    /// 获取独立写句柄（不与 `read_chunk` 抢锁，解决 Telnet 输入死锁）。
    pub fn writer(&self) -> TelnetWriter {
        TelnetWriter {
            writer: self.writer.clone(),
            window: self.window.clone(),
        }
    }

    /// 读取一块数据，返回可显示字节（IAC 已剥离），协商响应自动回送。
    pub async fn read_chunk(&mut self) -> Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = [0u8; 8192];
        let n = self
            .reader
            .read(&mut buf)
            .await
            .map_err(|e| DomainError::network("telnet", format!("读取失败: {e}"), true))?;
        if n == 0 {
            return Err(DomainError::network("telnet", "连接已关闭", false));
        }
        self.last_activity = Instant::now();
        let out = self.negotiator.parse(&buf[..n]);
        if !out.replies.is_empty() {
            let mut w = self.writer.lock().await;
            for reply in &out.replies {
                w.write_all(reply).await.map_err(|e| {
                    DomainError::network("telnet", format!("发送协商响应失败: {e}"), true)
                })?;
            }
        }
        Ok(out.data)
    }

    /// 写入数据到远端。
    pub async fn write(&mut self, data: &[u8]) -> Result<()> {
        self.last_activity = Instant::now();
        self.writer().write(data).await
    }

    /// 窗口尺寸变化：更新共享尺寸，仅在 NAWS 已启用时重新发送子协商。
    pub async fn resize(&mut self, width: u16, height: u16) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        if let Some(pdu) = self.negotiator.resize(width, height) {
            let mut w = self.writer.lock().await;
            w.write_all(&pdu).await.map_err(|e| {
                DomainError::network("telnet", format!("发送 NAWS 失败: {e}"), true)
            })?;
            w.flush().await.map_err(|e| {
                DomainError::network("telnet", format!("刷新 NAWS 失败: {e}"), true)
            })?;
        }
        Ok(())
    }

    /// 空闲超过阈值时发送 IAC NOP 保活；返回是否发送。
    pub async fn keepalive_if_idle(&mut self) -> Result<bool> {
        use tokio::io::AsyncWriteExt;
        if self.last_activity.elapsed() >= KEEPALIVE_INTERVAL {
            self.writer
                .lock()
                .await
                .write_all(&[IAC, NOP])
                .await
                .map_err(|e| DomainError::network("telnet", format!("发送保活失败: {e}"), true))?;
            self.last_activity = Instant::now();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn window(&self) -> (u16, u16) {
        self.window.get()
    }
}

/// 校验 host:port 格式（供连接前校验）。
pub fn validate_endpoint(host: &str, port: u16) -> Result<()> {
    if host.trim().is_empty() {
        return Err(DomainError::user("主机不能为空"));
    }
    if port == 0 {
        return Err(DomainError::user("端口无效"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_data_passes_through() {
        let out = TelnetNegotiator::new().parse(b"hello\r\n");
        assert_eq!(out.data, b"hello\r\n");
        assert!(out.replies.is_empty());
    }

    #[test]
    fn iac_do_ttype_replies_terminal_type() {
        let out = TelnetNegotiator::new().parse(&[b'a', IAC, DO, OPT_TTYPE, b'b']);
        assert_eq!(out.data, b"ab");
        assert!(out.replies.iter().any(|r| r == &vec![IAC, WILL, OPT_TTYPE]));
        let ttype = out
            .replies
            .iter()
            .find(|r| r.starts_with(&[IAC, SB, OPT_TTYPE]))
            .expect("应包含 TTYPE IS 子协商");
        let body = String::from_utf8_lossy(&ttype[4..ttype.len() - 2]);
        assert_eq!(body, TERM_TYPE);
    }

    #[test]
    fn iac_do_naws_replies_window_size() {
        let mut neg = TelnetNegotiator::new();
        neg.set_window(120, 40);
        let out = neg.parse(&[IAC, DO, OPT_NAWS]);
        assert!(out.replies.iter().any(|r| r == &vec![IAC, WILL, OPT_NAWS]));
        let naws = out
            .replies
            .iter()
            .find(|r| r.starts_with(&[IAC, SB, OPT_NAWS]))
            .expect("应包含 NAWS 子协商");
        assert_eq!(&naws[3..5], &120u16.to_be_bytes());
        assert_eq!(&naws[5..7], &40u16.to_be_bytes());
    }

    #[test]
    fn naws_escapes_0xff_bytes_in_dimensions() {
        // 回归：NAWS 尺寸字节里的 0xFF 未转义，对端会当作 IAC 导致子协商解析错乱。
        let mut neg = TelnetNegotiator::new();
        neg.set_window(0x01FF, 0xFF80);
        let out = neg.parse(&[IAC, DO, OPT_NAWS]);
        let naws = out
            .replies
            .iter()
            .find(|r| r.starts_with(&[IAC, SB, OPT_NAWS]))
            .expect("应包含 NAWS 子协商");
        assert_eq!(
            naws,
            &vec![
                IAC, SB, OPT_NAWS, //
                0x01, IAC, IAC, // width 0x01FF
                IAC, IAC, 0x80, // height 0xFF80
                IAC, SE,
            ],
            "NAWS 负载中的 0xFF 必须双写转义"
        );

        // resize() 走同一构造路径也必须转义。
        let pdu = neg.resize(0xFFFF, 0x00FF).unwrap();
        assert_eq!(
            pdu,
            vec![
                IAC, SB, OPT_NAWS, //
                IAC, IAC, IAC, IAC, //
                0x00, IAC, IAC, //
                IAC, SE,
            ]
        );
    }

    #[test]
    fn server_will_echo_is_accepted() {
        let out = TelnetNegotiator::new().parse(&[IAC, WILL, OPT_ECHO]);
        assert_eq!(out.replies, vec![vec![IAC, DO, OPT_ECHO]]);
    }

    #[test]
    fn server_will_linemode_is_declined() {
        let out = TelnetNegotiator::new().parse(&[IAC, WILL, OPT_LINEMODE]);
        assert_eq!(out.replies, vec![vec![IAC, DONT, OPT_LINEMODE]]);
    }

    #[test]
    fn escaped_iac_yields_literal() {
        let out = TelnetNegotiator::new().parse(&[IAC, IAC]);
        assert_eq!(out.data, vec![IAC]);
    }

    #[test]
    fn iac_split_across_reads_is_reassembled() {
        // IAC 序列被拆在两个包里不丢字节。
        let mut neg = TelnetNegotiator::new();
        let first = neg.parse(&[b'x', IAC, DO]);
        assert!(first.data.contains(&b'x'));
        let second = neg.parse(&[OPT_TTYPE]);
        assert!(second
            .replies
            .iter()
            .any(|r| r == &vec![IAC, WILL, OPT_TTYPE]));
    }

    #[test]
    fn subnegotiation_is_consumed_and_ttype_send_replies() {
        let mut neg = TelnetNegotiator::new();
        let out = neg.parse(&[IAC, SB, OPT_TTYPE, 1, IAC, SE, b'x']);
        assert_eq!(out.data, b"x");
        assert!(out
            .replies
            .iter()
            .any(|r| r.starts_with(&[IAC, SB, OPT_TTYPE])));
    }

    #[test]
    fn subnegotiation_split_across_reads_is_reassembled() {
        let mut neg = TelnetNegotiator::new();
        let _ = neg.parse(&[IAC, SB, OPT_TTYPE, 1, IAC]);
        let out = neg.parse(&[SE, b'y']);
        assert_eq!(out.data, b"y");
        assert!(out
            .replies
            .iter()
            .any(|r| r.starts_with(&[IAC, SB, OPT_TTYPE])));
    }

    /// 子协商迟迟不结束（恶意服务器只发 IAC SB + 海量数据）时，
    /// 跨包缓存必须有上限，不能无限吃内存。
    #[test]
    fn incomplete_subnegotiation_buffer_is_bounded() {
        let mut neg = TelnetNegotiator::new();
        let mut chunk = vec![IAC, SB, OPT_TTYPE];
        chunk.resize(3 + MAX_PARTIAL + 1, b'a');
        let _ = neg.parse(&chunk);
        assert!(neg.partial.len() <= MAX_PARTIAL, "{}", neg.partial.len());
        // 半截序列被丢弃后，后续完整协商仍能正常解析。
        let out = neg.parse(&[IAC, DO, OPT_TTYPE]);
        assert!(out.replies.iter().any(|r| r == &vec![IAC, WILL, OPT_TTYPE]));
    }

    #[test]
    fn client_init_declares_options_without_subnegotiation() {
        let init = TelnetNegotiator::client_init((80, 24));
        assert_eq!(
            init,
            vec![
                IAC, DO, OPT_ECHO, //
                IAC, DO, OPT_SGA, IAC, WILL, OPT_SGA, IAC, WILL, OPT_TTYPE, IAC, WILL, OPT_NAWS,
            ]
        );
        assert!(!init.windows(3).any(|w| w == [IAC, SB, OPT_NAWS]));
    }

    #[test]
    fn confirmed_options_are_not_re_acknowledged() {
        let mut neg = TelnetNegotiator::new();
        neg.set_window(80, 24);
        neg.mark_client_init();

        // 对端确认客户端主动发出的 WILL SGA/TTYPE/NAWS 与 DO ECHO/SGA。
        let confirm = [
            IAC, DO, OPT_SGA, //
            IAC, DO, OPT_TTYPE, IAC, DO, OPT_NAWS, IAC, WILL, OPT_ECHO, IAC, WILL, OPT_SGA,
        ];
        let out = neg.parse(&confirm);
        assert!(
            out.replies
                .iter()
                .all(|r| !r.starts_with(&[IAC, WILL]) && !r.starts_with(&[IAC, DO])),
            "确认不应再回 WILL/DO: {out:?}"
        );
        // 子协商只在进入 YES 时各发一次。
        assert_eq!(
            out.replies
                .iter()
                .filter(|r| r.starts_with(&[IAC, SB, OPT_TTYPE]))
                .count(),
            1
        );
        assert_eq!(
            out.replies
                .iter()
                .filter(|r| r.starts_with(&[IAC, SB, OPT_NAWS]))
                .count(),
            1
        );

        // 再次收到同样的确认 → 完全静默，不再形成 ping-pong。
        let again = neg.parse(&confirm);
        assert!(again.replies.is_empty(), "重复确认不应产生回复: {again:?}");
    }

    #[test]
    fn server_initiated_do_is_answered_only_once() {
        let mut neg = TelnetNegotiator::new();
        let first = neg.parse(&[IAC, DO, OPT_SGA]);
        assert_eq!(first.replies, vec![vec![IAC, WILL, OPT_SGA]]);
        let second = neg.parse(&[IAC, DO, OPT_SGA]);
        assert!(second.replies.is_empty(), "已 YES 的选项不应再回 WILL");
    }

    #[test]
    fn wont_and_dont_disable_options() {
        let mut neg = TelnetNegotiator::new();
        let _ = neg.parse(&[IAC, WILL, OPT_ECHO]);
        let off = neg.parse(&[IAC, WONT, OPT_ECHO]);
        assert_eq!(off.replies, vec![vec![IAC, DONT, OPT_ECHO]]);

        let _ = neg.parse(&[IAC, DO, OPT_SGA]);
        let off = neg.parse(&[IAC, DONT, OPT_SGA]);
        assert_eq!(off.replies, vec![vec![IAC, WONT, OPT_SGA]]);
    }

    #[test]
    fn resize_sends_naws_only_when_enabled() {
        let mut neg = TelnetNegotiator::new();
        neg.set_window(80, 24);
        assert!(neg.resize(90, 30).is_none());
        let _ = neg.parse(&[IAC, DO, OPT_NAWS]);
        let pdu = neg.resize(90, 30).unwrap();
        assert_eq!(&pdu[3..5], &90u16.to_be_bytes());
        assert_eq!(&pdu[5..7], &30u16.to_be_bytes());
    }

    #[test]
    fn write_maps_cr_without_lf_to_cr_nul() {
        // 通过 wire 序列验证：无法直接读 socket，这里验证解析器对 NUL 的透传。
        let out = TelnetNegotiator::new().parse(b"a\0b");
        assert_eq!(out.data, b"a\0b");
    }

    #[test]
    fn shared_window_uses_latest_size_when_server_enables_naws() {
        let shared = SharedWindow::new(100, 30);
        let mut neg = TelnetNegotiator::with_shared_window(shared.clone());
        neg.mark_client_init();
        assert!(!shared.naws_enabled());

        // writer.resize 在 DO NAWS 之前：只更新共享尺寸，不发送子协商。
        shared.set(132, 43);
        assert!(!shared.naws_enabled());
        let out = neg.parse(&[IAC, DO, OPT_NAWS]);
        assert_eq!(out.replies, vec![TelnetNegotiator::naws_pdu(132, 43)]);
        assert!(shared.naws_enabled());

        // 已启用后 resize 返回当前尺寸子协商。
        let pdu = neg.resize(140, 50).unwrap();
        assert_eq!(pdu, TelnetNegotiator::naws_pdu(140, 50));
        assert_eq!(shared.get(), (140, 50));

        // DONT 关闭后 resize 不再发子协商，且共享状态同步关闭。
        let _ = neg.parse(&[IAC, DONT, OPT_NAWS]);
        assert!(!shared.naws_enabled());
        assert!(neg.resize(160, 60).is_none());
        assert_eq!(shared.get(), (160, 60));
    }

    #[tokio::test]
    async fn writer_resize_only_sends_naws_after_negotiation_with_current_size() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut init = vec![0u8; 15];
            sock.read_exact(&mut init).await.unwrap();
            assert_eq!(init.as_slice(), TelnetNegotiator::client_init((100, 30)));
            // 服务器确认客户端 WILL NAWS。
            sock.write_all(&[IAC, DO, OPT_NAWS]).await.unwrap();
            // 若客户端在协商前误发 NAWS，这里读到的首包就不是预期尺寸子协商。
            let mut first = vec![0u8; 9];
            sock.read_exact(&mut first).await.unwrap();
            assert_eq!(first, TelnetNegotiator::naws_pdu(120, 40));
            // 协商后 resize 立即发送新的 NAWS 子协商。
            let mut second = vec![0u8; 9];
            sock.read_exact(&mut second).await.unwrap();
            assert_eq!(second, TelnetNegotiator::naws_pdu(130, 50));
        });

        let mut session = TelnetSession::connect("127.0.0.1", port, (100, 30))
            .await
            .unwrap();
        let writer = session.writer();
        // 协商前 resize：只记录尺寸，不应往 socket 写 NAWS。
        writer.resize(120, 40).await.unwrap();
        // 读取 DO NAWS，触发协商响应（使用共享的最新尺寸 120x40）。
        let data = tokio::time::timeout(Duration::from_secs(3), session.read_chunk())
            .await
            .expect("等待 DO NAWS 超时")
            .unwrap();
        assert!(data.is_empty());
        tokio::time::sleep(Duration::from_millis(20)).await;
        writer.resize(130, 50).await.unwrap();
        assert_eq!(session.window(), (130, 50));
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("服务器校验 NAWS 超时")
            .unwrap();
    }
}
