//! Standalone Slint window demo for jsh-terminal-view.
//!
//! Shows Chinese text, colored log lines, theme colors, search with highlights,
//! IME preedit/commit wiring, scrollback and a live status bar.
//!
//! Run with:
//!   cargo run --manifest-path crates/jsh-terminal-view/Cargo.toml --example demo
//! Optional flags for headless screenshot verification:
//!   cargo run ... --example demo -- --screenshot out.png --quit-after 1200

use jsh_terminal_view::{
    HostEvent, SearchOptions, Shortcut, TerminalDemoWindow, TerminalSession, TerminalTheme,
    install_window_input,
};
use slint::{ComponentHandle, Timer, TimerMode};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

const TOP_BAR: f32 = 42.0;
const BOTTOM_BAR: f32 = 26.0;

const HEADER: &str = concat!(
    "\x1b[1;36mJokerShell 原生终端预览\x1b[0m  ·  slint-term 0.1.0-alpha.3  ·  Joker Dark\r\n",
    "\x1b[32mdeploy@prod-web-01\x1b[0m:\x1b[34m~\x1b[0m$ ls -lh\r\n",
    "drwxr-xr-x  2 deploy staff 4.0K Dec 21 10:24 \x1b[34m项目文档/\x1b[0m\r\n",
    "-rw-r--r--  1 deploy staff  36K Dec 21 10:24 \x1b[36m运行日志.txt\x1b[0m\r\n",
    "-rwxr-xr-x  1 deploy staff 1.2M Dec 21 10:24 \x1b[32mdeploy.sh\x1b[0m\r\n",
    "中英文对齐: |中文测试|ABCDEFGH|  e\u{301} → ✓ ──┬── 繁體中文 日本語\r\n\r\n",
);

fn demo_payload() -> String {
    let mut data = String::from(HEADER);
    for i in 0..36 {
        data.push_str(&format!(
            "\x1b[32mINFO\x1b[0m  运行日志 {i:02} | 连接到 prod-web-01，同步中文日志内容 sample output\r\n"
        ));
    }
    data.push_str(concat!(
        "\r\n\x1b[32m[ OK ]\x1b[0m 连接成功    \x1b[33m[ WARN ]\x1b[0m 缓存不足    \x1b[31m[ ERROR ]\x1b[0m 请求超时\r\n",
        "\x1b[33m日志级别\x1b[0m: INFO  ·  Ctrl+F 搜索 / Ctrl+± 缩放 / Ctrl+Shift+V 粘贴\r\n",
        "\x1b[32mdeploy@prod-web-01\x1b[0m:\x1b[34m~\x1b[0m$ ",
    ));
    data
}

fn update_status(ui: &TerminalDemoWindow, session: &TerminalSession) {
    let (cols, rows) = session.size();
    let status = session.history_status();
    let offset = session
        .active_binding()
        .map(|b| b.borrow().history().1)
        .unwrap_or(0);
    ui.set_status_text(
        format!(
            "{cols}×{rows} · {:.0}px · 历史 {}/{} +归档{} · 回滚 {} · 主题 {}",
            session.font_size(),
            status.total_lines,
            status.requested_limit,
            status.archived_lines,
            offset,
            session.theme().id
        )
        .into(),
    );
    ui.set_theme_name(session.theme().name.as_str().into());
    ui.set_text_color(slint::Color::from_rgb_u8(
        ((session.theme().foreground >> 16) & 0xff) as u8,
        ((session.theme().foreground >> 8) & 0xff) as u8,
        (session.theme().foreground & 0xff) as u8,
    ));
}

fn update_search_result(ui: &TerminalDemoWindow, session: &TerminalSession) {
    let total = session.search_match_count();
    let text = if total == 0 {
        "无匹配".to_owned()
    } else if let Some(index) = session.active_match_index() {
        format!("{}/{}", index + 1, total)
    } else {
        format!("{total} 处")
    };
    ui.set_search_result(text.into());
}

/// Demo transport loopback: mimic a shell echoing printable input so typing and IME
/// commit are visible without spawning a PTY.
fn process_events(ui: &TerminalDemoWindow, session: &Rc<RefCell<TerminalSession>>) {
    for _ in 0..4 {
        let events = session.borrow_mut().take_events();
        if events.is_empty() {
            break;
        }
        for event in events {
            match event {
                HostEvent::Write(bytes) => {
                    if bytes.iter().any(|b| *b == 0x1b) {
                        continue;
                    }
                    let mut s = session.borrow_mut();
                    if bytes == b"\x03" {
                        s.feed(b"^C\r\n");
                    } else if bytes == b"\r" {
                        s.feed(b"\r\n");
                    } else if bytes
                        .iter()
                        .all(|b| *b == b'\r' || *b == b'\n' || *b >= 0x20)
                    {
                        s.feed(&bytes);
                    }
                }
                HostEvent::Shortcut(Shortcut::HistorySearch) => {
                    ui.set_search_open(true);
                }
                HostEvent::Error(error) => {
                    ui.set_status_text(format!("错误: {error}").into());
                }
                _ => {}
            }
        }
    }
}

fn save_snapshot(ui: &TerminalDemoWindow, path: &str) -> Result<(), String> {
    let image = ui
        .window()
        .take_snapshot()
        .map_err(|e| format!("take_snapshot: {e}"))?;
    let file = std::fs::File::create(path).map_err(|e| format!("create {path}: {e}"))?;
    let mut encoder = png::Encoder::new(file, image.width(), image.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("png header: {e}"))?;
    writer
        .write_image_data(image.as_bytes())
        .map_err(|e| format!("png data: {e}"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut screenshot: Option<String> = None;
    let mut quit_after: Option<u64> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--screenshot" if i + 1 < args.len() => {
                screenshot = Some(args[i + 1].clone());
                i += 2;
            }
            "--quit-after" if i + 1 < args.len() => {
                quit_after = args[i + 1].parse().ok();
                i += 2;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    let renderer =
        std::env::var("JSH_TERMINAL_RENDERER").unwrap_or_else(|_| "skia-software".to_owned());
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(renderer.into())
        .select()
        .expect("select winit backend");

    let mut session = TerminalSession::new_with_binding(100, 30, 5000);
    session.set_theme(TerminalTheme::joker_dark());
    session.feed(demo_payload().as_bytes());
    let session = Rc::new(RefCell::new(session));

    let ui = TerminalDemoWindow::new().expect("create window");
    ui.set_search_open(true);
    ui.set_search_text("日志".into());

    // Wire Slint callbacks to the session.
    {
        let s = session.clone();
        ui.on_term_pointer(move |x, y, event| {
            s.borrow_mut().on_pointer(x, y, &event);
        });
    }
    {
        let s = session.clone();
        ui.on_term_motion(move |x, y| {
            s.borrow_mut().motion(x, y);
        });
    }
    {
        let s = session.clone();
        ui.on_term_wheel(move |x, y, delta, modifiers| {
            s.borrow_mut().on_wheel(x, y, delta, &modifiers);
        });
    }
    {
        let s = session.clone();
        ui.on_term_scroll_to(move |fraction| {
            s.borrow_mut().scroll_to(fraction);
        });
    }
    {
        let s = session.clone();
        ui.on_term_focus_changed(move |focused| {
            s.borrow_mut().focus(focused);
        });
    }
    {
        let s = session.clone();
        let weak = ui.as_weak();
        ui.on_search_changed(move |text| {
            let mut session = s.borrow_mut();
            if text.is_empty() {
                session.clear_search();
            } else {
                session.search(text.as_str(), SearchOptions::default());
            }
            drop(session);
            if let Some(ui) = weak.upgrade() {
                update_search_result(&ui, &s.borrow());
            }
        });
    }
    {
        let s = session.clone();
        let weak = ui.as_weak();
        ui.on_search_next(move || {
            let matched = s.borrow_mut().next_match();
            if let Some(ui) = weak.upgrade() {
                if let Some(m) = matched {
                    if m.in_archive {
                        ui.set_search_result("匹配在宿主归档（超出上游 10000 行渲染窗口）".into());
                    }
                    update_search_result(&ui, &s.borrow());
                }
            }
        });
    }
    {
        let s = session.clone();
        let weak = ui.as_weak();
        ui.on_search_prev(move || {
            let matched = s.borrow_mut().prev_match();
            if let Some(ui) = weak.upgrade() {
                if let Some(m) = matched {
                    if m.in_archive {
                        ui.set_search_result("匹配在宿主归档（超出上游 10000 行渲染窗口）".into());
                    }
                    update_search_result(&ui, &s.borrow());
                }
            }
        });
    }
    {
        let s = session.clone();
        let weak = ui.as_weak();
        ui.on_search_close(move || {
            s.borrow_mut().clear_search();
            if let Some(ui) = weak.upgrade() {
                ui.set_search_open(false);
                ui.set_search_result("".into());
                ui.invoke_focus_terminal();
            }
        });
    }

    // Window keyboard + IME input through slint-term's winit bridge.
    install_window_input(ui.window(), session.clone());
    ui.show().expect("show window");

    // Initial fit + present.
    let scale = ui.window().scale_factor();
    let size = ui.window().size();
    let logical_w = size.width as f32 / scale;
    let logical_h = size.height as f32 / scale;
    session.borrow_mut().fit(
        logical_w,
        (logical_h - TOP_BAR - BOTTOM_BAR).max(1.0),
        scale,
    );
    process_events(&ui, &session);
    {
        let mut s = session.borrow_mut();
        // Fit/reflow invalidates search positions, so start the demo search after the
        // initial fit and jump to the first match.
        let _ = s.search("日志", SearchOptions::default());
        let _ = s.next_match();
        s.present_demo(&ui);
        s.position_ime(ui.window(), (0.0, TOP_BAR));
        update_status(&ui, &s);
        update_search_result(&ui, &s);
    }

    // UI tick: handle resize/DPI, present model, update status.
    let timer = Timer::default();
    {
        let session = session.clone();
        let weak = ui.as_weak();
        let mut last_layout: Option<(f32, f32, f32)> = None;
        timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let scale = ui.window().scale_factor();
            let size = ui.window().size();
            let logical_w = size.width as f32 / scale;
            let logical_h = size.height as f32 / scale;
            let term_h = (logical_h - TOP_BAR - BOTTOM_BAR).max(1.0);
            let need_fit = match last_layout {
                None => true,
                Some((w, h, s)) => {
                    (w - logical_w).abs() > 0.5
                        || (h - term_h).abs() > 0.5
                        || (s - scale).abs() > 0.001
                }
            };
            if need_fit {
                last_layout = Some((logical_w, term_h, scale));
                session.borrow_mut().fit(logical_w, term_h, scale);
            }
            process_events(&ui, &session);
            let mut s = session.borrow_mut();
            s.present_demo(&ui);
            s.position_ime(ui.window(), (0.0, TOP_BAR));
            update_status(&ui, &s);
        });
    }

    if let Some(path) = screenshot {
        let weak = ui.as_weak();
        let path = path.clone();
        Timer::single_shot(Duration::from_millis(550), move || {
            if let Some(ui) = weak.upgrade() {
                match save_snapshot(&ui, &path) {
                    Ok(()) => println!("screenshot: {path}"),
                    Err(error) => {
                        eprintln!("screenshot failed: {error}");
                        std::process::exit(3);
                    }
                }
            }
        });
        if quit_after.is_none() {
            quit_after = Some(850);
        }
    }
    if let Some(ms) = quit_after {
        Timer::single_shot(Duration::from_millis(ms), move || {
            let _ = slint::quit_event_loop();
        });
    }

    slint::run_event_loop().expect("run event loop");
    drop(timer);
}
