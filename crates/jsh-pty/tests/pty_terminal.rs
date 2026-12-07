//! 端到端（无真机）：本地 PTY 跑命令 → reader 线程 → vte 网格 → 纯文本。

use std::time::Duration;

use jsh_pty::{dsr_response, PtySession, TerminalGrid};

#[test]
fn pty_output_reaches_grid() {
    let (program, args): (&str, &[&str]) = if cfg!(windows) {
        ("cmd.exe", &["/c", "echo NEXATERM_PTY_OK"])
    } else {
        ("/bin/sh", &["-c", "echo NEXATERM_PTY_OK"])
    };
    let mut session = match PtySession::spawn(program, args, 80, 24) {
        Ok(s) => s,
        Err(_) => return, // 平台不支持时跳过
    };
    let mut rx = match session.start_reader() {
        Ok(r) => r,
        Err(_) => return,
    };

    let mut grid = TerminalGrid::new(80, 24);
    let start = std::time::Instant::now();
    let mut seen = false;
    let mut total = 0usize;
    while start.elapsed() < Duration::from_secs(5) {
        if let Ok(bytes) = rx.try_recv() {
            total += bytes.len();
            // 回应光标位置查询（ConPTY 启动交互式 shell 时必须）。
            if let Some(resp) = dsr_response(&bytes) {
                let _ = session.write(&resp);
            }
            grid.advance(&bytes);
        }
        if grid.to_plain_text().contains("NEXATERM_PTY_OK") {
            seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        seen,
        "PTY 输出未能在网格中出现，收到字节数={total}，网格内容:\n{}",
        grid.to_plain_text()
    );
}
