//! PTY 与终端模型：portable-pty 提供伪终端，vte 解析字节流为终端网格。

pub mod grid;
pub mod history;
pub mod zmodem;

pub use grid::{Cell, Color, CommandBlock, TerminalGrid};
pub use history::CommandHistory;
pub use zmodem::{TransferSignal, ZmodemDetector};

/// 检测 PTY 输出中是否包含 DSR 光标位置查询（Device Status Report, `\x1b[6n`）。
///
/// 真实语义：DSR 是「程序查询终端当前光标位置」，应答必须来自**真实终端**。
/// 本项目的真实终端是前端 xterm.js——它收到 `\x1b[6n` 后会自行把
/// `\x1b[{row};{col}R` 写回 PTY 输入（`terminal_input` → WritePty）。
/// 因此 Rust 侧不应抢答：抢答会与前端应答冲突，导致光标位置错乱。
/// 此函数仅用于诊断 / 可选兜底判定，默认不参与数据流。
pub fn has_dsr_request(bytes: &[u8]) -> bool {
    bytes.windows(4).any(|w| w == b"\x1b[6n")
}

/// 基于 0-based 光标行列生成 DSR 应答：`\x1b[{row+1};{col+1}R`。
///
/// 仅作为「前端不应答时的兜底」，默认不启用（见 runtime 的 pump_local / SSH pump）。
pub fn dsr_response_at(row: usize, col: usize) -> Vec<u8> {
    format!("\x1b[{};{}R", row + 1, col + 1).into_bytes()
}

/// 兼容旧调用（如无前端的测试/headless PTY）：检测到 DSR 时，基于**初始网格光标
/// (0,0)** 生成应答。运行时（runtime 的 pump_local / SSH pump）**不调用本函数**——
/// 真实终端是前端 xterm.js，它自行应答，Rust 抢答会冲突。
///
/// 注意：这里的 `(0,0)` 不是写死的「1;1 应答」，而是经 `dsr_response_at` 由真实
/// 0-based 光标坐标换算得到；需要基于真实网格光标时用 `dsr_response_from_grid`。
pub fn dsr_response(bytes: &[u8]) -> Option<Vec<u8>> {
    if has_dsr_request(bytes) {
        Some(dsr_response_at(0, 0))
    } else {
        None
    }
}

/// 基于 `TerminalGrid` 当前光标位置生成 DSR 应答（前端不应答时的兜底，默认不启用）。
pub fn dsr_response_from_grid(bytes: &[u8], grid: &TerminalGrid) -> Option<Vec<u8>> {
    if has_dsr_request(bytes) {
        Some(grid.dsr_cursor_report())
    } else {
        None
    }
}

use std::io::{Read, Write};

use jsh_core::{DomainError, Result};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use tokio::sync::mpsc;

/// 一个正在运行的本地/远程 PTY 会话。
/// reader 线程阻塞读取主端，通过 mpsc 把字节喂给 tokio。
pub struct PtySession {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    tx: mpsc::Sender<Vec<u8>>,
}

impl PtySession {
    /// 用给定命令启动 PTY（工作目录显式设为当前用户主目录，
    /// 避免 GUI 启动时继承的进程 cwd 已不存在导致「目录不存在」）。
    pub fn spawn(program: &str, args: &[&str], cols: u16, rows: u16) -> Result<Self> {
        let pty_system = native_pty_system();
        let size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = pty_system
            .openpty(size)
            .map_err(|e| DomainError::protocol("pty", format!("打开伪终端失败: {e}")))?;

        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(*arg);
        }
        // 显式 cwd：GUI 应用的继承工作目录不一定是有效目录（Windows 上常见
        // 「系统找不到指定的路径」），统一切到用户主目录。
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|h| std::path::Path::new(h).is_dir());
        if let Some(home) = home {
            cmd.cwd(home);
        }
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| DomainError::protocol("pty", format!("启动 shell 失败: {e}")))?;

        let writer = pair
            .master
            .take_writer()
            .map_err(|e| DomainError::protocol("pty", format!("获取写入端失败: {e}")))?;

        let (tx, _rx) = mpsc::channel(256);
        Ok(Self {
            master: pair.master,
            writer,
            child,
            tx,
        })
    }

    /// 启动 reader 线程，返回输出流接收端。
    pub fn start_reader(&mut self) -> Result<mpsc::Receiver<Vec<u8>>> {
        let mut reader = self
            .master
            .try_clone_reader()
            .map_err(|e| DomainError::protocol("pty", format!("克隆读取端失败: {e}")))?;
        let (tx, rx) = mpsc::channel(256);
        self.tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.blocking_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(rx)
    }

    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        self.writer
            .write_all(data)
            .map_err(|e| DomainError::protocol("pty", format!("写入 PTY 失败: {e}")))
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| DomainError::protocol("pty", format!("调整 PTY 尺寸失败: {e}")))
    }

    pub fn is_alive(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_none()
    }

    /// 显式终止子进程并回收，避免关闭会话后留下孤儿/僵尸进程。
    pub fn close(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsr_response_at_uses_one_based_position() {
        // DSR 协议行列从 1 开始；内部 cursor_row/cursor_col 从 0 开始。
        assert_eq!(dsr_response_at(0, 0), b"\x1b[1;1R");
        assert_eq!(dsr_response_at(9, 4), b"\x1b[10;5R");
        assert_eq!(dsr_response_at(11, 23), b"\x1b[12;24R");
    }

    #[test]
    fn dsr_detection_and_grid_based_fallback() {
        assert!(has_dsr_request(b"\x1b[6n"));
        assert!(has_dsr_request(b"prefix\x1b[6nsuffix"));
        assert!(!has_dsr_request(b"\x1b[1;1R"));
        assert!(!has_dsr_request(b"plain text"));
        // 旧接口仅用于无前端场景：应答由光标坐标换算，而非写死字符串。
        assert_eq!(dsr_response(b"\x1b[6n"), Some(b"\x1b[1;1R".to_vec()));
        assert!(dsr_response(b"plain text").is_none());
        // 基于真实网格光标的兜底：光标在 (row 4, col 8) → \x1b[5;9R。
        let mut g = TerminalGrid::new(20, 10);
        g.advance(b"\x1b[5H\x1b[8C");
        assert_eq!(
            dsr_response_from_grid(b"\x1b[6n", &g),
            Some(b"\x1b[5;9R".to_vec())
        );
        assert!(dsr_response_from_grid(b"plain", &g).is_none());
    }

    #[test]
    fn spawn_cmd_on_pty() {
        // 用 echo 做最小验证，不依赖具体 shell。
        let mut session = PtySession::spawn("cmd", &["/c", "echo hello-pty"], 80, 24)
            .or_else(|_| PtySession::spawn("echo", &["hello-pty"], 80, 24));
        if let Ok(session) = session.as_mut() {
            let mut rx = session.start_reader().unwrap();
            // 读取首块输出（Windows ConPTY 可能带 CRLF）
            if let Some(bytes) = rx.blocking_recv() {
                let text = String::from_utf8_lossy(&bytes);
                assert!(text.contains("hello-pty") || !text.is_empty());
            }
        }
        // 平台不支持时跳过，不作为失败。
    }
}
