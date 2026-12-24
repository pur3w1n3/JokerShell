use super::*;
use slint::Model;
use std::rc::Rc;

fn buffer_text(lines: &[String]) -> String {
    lines.join("\n")
}

#[test]
fn utf8_split_across_feeds_and_chinese_double_width() {
    let mut s = TerminalSession::new(40, 6, 5000);
    let seq = "A中文e\u{301}\x1b[38;2;45;212;167mX\x1b[0m\x1b[6n";
    for byte in seq.as_bytes() {
        s.feed(&[*byte]);
    }
    assert_eq!(s.visible_lines()[0], "A中文e\u{301}X");
    {
        let t = s.terminal();
        let t = t.lock().unwrap();
        let row = t.row(0);
        assert_eq!(row[0].text, "A");
        assert_eq!(row[1].text, "中");
        assert_eq!(row[1].width, 2);
        assert_eq!(row[2].width, 0, "wide char spacer");
        assert_eq!(row[3].text, "文");
        assert_eq!(row[3].width, 2);
        assert_eq!(row[5].text, "e\u{301}");
        assert_eq!(row[6].text, "X");
        assert_eq!(row[6].fg, Ink::Rgb(45, 212, 167));
        assert_eq!(t.screen_cursor(), (7, 0));
    }
    let events = s.take_events();
    assert_eq!(
        events
            .iter()
            .filter_map(|e| e.as_write())
            .collect::<Vec<_>>(),
        vec![b"\x1b[1;8R".as_slice()]
    );
}

#[test]
fn palette_and_truecolor_cells() {
    let mut s = TerminalSession::with_view(30, 3, 5000);
    s.set_theme(TerminalTheme::joker_dark());
    s.feed_str("\x1b[31mR\x1b[38;2;45;212;167mT\x1b[0m");
    s.refresh();
    let row = {
        let t = s.terminal();
        let t = t.lock().unwrap();
        t.row(0)
    };
    // ANSI indexed colors stay indexed in cells; the renderer resolves them through the
    // active TerminalTheme palette (Joker Dark red = #f87171). Truecolor is literal.
    assert_eq!(row[0].fg, Ink::Indexed(1));
    assert_eq!(row[1].fg, Ink::Rgb(45, 212, 167));
    // Rendering the Joker Dark red cell produces red pixels in the row image.
    let binding = s.active_binding().unwrap();
    let img = binding
        .borrow()
        .model()
        .row_data(0)
        .unwrap()
        .to_rgba8()
        .unwrap();
    let has_reddish = img.as_bytes().chunks_exact(4).any(|px| {
        px[0] > 180 && px[0] > px[1].saturating_add(40) && px[0] > px[2].saturating_add(40)
    });
    assert!(
        has_reddish,
        "Joker Dark ANSI red should appear in rendered pixels"
    );
}

#[test]
fn dsr_events_and_write_dedup() {
    let mut s = TerminalSession::with_view(20, 4, 5000);
    s.focus(true);
    s.feed_str("\x1b[6n");
    // Inject an identical Action::Write through the binding in the same drain window as
    // the core DSR reply: it must be merged/deduplicated.
    {
        let binding = s.active_binding().unwrap();
        binding
            .borrow_mut()
            .key(Key::Text("\x1b[1;1R".into()), Modifiers::default());
    }
    let events = s.take_events();
    let writes: Vec<_> = events.iter().filter_map(|e| e.as_write()).collect();
    assert_eq!(writes, vec![b"\x1b[1;1R".as_slice()]);
    assert!(s.take_events().is_empty());

    // Repeated user key presses are never deduplicated.
    let first = s.handle_key(Key::Text("a".into()), Modifiers::default());
    let second = s.handle_key(Key::Text("a".into()), Modifiers::default());
    assert_eq!(first, vec![InputEvent::Write(b"a".to_vec())]);
    assert_eq!(second, vec![InputEvent::Write(b"a".to_vec())]);
    assert!(
        s.take_events().is_empty(),
        "handle_key drains its own actions"
    );
    let enter = s.handle_key(Key::Enter, Modifiers::default());
    assert_eq!(enter, vec![InputEvent::Write(b"\r".to_vec())]);
}

#[test]
fn alternate_screen_restores_primary_content() {
    let mut s = TerminalSession::new(40, 5, 5000);
    s.feed_str("主屏幕内容 primary\r\nsecond");
    let before = s.visible_text();
    s.feed_str("\x1b[?1049h\x1b[Heditor");
    assert!(s.terminal().lock().unwrap().alternate());
    assert!(s.visible_text().starts_with("editor"));
    s.feed_str("\x1b[?1049l");
    assert!(!s.terminal().lock().unwrap().alternate());
    assert_eq!(s.visible_text(), before);
}

#[test]
fn search_next_prev_wrap_jump_highlight_and_options() {
    let mut s = TerminalSession::new(40, 6, 1000);
    for i in 0..30 {
        s.feed_str(&format!("line {i:02} needle\r\n"));
    }
    let results = s.search("needle", SearchOptions::default());
    assert_eq!(results.matches.len(), 30);
    assert!(!results.truncated);
    assert!(results.matches.iter().filter(|m| m.in_scrollback).count() > 0);
    assert!(s.terminal().lock().unwrap().history_lines() > 0);

    let first = s.next_match().unwrap();
    assert_eq!(first.line, 0);
    assert_eq!(first.col, 8);
    assert_eq!(first.width, 6);
    // Oldest history line is scrolled to the top.
    assert!(s.terminal().lock().unwrap().offset() > 0);
    let highlights = s.search_highlights();
    assert!(
        highlights
            .iter()
            .any(|h| { h.row == 0 && h.col == 8 && h.width == 6 && h.active })
    );
    let second = s.next_match().unwrap();
    assert_eq!(second.line, 1);
    let back = s.prev_match().unwrap();
    assert_eq!(back.line, 0);

    // Wrapping: prev from first goes to the last match (on the live screen / bottom rows).
    s.clear_search();
    let _ = s.search("needle", SearchOptions::default());
    let _ = s.next_match();
    let wrapped = s.prev_match().unwrap();
    assert_eq!(wrapped.line, 29);
    assert!(!wrapped.in_scrollback);
    let next_wrap = s.next_match().unwrap();
    assert_eq!(next_wrap.line, 0);

    // Options: case sensitive and whole word.
    let cs = s.search(
        "NEEDLE",
        SearchOptions {
            case_sensitive: true,
            ..Default::default()
        },
    );
    assert!(cs.matches.is_empty());
    let ww = s.search(
        "need",
        SearchOptions {
            whole_word: true,
            ..Default::default()
        },
    );
    assert!(ww.matches.is_empty());
    let ww_ok = s.search(
        "needle",
        SearchOptions {
            whole_word: true,
            ..Default::default()
        },
    );
    assert_eq!(ww_ok.matches.len(), 30);
    // max_results truncation flag.
    let limited = s.search(
        "line",
        SearchOptions {
            max_results: Some(5),
            ..Default::default()
        },
    );
    assert_eq!(limited.matches.len(), 5);
    assert!(limited.truncated);

    // Feed invalidates search matches.
    s.feed_str("\r\nneedle again");
    assert_eq!(s.search_match_count(), 0);
    assert!(s.next_match().is_none());
}

#[test]
fn history_limit_pool_truncation_and_clamping() {
    assert_eq!(
        TerminalSession::new(20, 4, 1).history_limit(),
        MIN_HISTORY_LINES
    );
    assert_eq!(
        TerminalSession::new(20, 4, 999_999).history_limit(),
        MAX_HISTORY_LINES
    );

    let mut s = TerminalSession::new(20, 4, 1000);
    let data: String = (0..1500).map(|i| format!("L{i:04}\r\n")).collect();
    s.feed(data.as_bytes());
    assert_eq!(s.upstream_history_lines(), 1000);
    assert_eq!(s.archived_lines(), 0);
    assert_eq!(s.history_lines(), 1000);
    let status = s.history_status();
    assert!(!status.beyond_upstream);
    assert_eq!(status.upstream_lines, 1000);
    assert_eq!(status.total_lines, 1000);
    let events = s.take_events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, HostEvent::HistoryTruncated)),
        "pool truncation must emit HistoryTruncated, got {events:?}"
    );

    // Reducing the limit trims upstream immediately and is clamped at 100.
    assert_eq!(s.set_history_limit(100), 100);
    assert!(s.history_lines() <= 100);
    assert_eq!(s.set_history_limit(1000), 1000);
    assert!(s.history_lines() <= 1000);
}

#[test]
fn history_beyond_10k_renders_natively_via_vendored_cap() {
    assert_eq!(DEFAULT_HISTORY_LINES, 5000);
    assert_eq!(
        TerminalSession::new(20, 4, DEFAULT_HISTORY_LINES).history_limit(),
        5000
    );
    assert_eq!(UPSTREAM_HISTORY_CAP, MAX_HISTORY_LINES);
    let mut s = TerminalSession::with_view(20, 4, 20_000);
    let data: String = (0..12_000).map(|i| format!("L{i:05}\r\n")).collect();
    s.feed(data.as_bytes());

    // 宿主补丁把原生上限提升到 100_000；20000 上限下全部历史留在原生回滚缓冲里。
    let upstream = s.upstream_history_lines();
    assert!(upstream > 10_000, "upstream={upstream}");
    assert_eq!(s.archived_lines(), 0);
    assert_eq!(s.history_lines(), upstream);
    let status = s.history_status();
    assert!(!status.beyond_upstream);
    assert_eq!(status.upstream_capacity, MAX_HISTORY_LINES);
    assert_eq!(status.archived_lines, 0);
    assert_eq!(status.archive_capacity, 0);
    assert_eq!(status.total_lines, upstream);
    assert!(!status.archive_gap);

    // 搜索最旧行：不再是宿主归档，而是原生可滚动历史。
    let old = s.search("L00000", SearchOptions::default());
    assert!(!old.matches.is_empty());
    assert!(old.matches.iter().all(|m| !m.in_archive));
    let first = s.next_match().unwrap();
    assert!(!first.in_archive);
    assert_eq!(first.line, 0);
    assert!(s.terminal().lock().unwrap().offset() > 10_000);
    let lines = s.visible_lines();
    assert_eq!(lines[0], "L00000", "最旧行可原生滚动到视口顶部");
    let recent = s.search("L11999", SearchOptions::default());
    assert!(recent.matches.iter().any(|m| !m.in_archive));

    // 100000 上限仍是原生上限内，归档容量保持 0。
    assert_eq!(s.set_history_limit(100_000), MAX_HISTORY_LINES);
    assert_eq!(s.history_status().archive_capacity, 0);
    assert_eq!(s.history_status().upstream_capacity, 100_000);
    // 降低上限立即裁剪原生回滚（10500 行仍超过旧的 10000 上限）。
    assert_eq!(s.set_history_limit(10_500), 10_500);
    assert_eq!(s.archived_lines(), 0);
    let trimmed = s.upstream_history_lines();
    assert!(trimmed > 10_000 && trimmed <= 10_500, "trimmed={trimmed}");
    assert_eq!(s.history_lines(), trimmed);
    // 降到 10000 以下由字节预算池裁剪原生回滚。
    assert_eq!(s.set_history_limit(500), 500);
    assert_eq!(s.archived_lines(), 0);
    assert!(s.upstream_history_lines() <= 500);
    assert_eq!(s.history_lines(), s.upstream_history_lines());

    // Clear 同时清空屏幕与原生回滚。
    assert_eq!(
        s.search("L00000", SearchOptions::default()).matches.len(),
        0
    );
    s.clear();
    assert_eq!(s.history_lines(), 0);
    assert_eq!(s.archived_lines(), 0);
    assert!(!s.visible_text().contains("L1"));
}

#[test]
fn fit_resize_dpi_rebuild_and_zoom() {
    let mut s = TerminalSession::new_with_binding(40, 8, 5000);
    let first = s.fit(800.0, 400.0, 1.0);
    assert!(first.applied);
    assert!(first.resized);
    assert!(
        !first.dpi_changed,
        "initial scale matches the session default 1.0"
    );
    assert_eq!((first.cols, first.rows), s.size());
    assert!(first.cols > 40 && first.rows > 8);
    let events = s.take_events();
    let resizes: Vec<(u16, u16)> = events
        .iter()
        .filter_map(|e| match e {
            HostEvent::Resize { cols, rows } => Some((*cols, *rows)),
            _ => None,
        })
        .collect();
    assert_eq!(resizes.last().copied(), Some((first.cols, first.rows)));

    // Repeating the same fit does not emit another resize.
    let again = s.fit(800.0, 400.0, 1.0);
    assert!(!again.resized);
    assert!(!again.dpi_changed);
    assert!(
        !s.take_events()
            .iter()
            .any(|e| matches!(e, HostEvent::Resize { .. }))
    );

    // DPI change rebuilds row images at the new physical resolution.
    let binding = s.active_binding().unwrap();
    let raster1 = binding
        .borrow()
        .model()
        .row_data(0)
        .unwrap()
        .to_rgba8()
        .unwrap();
    let dpi = s.fit(800.0, 400.0, 2.0);
    assert!(dpi.dpi_changed);
    let raster2 = binding
        .borrow()
        .model()
        .row_data(0)
        .unwrap()
        .to_rgba8()
        .unwrap();
    assert!(
        raster2.width() > raster1.width() && raster2.height() > raster1.height(),
        "DPI rebuild should raise raster size: {:?} -> {:?}",
        raster1.size(),
        raster2.size()
    );
    assert!((dpi.cell_width - first.cell_width).abs() < 2.0);
    assert!((dpi.cell_height - first.cell_height).abs() < 2.0);
    assert_eq!(s.scale_factor(), 2.0);

    // Font zoom clamps to 8..=28 and refits the layout.
    s.set_scale_factor(1.0);
    let before_height = s.snapshot().cell_height;
    assert_eq!(s.zoom_in(), 14.0);
    assert!(s.snapshot().cell_height > before_height);
    assert_eq!(s.zoom_out(), 13.0);
    assert_eq!(s.set_font_size(100.0), MAX_FONT_SIZE);
    assert_eq!(s.set_font_size(1.0), MIN_FONT_SIZE);
    assert_eq!(s.reset_zoom(), DEFAULT_FONT_SIZE);
}

#[test]
fn focus_ime_preedit_and_commit() {
    let mut s = TerminalSession::with_view(30, 4, 5000);
    s.focus(true);
    assert!(s.is_focused());
    s.update_preedit("zhong");
    assert_eq!(s.preedit(), "zhong");
    assert_eq!(s.snapshot().preedit, "zhong");
    // Keys are ignored while composing.
    assert!(
        s.handle_key(Key::Text("z".into()), Modifiers::default())
            .is_empty()
    );
    s.commit_ime("中文");
    assert_eq!(s.preedit(), "");
    let events = s.take_events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, HostEvent::Write(bytes) if bytes == "中文".as_bytes()))
    );
    // Commit text is sent to the transport; screen content updates when the PTY echoes.
    s.feed_str("中文");
    assert_eq!(s.visible_lines()[0], "中文");

    // Window losing focus clears preedit and rejects commits.
    s.update_preedit("abc");
    s.window_focus(false);
    assert_eq!(s.preedit(), "");
    assert!(!s.is_focused());
    s.commit_ime("ignored");
    assert!(s.take_events().is_empty());
    s.update_preedit("ignored");
    assert_eq!(s.preedit(), "");
    s.window_focus(true);
    s.update_preedit("x");
    assert_eq!(s.preedit(), "x");

    // Explicit unfocus also clears composition.
    s.focus(false);
    assert_eq!(s.preedit(), "");
    s.commit_ime("ignored2");
    assert!(s.take_events().is_empty());
    assert!(!s.visible_text().contains("ignored2"));
}

#[test]
fn unique_binding_detach_releases_rows_and_attach_restores() {
    let mut s = TerminalSession::new_with_binding(24, 4, 5000);
    s.feed_str("first line\r\n第二行");
    s.refresh();
    assert_eq!(s.visible_lines()[0], "first line");
    let old = s.active_binding().unwrap();
    old.borrow_mut().focus(true);
    assert!(s.is_focused());
    assert_eq!(old.borrow().model().row_count(), 4);

    // Binding a new view to the same core invalidates the old binding.
    s.attach();
    let new = s.active_binding().unwrap();
    assert!(!Rc::ptr_eq(&old, &new));
    assert_eq!(old.borrow_mut().refresh(), 0);
    assert!(!old.borrow().is_focused());
    assert_eq!(old.borrow().model().row_count(), 0);
    assert_eq!(
        old.borrow().render_cache_stats(),
        slint_term::CacheStats::default()
    );
    // Stale handle cannot inject events into the new session.
    old.borrow_mut()
        .key(Key::Text("x".into()), Modifiers::default());
    assert!(s.take_events().is_empty());

    // New binding refreshes and shows the retained core content.
    s.refresh();
    assert!(s.snapshot().rows.row_count() == 4);
    assert_eq!(s.visible_lines()[0], "first line");
    let active_model = new.borrow().model();

    // Detaching hides the view, releases row images/caches, and keeps the core alive.
    assert!(s.detach());
    assert!(!s.is_view_attached());
    assert!(s.active_binding().is_none());
    assert_eq!(active_model.row_count(), 0);
    assert_eq!(
        new.borrow().render_cache_stats(),
        slint_term::CacheStats::default()
    );
    s.feed_str("\r\ndetached_ok");
    assert!(s.visible_text().contains("detached_ok"));

    // Re-attaching restores the retained screen content and row images.
    assert!(s.attach());
    s.refresh();
    let restored = s.active_binding().unwrap();
    assert_eq!(restored.borrow().model().row_count(), 4);
    assert_eq!(s.visible_lines()[0], "first line");
    assert!(s.visible_text().contains("detached_ok"));
}

#[test]
fn mouse_selection_clipboard_copy_paste_and_ime_render_smoke() {
    let mut s = TerminalSession::with_view(40, 5, 5000);
    let clip = MemoryClipboard::new("");
    s.set_clipboard(clip.clone());
    s.feed_str("A中文 test");
    s.refresh();
    let (cw, ch) = {
        let b = s.active_binding().unwrap();
        let b = b.borrow();
        b.cell_size()
    };
    assert!(cw > 0.0 && ch > 0.0);
    s.pointer(
        0.0,
        0.0,
        MouseAction::Press,
        Button::Left,
        Modifiers::default(),
    );
    s.motion(4.5 * cw, 0.0);
    s.pointer(
        4.5 * cw,
        0.0,
        MouseAction::Release,
        Button::Left,
        Modifiers::default(),
    );
    assert_eq!(s.selected_text().as_deref(), Some("A中文"));

    // Default Ctrl+C with active selection copies to clipboard and clears selection;
    // a subsequent Ctrl+C with no selection sends SIGINT (\x03) to the PTY.
    s.focus(true);
    let ctrl = Modifiers {
        ctrl: true,
        ..Default::default()
    };
    let copy_ev = s.handle_key(Key::Text("c".into()), ctrl);
    assert!(copy_ev.is_empty());
    assert_eq!(clip.text(), "A中文");
    assert!(s.selected_text().is_none());

    let sigint_ev = s.handle_key(Key::Text("c".into()), ctrl);
    assert_eq!(sigint_ev, vec![InputEvent::Write(vec![0x03])]);

    // Double-click selects word; triple-click selects whole line.
    s.pointer(
        6.2 * cw,
        0.0,
        MouseAction::Press,
        Button::Left,
        Modifiers::default(),
    );
    s.pointer(
        6.2 * cw,
        0.0,
        MouseAction::Release,
        Button::Left,
        Modifiers::default(),
    );
    s.pointer(
        6.2 * cw,
        0.0,
        MouseAction::Press,
        Button::Left,
        Modifiers::default(),
    );
    s.pointer(
        6.2 * cw,
        0.0,
        MouseAction::Release,
        Button::Left,
        Modifiers::default(),
    );
    assert_eq!(s.selected_text().as_deref(), Some("test"));
    s.pointer(
        6.2 * cw,
        0.0,
        MouseAction::Press,
        Button::Left,
        Modifiers::default(),
    );
    s.pointer(
        6.2 * cw,
        0.0,
        MouseAction::Release,
        Button::Left,
        Modifiers::default(),
    );
    assert_eq!(s.selected_text().as_deref(), Some("A中文 test"));
    s.clear_selection();

    // Ctrl+V pastes through the configured clipboard provider with bracketed paste.
    s.feed_str("\x1b[?2004h");
    let pasted = s.handle_key(Key::Text("v".into()), ctrl);
    assert_eq!(
        pasted,
        vec![InputEvent::Write(
            "\x1b[200~A中文\x1b[201~".as_bytes().to_vec()
        )]
    );

    // Explicit copy returns selected text and updates the clipboard.
    s.select_all();
    let selected = s.copy_selection().unwrap();
    assert!(selected.contains("A中文"));
    assert_eq!(clip.text(), selected);

    // Explicit paste_text / encode_paste (host multiline confirmation path).
    assert_eq!(
        s.encode_paste("a\nb"),
        "\x1b[200~a\rb\x1b[201~".as_bytes().to_vec()
    );
    assert_eq!(
        s.paste_text("x\ny"),
        vec![InputEvent::Write(
            "\x1b[200~x\ry\x1b[201~".as_bytes().to_vec()
        )]
    );
    assert_eq!(paste_line_count("a\nb\r\nc"), 3);
    assert!(needs_multiline_paste_confirm("a\nb"));
    assert!(!needs_multiline_paste_confirm("a"));

    // Rendering Chinese text produces non-background pixels on that row while a blank row
    // stays background-filled (verifies CJK fallback rendering path, not just cell data).
    let render = TerminalSession::new_with_binding(20, 3, 5000);
    let mut render = render;
    render.set_theme(TerminalTheme::joker_dark());
    render.feed_str("\x1b[1;36m中文渲染\x1b[0m\r\nsecond line");
    render.refresh();
    let binding = render.active_binding().unwrap();
    let b = binding.borrow();
    let model = b.model();
    let row0 = model.row_data(0).unwrap().to_rgba8().unwrap();
    let row2 = model.row_data(2).unwrap().to_rgba8().unwrap();
    let bg = [0x0a_u8, 0x0e, 0x13];
    let count_non_bg = |buf: &slint::SharedPixelBuffer<slint::Rgba8Pixel>| {
        buf.as_bytes()
            .chunks_exact(4)
            .filter(|px| px[0] != bg[0] || px[1] != bg[1] || px[2] != bg[2])
            .count()
    };
    let text_pixels = count_non_bg(&row0);
    let blank_pixels = count_non_bg(&row2);
    assert!(
        text_pixels > 200,
        "CJK row rendered too few pixels: {text_pixels}"
    );
    assert_eq!(blank_pixels, 0, "blank row should be pure background");
    assert_eq!(row0.height(), (b.cell_size().1 * 1.0).round() as u32);
}

#[test]
fn theme_palette_is_applied_to_renderer_snapshot() {
    let mut s = TerminalSession::with_view(20, 3, 5000);
    s.set_theme(TerminalTheme::from_id("dracula").unwrap());
    s.feed_str("hello");
    s.refresh();
    assert_eq!(s.theme().id, "dracula");
    assert_eq!(s.snapshot().text_color, 0xf8f8f2);
    s.set_theme_by_id("nord");
    assert_eq!(s.theme().id, "nord");
    assert_eq!(s.snapshot().text_color, 0xd8dee9);
}

#[test]
fn snapshot_and_demo_window_properties_roundtrip() {
    // Headless session snapshot has no rows.
    let headless = TerminalSession::new(20, 3, 5000);
    assert_eq!(headless.snapshot().rows.row_count(), 0);
    assert_eq!(headless.snapshot().cell_width, 0.0);

    let mut s = TerminalSession::with_view(20, 3, 5000);
    s.feed_str("demo 中文");
    s.refresh();
    let snap = s.snapshot();
    assert_eq!(snap.rows.row_count(), 3);
    assert!(snap.cell_width > 0.0 && snap.cell_height > 0.0);
    assert_eq!(snap.history_lines, 0);
    // d e m o (4) + space (1) + 中 (2) + 文 (2) = 9 cells.
    assert_eq!(snap.cursor_col, 9);
    assert_eq!(snap.cursor_row, 0);
    let text = buffer_text(&s.visible_lines());
    assert!(text.contains("demo 中文"));
}

fn pixel_at(image: &slint::SharedPixelBuffer<slint::Rgba8Pixel>, x: usize, y: usize) -> [u8; 4] {
    let width = image.width() as usize;
    let i = (y * width + x) * 4;
    let bytes = image.as_bytes();
    [bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]
}

fn row_image(s: &TerminalSession, row: usize) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
    let binding = s.active_binding().unwrap();
    binding
        .borrow()
        .model()
        .row_data(row)
        .unwrap()
        .to_rgba8()
        .unwrap()
}

fn count_color(image: &slint::SharedPixelBuffer<slint::Rgba8Pixel>, color: [u8; 4]) -> usize {
    image
        .as_bytes()
        .chunks_exact(4)
        .filter(|px| px[0] == color[0] && px[1] == color[1] && px[2] == color[2])
        .count()
}

#[test]
fn line_height_changes_cell_geometry_fit_and_pty_resize() {
    let mut s = TerminalSession::with_view(80, 24, 5000);
    s.set_theme(TerminalTheme::joker_dark());
    // Hide cursor so glyph pixel geometry is isolated from the cursor overlay.
    s.feed_str("\x1b[?25lMg");
    let first = s.fit(800.0, 400.0, 1.0);
    let base = s.snapshot();
    assert!((base.cell_width - 8.0).abs() < 0.01, "base cw={}", base.cell_width);
    assert!((base.cell_height - 18.0).abs() < 0.01, "base ch={}", base.cell_height);
    let base_cols = s.size().0;
    let base_rows = s.size().1;
    assert_eq!((first.cols, first.rows), (base_cols, base_rows));
    assert_eq!(base_rows, (400.0f32 / 18.0).floor() as u16);
    assert_eq!(base_cols, ((800.0f32 - 8.0) / 8.0).floor() as u16);
    assert_eq!(row_image(&s, 0).height(), 18);
    let _ = s.take_events();

    // 2.0 = 1.6x the default 1.25 line height: 13 * 1.38 * 1.6 = 28.7 -> 29 px.
    assert_eq!(s.set_line_height(2.0), 2.0);
    let tall = s.snapshot();
    assert!((tall.cell_width - base.cell_width).abs() < 0.01);
    assert!(
        (tall.cell_height - 29.0).abs() < 0.01,
        "lineHeight 2.0 cell_height={}",
        tall.cell_height
    );
    let (cols2, rows2) = s.size();
    assert_eq!(cols2, base_cols);
    assert_eq!(rows2, (400.0f32 / 29.0).floor() as u16);
    assert!(rows2 < base_rows);
    assert_eq!(row_image(&s, 0).height(), 29);
    let events = s.take_events();
    assert!(
        events.iter().any(|e| matches!(
            e,
            HostEvent::Resize { cols, rows } if *cols == cols2 && *rows == rows2
        )),
        "line-height change must resize the PTY to the new grid: {events:?}"
    );
    // Glyphs are vertically centered inside the taller cell: top ink moves down.
    let top_ink = |s: &TerminalSession| {
        let img = row_image(s, 0);
        let bg = [0x0a_u8, 0x0e, 0x13];
        let width = img.width() as usize;
        (0..img.height() as usize)
            .find(|&y| {
                (0..width).any(|x| {
                    let p = pixel_at(&img, x, y);
                    p[0] != bg[0] || p[1] != bg[1] || p[2] != bg[2]
                })
            })
            .unwrap_or(0)
    };
    let base_top = top_ink(&s);
    s.set_line_height(1.25);
    assert_eq!(row_image(&s, 0).height(), 18);
    let normal_top = top_ink(&s);
    s.set_line_height(2.0);
    let tall_top = top_ink(&s);
    assert!(
        tall_top > normal_top,
        "line-height should center glyphs: normal top={normal_top}, tall top={tall_top}"
    );
    let _ = base_top;

    // 1.0 = 0.8x default: 13 * 1.38 * 0.8 = 14.35 -> 14 px, more rows.
    assert_eq!(s.set_line_height(1.0), 1.0);
    let compact = s.snapshot();
    assert!((compact.cell_height - 14.0).abs() < 0.01);
    let (_, rows_compact) = s.size();
    assert_eq!(rows_compact, (400.0f32 / 14.0).floor() as u16);
    assert!(rows_compact > base_rows);
    assert_eq!(row_image(&s, 0).height(), 14);
    let _ = s.take_events();

    // Font size 18 with lineHeight 1.25 / 2.0: 18*1.38=24.84->25, *1.6=39.74->40.
    s.set_line_height(1.25);
    s.set_font_size(18.0);
    assert!((s.snapshot().cell_height - 25.0).abs() < 0.01);
    s.set_line_height(2.0);
    assert!((s.snapshot().cell_height - 40.0).abs() < 0.01);
    // Changing font size after line-height keeps the configured ratio: 14*1.38*1.6=30.9->31.
    s.set_font_size(14.0);
    assert!((s.snapshot().cell_height - 31.0).abs() < 0.01);

    // DPI 1.5: physical row height is 13*1.5*1.38*1.6=43.056 -> 43, logical = 43/1.5.
    s.set_font_size(13.0);
    s.set_line_height(2.0);
    s.fit(800.0, 400.0, 1.5);
    let dpi = s.snapshot();
    assert!((dpi.cell_height - 43.0 / 1.5).abs() < 0.01, "dpi ch={}", dpi.cell_height);
    assert_eq!(row_image(&s, 0).height(), 43);
    let (_, rows_dpi) = s.size();
    assert_eq!(rows_dpi, (400.0f32 / (43.0 / 1.5)).floor() as u16);
}

#[test]
fn cursor_styles_render_block_bar_underline_with_theme_color() {
    let mut s = TerminalSession::with_view(8, 2, 5000);
    s.set_theme(TerminalTheme::joker_dark());
    s.focus(true);
    s.refresh();
    let (cw, ch) = {
        let b = s.active_binding().unwrap();
        let b = b.borrow();
        b.cell_size()
    };
    let (cw, ch) = (cw.round() as usize, ch.round() as usize);
    assert!(cw >= 4 && ch >= 10);
    let bg = [0x0a_u8, 0x0e, 0x13];
    let cursor = [0x2d_u8, 0xd4, 0xa7]; // Joker Dark theme cursor #2dd4a7
    assert_eq!(s.cursor_style(), CursorStyle::Block);
    assert!(s.cursor_blink());

    // Block: fills the whole cursor cell.
    s.set_cursor_style(CursorStyle::Block);
    s.refresh();
    let img = row_image(&s, 0);
    assert_eq!(img.height() as usize, ch);
    assert_eq!(pixel_at(&img, cw / 2, ch / 2), [cursor[0], cursor[1], cursor[2], 255]);
    assert_eq!(pixel_at(&img, 0, 0), [cursor[0], cursor[1], cursor[2], 255]);
    assert_eq!(count_color(&img, [cursor[0], cursor[1], cursor[2], 255]), cw * ch);

    // Bar (xterm cursorWidth=2 at scale 1): left 2px of the cell, full height.
    s.set_cursor_style_id("bar");
    assert_eq!(s.cursor_style(), CursorStyle::Bar);
    s.refresh();
    assert_eq!(
        s.terminal().lock().unwrap().cursor().unwrap().kind,
        CursorKind::Beam
    );
    let img = row_image(&s, 0);
    assert_eq!(pixel_at(&img, 0, 0), [cursor[0], cursor[1], cursor[2], 255]);
    assert_eq!(pixel_at(&img, 1, ch - 1), [cursor[0], cursor[1], cursor[2], 255]);
    assert_eq!(pixel_at(&img, 2, ch / 2), [bg[0], bg[1], bg[2], 255]);
    assert_eq!(pixel_at(&img, cw - 1, ch / 2), [bg[0], bg[1], bg[2], 255]);
    assert_eq!(count_color(&img, [cursor[0], cursor[1], cursor[2], 255]), 2 * ch);

    // Underline: bottom 2px across the cursor cell width.
    s.set_cursor_style_id("underline");
    assert_eq!(s.cursor_style(), CursorStyle::Underline);
    s.refresh();
    assert_eq!(
        s.terminal().lock().unwrap().cursor().unwrap().kind,
        CursorKind::Underline
    );
    let img = row_image(&s, 0);
    assert_eq!(pixel_at(&img, 0, 0), [bg[0], bg[1], bg[2], 255]);
    assert_eq!(pixel_at(&img, cw / 2, ch - 3), [bg[0], bg[1], bg[2], 255]);
    assert_eq!(pixel_at(&img, cw / 2, ch - 2), [cursor[0], cursor[1], cursor[2], 255]);
    assert_eq!(pixel_at(&img, cw / 2, ch - 1), [cursor[0], cursor[1], cursor[2], 255]);
    assert_eq!(count_color(&img, [cursor[0], cursor[1], cursor[2], 255]), cw * 2);

    // Inactive terminal uses the old xterm cursorInactiveStyle="outline" (hollow block).
    s.focus(false);
    s.refresh();
    let img = row_image(&s, 0);
    assert_eq!(pixel_at(&img, 0, 0), [cursor[0], cursor[1], cursor[2], 255]);
    assert_eq!(pixel_at(&img, cw / 2, ch / 2), [bg[0], bg[1], bg[2], 255]);

    // Clamping / parsing and DECSCUSR override clearing.
    assert_eq!(s.set_line_height(9.0), MAX_LINE_HEIGHT);
    assert_eq!(s.set_line_height(0.1), MIN_LINE_HEIGHT);
    assert_eq!(s.set_line_height(f32::NAN), DEFAULT_LINE_HEIGHT);
    assert_eq!(CursorStyle::from_id("bar"), CursorStyle::Bar);
    assert_eq!(CursorStyle::from_id("underline"), CursorStyle::Underline);
    assert_eq!(CursorStyle::from_id("bogus"), CursorStyle::Block);
    s.set_cursor_style_id("block");
    s.feed_str("\x1b[5 q"); // app requests blinking bar via DECSCUSR
    assert_eq!(
        s.terminal().lock().unwrap().cursor().unwrap().kind,
        CursorKind::Beam
    );
    s.set_cursor_style_id("underline");
    assert_eq!(
        s.terminal().lock().unwrap().cursor().unwrap().kind,
        CursorKind::Underline
    );
}

#[test]
fn cursor_blink_toggles_when_focused() {
    let mut s = TerminalSession::with_view(6, 2, 5000);
    s.set_theme(TerminalTheme::joker_dark());
    s.focus(true);
    s.refresh();
    let cursor = [0x2d_u8, 0xd4, 0xa7, 255];
    assert!(count_color(&row_image(&s, 0), cursor) > 0, "cursor visible initially");
    std::thread::sleep(std::time::Duration::from_millis(560));
    s.refresh();
    assert_eq!(count_color(&row_image(&s, 0), cursor), 0, "cursor hidden on blink-off phase");
    std::thread::sleep(std::time::Duration::from_millis(560));
    s.refresh();
    assert!(count_color(&row_image(&s, 0), cursor) > 0, "cursor visible on blink-on phase");
}

#[test]
fn line_height_and_cursor_style_survive_detach_attach() {
    let mut s = TerminalSession::new_with_binding(30, 5, 5000);
    s.feed_str("abc");
    s.set_line_height(1.5);
    s.set_cursor_style_id("underline");
    s.fit(500.0, 300.0, 1.0);
    let before = s.snapshot();
    let size_before = s.size();
    assert!((before.cell_height - 22.0).abs() < 0.01, "1.5 -> 13*1.38*1.2=21.5->22");
    assert_eq!(row_image(&s, 0).height(), 22);

    assert!(s.detach());
    assert!(s.attach());
    s.refresh();
    let after = s.snapshot();
    assert!((after.cell_height - before.cell_height).abs() < 0.01);
    assert_eq!(s.size(), size_before);
    assert_eq!(s.line_height(), 1.5);
    assert_eq!(s.cursor_style(), CursorStyle::Underline);
    assert_eq!(
        s.terminal().lock().unwrap().cursor().unwrap().kind,
        CursorKind::Underline
    );
    assert_eq!(row_image(&s, 0).height(), 22);
}
