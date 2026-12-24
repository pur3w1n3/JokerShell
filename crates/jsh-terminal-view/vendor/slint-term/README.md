# slint-term

Embed a terminal viewport in a Slint window. This minimal host renders one line from a headless terminal. For interactive I/O, attach the binding to `Session::terminal` and route input to the same session. The [desktop example](https://github.com/359956085/slint_term/tree/main/examples/desktop) includes keyboard, IME, mouse, resizing and clipboard handling.

In a Rust 2024 binary project's Cargo.toml:

```toml
[dependencies]
slint-term = "=0.1.0-alpha.1"
slint = { version = "~1.19.0", default-features = false, features = ["std", "compat-1-2", "backend-winit", "renderer-femtovg"] }

[build-dependencies]
slint-build = "~1.19.0"
```

Register the packaged Slint library in `build.rs`:

```rust
fn main() {
    let path = std::env::var_os("DEP_SLINT_TERM_UI_UI").unwrap();
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths([("slint-term".into(), std::path::PathBuf::from(path))].into());
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
}
```

Create `ui/app.slint`:

```slint
import { TerminalView } from "@slint-term/terminal.slint";
export component App inherits Window {
    preferred-width: 640px;
    preferred-height: 432px;
    background: #080d11;
    in property <[image]> rows;
    TerminalView { bands: root.rows; }
}
```

In `src/main.rs`:

```rust
use slint::ComponentHandle;
use slint_term::{core::{Terminal, TerminalSize}, TerminalBinding};
use std::sync::{Arc, Mutex};
slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    let app = App::new()?;
    let term = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(80, 24))));
    term.lock().unwrap().feed(b"hello from slint-term");
    let mut binding = TerminalBinding::attach(term, |_| {});
    binding.refresh();
    app.set_rows(binding.model());
    app.run()
}
```

For SSH, enable the transport crate's `ssh` feature and provide a `HostKeyVerifier` or a trusted `PinnedHostKey` to `connect_ssh`.

Requires Rust 1.97. Windows x64 is the tested platform for this preview. Linux CI, physical Microsoft Pinyin and cross-monitor DPI checks, and a multi-hour stress run are pending.

Original widget code is MIT OR Apache-2.0. Bundled JetBrains Mono fonts are under SIL OFL 1.1 (fonts/OFL.txt). See THIRD-PARTY.md for the MIT palette notices. Slint has [separate licensing terms](https://slint.dev/pricing) for applications using its runtime.
