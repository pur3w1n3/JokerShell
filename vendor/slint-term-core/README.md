# slint-term-core

A headless terminal emulator. Keep one `Terminal` per connection, feed PTY or SSH bytes in order, and read the visible rows. The companion `slint-term-transport` crate provides SSH through its `ssh` feature and requires a `HostKeyVerifier`.

```toml
[dependencies]
slint-term-core = "=0.1.0-alpha.1"
```

```rust
use slint_term_core::{Terminal, TerminalSize};

fn main() {
    let mut terminal = Terminal::new(TerminalSize::new(80, 24));
    terminal.feed(b"hello\r\n");
    let line: String = terminal.row(0).into_iter().map(|cell| cell.text).collect();
    assert_eq!(line.trim_end(), "hello");
}
```

Requires Rust 1.97. Windows x64 is the tested platform for this preview. Linux CI, physical Microsoft Pinyin and cross-monitor DPI checks, and a multi-hour stress run are pending.

Original code is MIT OR Apache-2.0. Embedded FsTTY shell hook templates retain their MIT notice in LICENSE-MIT.
