use slint_term_core::*;
fn term() -> Terminal {
    Terminal::new(TerminalSize::new(16, 3))
}
fn line(t: &Terminal, y: usize) -> String {
    t.row(y)
        .into_iter()
        .filter(|c| c.width > 0)
        .map(|c| c.text)
        .collect::<String>()
        .trim_end()
        .to_owned()
}
#[test]
fn every_split_preserves_cells_and_event_order() {
    let trace =
        "中文e\u{301}\x1b[31mR\x1b[0m\x1b]633;B\x07\x1b]633;E;ls\x1b\\\x1b]133;C\x07\x1b[6n";
    let mut expected = term();
    expected.feed(trace.as_bytes());
    let events = expected.drain_events().collect::<Vec<_>>();
    assert!(events.contains(&TerminalEvent::Command("ls".into())));
    for i in 0..=trace.len() {
        let mut t = term();
        t.feed(&trace.as_bytes()[..i]);
        t.feed(&trace.as_bytes()[i..]);
        assert_eq!(t.row(0), expected.row(0));
        assert_eq!(t.drain_events().collect::<Vec<_>>(), events, "split {i}");
    }
}
#[test]
fn split_utf8_keeps_the_following_ascii_character() {
    let mut t = term();
    t.feed(&[0xc3]);
    t.feed(&[0xa2, b'e', 0xcc, 0x81]);
    assert_eq!(line(&t, 0), "âe\u{301}");
}
#[test]
fn clipboard_permissions_strict_decoding_cancel_and_oversize() {
    let mut t = term();
    for active in [false, true] {
        for allow in [false, true] {
            t.set_active(active);
            t.allow_remote_clipboard(allow);
            t.feed(b"\x1b]52;;5Lit\x07");
            assert_eq!(t.drain_events().count(), usize::from(active && allow));
        }
    }
    for frame in [
        b"\x1b]52;p;YQ==\x07".as_slice(),
        b"\x1b]52;c;Y!==\x07",
        b"\x1b]52;c;/w==\x07",
        b"\x1b]52;c;YQ==\x18",
        b"\x1b]52;c;YQ==\x1b[0m",
        b"\x1b]52;c;\x07",
    ] {
        t.feed(frame);
        assert_eq!(t.drain_events().count(), 0);
    }
    t.feed(b"\x1b]52;c;");
    for _ in 0..400 {
        t.feed(&[b'Y'; 4096]);
    }
    t.feed(b"\x07ok");
    assert_eq!(line(&t, 0), "ok");
    assert_eq!(t.drain_events().count(), 0);
    t.feed(b"\x1b]52;c;?\x1b\\");
    assert_eq!(
        t.drain_events().next(),
        Some(TerminalEvent::Write(b"\x1b]52;c;\x07".to_vec()))
    );
}
#[test]
fn observed_title_preserves_upstream_semantics_and_colors_follow_theme() {
    let mut t = term();
    t.observe_osc(2, true);
    t.set_palette([0x445566; 16], 0x112233, 0, 0);
    t.feed(b"\x1b]2;document\x07\x1b]10;?\x07");
    let events = t.drain_events().collect::<Vec<_>>();
    assert!(events.contains(&TerminalEvent::Title("document".into())));
    assert!(events.contains(&TerminalEvent::Osc(2, "document".into())));
    assert!(events.iter().any(|e|matches!(e,TerminalEvent::Write(b) if String::from_utf8_lossy(b).contains("1111/2222/3333"))));
}
#[test]
fn private_token_validation_dedup_and_restore() {
    let mut t = term();
    let token = "abcdef0123456789abcdef0123456789";
    assert!(t.integration().set_managed_token(token));
    let frame = |token: &str| format!("\x1b]777;fstty-command:{token}:bHM=\x07");
    t.feed(frame("other").as_bytes());
    t.feed(frame(token).as_bytes());
    t.detach(HistoryPool::shared());
    t.attach();
    t.feed(frame(token).as_bytes());
    assert_eq!(
        t.drain_events()
            .filter(|e| matches!(e, TerminalEvent::Command(_)))
            .count(),
        1
    );
    t.feed(b"\x1b]7;file://host/a%20b\x07");
    assert!(
        t.drain_events()
            .any(|e| e == TerminalEvent::Directory("/a b".into()))
    );
}
#[test]
fn hook_activation_and_local_history_follow_the_session() {
    use fstty::{LocalHistory, Shell};
    let mut t = term();
    let token = "a987654321abcdef0987654321abcdef";
    let bytes = t.integration().activate(Shell::Bash, token).unwrap();
    assert!(bytes.ends_with(b"\r"));
    assert!(
        String::from_utf8(bytes)
            .unwrap()
            .contains("__fstty_cwd_a987654321abcdef")
    );
    t.detach(HistoryPool::shared());
    t.attach();
    assert!(t.integration().activate(Shell::Bash, token).is_none());
    t.reset();
    t.feed(b"\x1b]633;P;HasRichCommandDetection=True\x07");
    assert!(t.integration().activate(Shell::Zsh, token).is_none());
    let local = "abcdef12-abcd-abcd-abcd-abcdefabcdef";
    assert!(t.integration().set_local_token(local));
    t.feed(
        format!(
            "\x1b]777;fstty-global:{local}:input:clear\x07\x1b]777;fstty-global:invalid:execute\x07"
        )
        .as_bytes(),
    );
    assert_eq!(
        t.drain_events()
            .filter_map(|e| if let TerminalEvent::LocalHistory(event) = e {
                Some(event)
            } else {
                None
            })
            .collect::<Vec<_>>(),
        [LocalHistory::ClearBinding]
    );
}
#[test]
fn detached_parser_alternate_screen_and_budget() {
    let mut t = term();
    let pool = HistoryPool::new(1100, 1500);
    t.feed(b"prompt\x1b[?1049h\x1b[Hmy editor\x1b]777;part");
    t.detach(pool.clone());
    t.feed(b"ial\x07");
    t.attach();
    assert!(t.alternate());
    assert_eq!(line(&t, 0), "my editor");
    assert!(
        t.drain_events()
            .any(|e| e == TerminalEvent::Osc(777, "partial".into()))
    );
    t.feed(b"\x1b[?1049l");
    assert_eq!(line(&t, 0), "prompt");
    t.detach(pool.clone());
    let mut other = term();
    other.detach(pool.clone());
    for _ in 0..20 {
        t.feed(b"old\r\n");
        other.feed(b"other\r\n");
    }
    assert!(pool.reserved_bytes() <= 1500);
    assert!(t.history_lines() < 17);
    assert!(
        t.drain_events()
            .any(|e| e == TerminalEvent::HistoryTruncated)
    );
    drop(t);
    drop(other);
    assert_eq!(pool.reserved_bytes(), 0);
}
#[test]
fn detached_scrollback_charges_combining_characters_and_link_payloads() {
    let mut t = term();
    let pool = HistoryPool::new(4096, 4096);
    let expensive = format!(
        "\x1b]8;;https://example.test/{}\x1b\\A{}\x1b]8;;\x1b\\\r\n",
        "x".repeat(2048),
        "\u{301}".repeat(800)
    );
    t.feed(expensive.as_bytes());
    t.feed(b"b\r\nc\r\nd");
    assert_eq!(t.history_lines(), 1);
    t.feed(b"\x1b[?1049h");
    t.detach(pool.clone());
    t.feed(b"\x1b[?1049l");
    assert_eq!(t.history_lines(), 0);
    assert_eq!(line(&t, 2), "d");
    assert!(
        t.drain_events()
            .any(|e| e == TerminalEvent::HistoryTruncated)
    );
}

#[test]
fn alternate_resize_reflows_and_trims_the_inactive_primary_budget() {
    let mut t = Terminal::new(TerminalSize::new(40, 6));
    for _ in 0..70 {
        t.feed("中文 e\u{301} long wrapped contents\r\n".as_bytes());
    }
    t.feed(b"\x1b[?1049h\x1b[HVIM");
    let pool = HistoryPool::new(16 << 10, 32 << 10);
    t.detach(pool.clone());
    for (cols, rows) in [(12, 3), (100, 8), (17, 5), (40, 6)] {
        t.resize(TerminalSize::new(cols, rows));
        assert!(t.alternate());
        assert!(line(&t, 0).starts_with("VIM"));
        assert!(pool.reserved_bytes() <= 16 << 10);
    }
    t.feed(b"\x1b[?1049l");
    assert!(t.history_lines() < 70);
    assert!(pool.reserved_bytes() <= 16 << 10);
    assert!(
        t.drain_events()
            .any(|e| e == TerminalEvent::HistoryTruncated)
    );
    t.reset();
    assert_eq!(pool.reserved_bytes(), 0);
}
#[test]
fn mouse_sequence_switch_during_drag_and_shift_override() {
    let mut t = term();
    for (seq, mode) in [
        (b"\x1b[?9h".as_slice(), MouseMode::X10),
        (b"\x1b[?1000h", MouseMode::Click),
        (b"\x1b[?1002h", MouseMode::Drag),
        (b"\x1b[?1003h", MouseMode::Motion),
    ] {
        t.feed(seq);
        assert_eq!(t.mouse_mode(), mode);
    }
    t.feed(b"\x1b[?1006h");
    let mut event = MouseInput {
        action: MouseAction::Move,
        button: Button::Right,
        col: 4,
        row: 1,
        modifiers: Default::default(),
    };
    assert_eq!(t.mouse_input(event).unwrap(), b"\x1b[<34;5;2M");
    event.action = MouseAction::Release;
    assert_eq!(t.mouse_input(event).unwrap(), b"\x1b[<2;5;2m");
    event.modifiers.shift = true;
    assert_eq!(t.mouse_input(event), None);
    assert_eq!(
        t.key(
            Key::Text("c".into()),
            Modifiers {
                ctrl: true,
                ..Default::default()
            }
        ),
        vec![3]
    );
}
#[test]
fn decoration_survives_reflow_and_does_not_change_selection() {
    let mut t = term();
    t.feed(b"hello world\r\n");
    let mark = t.decorate(0, 6..11, Ink::Indexed(4)).unwrap();
    t.resize(TerminalSize::new(8, 3));
    assert_eq!(t.row(0)[6].fg, Ink::Indexed(4));
    assert_eq!(t.row(1)[0].fg, Ink::Indexed(4));
    t.select((0, 0), (2, 1));
    assert_eq!(t.selection().as_deref(), Some("hello world"));
    t.remove_decoration(mark);
    assert_eq!(t.row(0)[6].fg, Ink::Foreground);
}
#[test]
fn evicted_decoration_never_colors_recycled_identical_text() {
    let mut t = Terminal::new(TerminalSize::new(12, 3));
    t.feed(b"same text\r\n");
    t.decorate(0, 0..9, Ink::Indexed(3)).unwrap();
    t.feed(&b"same text\r\n".repeat(20_050));
    for row in 0..3 {
        assert!(t.row(row).iter().all(|c| c.fg == Ink::Foreground));
    }
    t.scroll(10_000);
    for row in 0..3 {
        assert!(t.row(row).iter().all(|c| c.fg == Ink::Foreground));
    }
}
#[test]
fn primary_decoration_survives_alternate_screen_resize() {
    let mut t = Terminal::new(TerminalSize::new(16, 4));
    t.feed(b"hello world\r\nprompt");
    t.decorate(0, 6..11, Ink::Indexed(4)).unwrap();
    t.feed(b"\x1b[?1049h\x1b[HVIM");
    t.resize(TerminalSize::new(8, 4));
    t.feed(b"\x1b[?1049l");
    t.scroll(1);
    assert_eq!(t.row(0)[6].fg, Ink::Indexed(4));
    assert_eq!(t.row(1)[0].fg, Ink::Indexed(4));
    t.select((0, 0), (2, 1));
    assert_eq!(t.selection().as_deref(), Some("hello world"));
}
#[test]
fn synchronized_output_preserves_hook_and_alternate_screen_order() {
    let token = "12345678-1234-1234-1234-123456789abc";
    let bytes = format!(
        "\x1b[?02026h\x1b]777;fstty-highlight:{token}:ready\x07\x1b]777;fstty-highlight:{token}:execute\x07WARN: message\r\nprompt\x1b[?01049hVIM\x1b[?2026l"
    );
    for split in 0..=bytes.len() {
        let mut t = Terminal::new(TerminalSize::new(16, 4));
        t.integration().set_local_token(token);
        t.feed(&bytes.as_bytes()[..split]);
        t.feed(&bytes.as_bytes()[split..]);
        assert!(t.alternate());
        t.detach(slint_term_core::HistoryPool::new(16 << 10, 32 << 10));
        t.resize(TerminalSize::new(8, 4));
        t.feed(b"\x1b[?2026;1049l");
        assert!(!t.alternate());
        assert!(t.sync_deadline().is_none());
        t.scroll(1);
        assert_eq!(t.row(0)[0].fg, Ink::Indexed(3), "split {split}");
        assert_eq!(t.row(1)[0].fg, Ink::Indexed(3));
    }
}
#[test]
fn local_highlight_ansi_and_progress() {
    let mut t = Terminal::new(TerminalSize::new(40, 6));
    let token = "12345678-1234-1234-1234-123456789abc";
    t.integration().set_local_token(token);
    let trace = format!(
        "\x1b]777;fstty-highlight:{token}:ready\x07\x1b]777;fstty-highlight:{token}:execute\x07WARN: hello\r\n\x1b[35mERROR: own\x1b[0m\r\nprogress\rERROR: changed\r\n"
    );
    for b in trace.bytes() {
        t.feed(&[b]);
    }
    assert_eq!(t.row(0)[0].fg, Ink::Indexed(3));
    assert_eq!(t.row(1)[0].fg, Ink::Indexed(5));
    assert_eq!(t.row(2)[0].fg, Ink::Foreground);
}
#[test]
fn random_chunking_and_control_strings() {
    let trace=b"\x1b[31m12\x1b]777;ok\x1b\\\r\n\x1bPq\x1b]777;embedded\x07\x1b\\\x1b]52;c;bad\x18\x1b[6nX";
    let mut base = term();
    base.feed(trace);
    let events = base.drain_events().collect::<Vec<_>>();
    for seed in 1_u32..128 {
        let mut v = seed;
        let mut t = term();
        let mut pos = 0;
        while pos < trace.len() {
            v = v.wrapping_mul(1664525).wrapping_add(1013904223);
            let end = (pos + (v as usize % 9) + 1).min(trace.len());
            t.feed(&trace[pos..end]);
            pos = end;
        }
        assert_eq!(t.row(0), base.row(0));
        assert_eq!(t.drain_events().collect::<Vec<_>>(), events);
    }
}

#[test]
fn mutated_byte_streams_are_packet_independent() {
    let samples: &[&[u8]] = &[
        b"\x1b[?1049h",
        b"\x1b[?1049l",
        b"\x1b[6n",
        b"\x1b]777;ok\x07",
        b"\x1b]52;c;YQ==\x1b\\",
        b"\xef\xbf\xbd",
        b"\x1bPxy\x1b\\",
        "e\u{301}中文".as_bytes(),
        b"\x18\x1a\r\n",
        b"\x1b[?1002h",
        b"\x1b[22;7H",
    ];
    let mut state = 0xa13b3c2fu32;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as usize
    };
    for case in 0..768 {
        let mut bytes = Vec::new();
        for _ in 0..24 {
            let token = samples[next() % samples.len()];
            match next() % 7 {
                0 => bytes.extend_from_slice(&token[..next() % token.len()]),
                1 => bytes.push(next() as u8),
                _ => bytes.extend_from_slice(token),
            }
        }
        let mut bulk = term();
        bulk.feed(&bytes);
        let mut packet = term();
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let (chunk, tail) = rest.split_at((1 + next() % 11).min(rest.len()));
            packet.feed(chunk);
            rest = tail;
        }
        for y in 0..3 {
            assert_eq!(bulk.row(y), packet.row(y), "case {case}");
        }
        assert_eq!(
            bulk.screen_cursor(),
            packet.screen_cursor(),
            "case {case}: {bytes:02x?}"
        );
        assert_eq!(bulk.mouse_mode(), packet.mouse_mode());
        assert_eq!(
            bulk.drain_events().collect::<Vec<_>>(),
            packet.drain_events().collect::<Vec<_>>(),
            "case {case}"
        );
    }
}

#[test]
fn cmd_and_powershell_directory_highlight_ends_after_unrelated_output() {
    let mut t = Terminal::new(TerminalSize::new(80, 12));
    let token = "abcdabcd-1234-1234-1234-00000000abcd";
    t.integration().set_local_token(token);
    t.feed(
        format!(
            "\x1b]777;fstty-highlight:{token}:ready\x07\x1b]777;fstty-highlight:{token}:execute\x07"
        )
        .as_bytes(),
    );
    let dir = "2026/11/17  10:56  <DIR>     文件夹";
    t.feed(format!("Directory of C:\\src\r\n{dir}\r\nunrelated\r\n{dir}\r\nDirectory: C:\\src\r\nMode LastWriteTime Length Name\r\nd---- 2026/11/17 10:56 Child\r\n").as_bytes());
    assert!(
        t.row(1)
            .iter()
            .any(|c| c.text == "文" && c.fg == Ink::Indexed(4))
    );
    assert!(t.row(3).iter().all(|c| c.fg == Ink::Foreground));
    assert!(
        t.row(6)
            .iter()
            .any(|c| c.text == "C" && c.fg == Ink::Indexed(4))
    );
}

#[test]
fn guarded_shell_activation_waits_for_prompt_and_authenticates_split_ready_ack() {
    use fstty::Shell;
    let token = "0123456789abcdef0123456789abcdef";
    let trace = format!("\x1b]777;fstty-ready:{token}\x07");
    for split in 0..=trace.len() {
        let mut t = term();
        assert!(
            t.integration()
                .activate_at_prompt(Shell::Bash, token)
                .is_none()
        );
        t.feed(b"\x1b]133;A\x07");
        assert!(!t.shell_state().prompt_ready);
        t.feed(b"\x1b]133;B\x07");
        assert!(t.shell_state().prompt_ready);
        assert!(
            t.integration()
                .activate_at_prompt(Shell::Bash, token)
                .is_some()
        );
        t.feed(b"\x1b]777;fstty-ready:wrong\x07");
        assert!(!t.shell_state().managed_ready);
        t.feed(&trace.as_bytes()[..split]);
        t.feed(&trace.as_bytes()[split..]);
        assert!(t.shell_state().managed_ready);
        t.detach(HistoryPool::shared());
        t.attach();
        assert!(t.shell_state().managed_ready);
        assert!(
            t.integration()
                .activate_at_prompt(Shell::Bash, token)
                .is_none()
        );
    }
}
#[test]
fn busy_or_native_shell_cannot_be_activated_by_a_stale_prompt() {
    use fstty::Shell;
    let token = "0123456789abcdef0123456789abcdef";
    let mut t = term();
    t.feed(b"\x1b]133;B\x07\x1b]133;C\x07");
    assert!(
        t.integration()
            .activate_at_prompt(Shell::Zsh, token)
            .is_none()
    );
    t.feed(b"\x1b]633;B\x07");
    assert!(t.shell_state().native_commands);
    assert!(
        t.integration()
            .activate_at_prompt(Shell::Zsh, token)
            .is_none()
    );
}

#[test]
fn persistent_budget_survives_view_rebind_and_keeps_latest_output() {
    let pool = HistoryPool::new(8 << 10, 16 << 10);
    let ignored = HistoryPool::new(0, 0);
    let mut t = term();
    t.set_history_pool(pool.clone());
    t.attach();
    for i in 0..100 {
        t.feed(format!("row-{i:03}\r\n").as_bytes());
    }
    let bytes = t.history_bytes();
    assert!(bytes > 0 && bytes <= 8 << 10);
    assert!(t.history_lines() < 97);
    assert_eq!(pool.reserved_bytes(), bytes);
    assert_eq!(
        t.drain_events()
            .filter(|e| *e == TerminalEvent::HistoryTruncated)
            .count(),
        1
    );
    for _ in 0..3 {
        t.detach(ignored.clone());
        assert_eq!(t.history_bytes(), bytes);
        t.attach();
        assert_eq!(t.history_bytes(), bytes);
    }
    assert_eq!(ignored.reserved_bytes(), 0);
    t.feed(b"latest\r\n");
    assert_eq!(line(&t, 1), "latest");
    assert!(
        !t.drain_events()
            .any(|e| e == TerminalEvent::HistoryTruncated)
    );
    drop(t);
    assert_eq!(pool.reserved_bytes(), 0);
}
#[test]
fn persistent_pool_counts_all_attached_sessions_and_reuses_released_capacity() {
    let pool = HistoryPool::new(16 << 10, 20 << 10);
    let mut a = term();
    let mut b = term();
    for t in [&mut a, &mut b] {
        t.set_history_pool(pool.clone());
        t.attach();
    }
    for _ in 0..120 {
        a.feed(b"first\r\n");
        b.feed(b"second\r\n");
    }
    assert_eq!(pool.reserved_bytes(), a.history_bytes() + b.history_bytes());
    assert!(pool.reserved_bytes() <= 20 << 10);
    assert!(a.history_bytes() <= 16 << 10 && b.history_bytes() <= 16 << 10);
    let before = b.history_bytes();
    drop(a);
    for _ in 0..100 {
        b.feed(b"later\r\n");
    }
    assert!(b.history_bytes() > before);
    assert_eq!(pool.reserved_bytes(), b.history_bytes());
    let replacement = HistoryPool::new(1024, 2048);
    b.set_history_pool(replacement.clone());
    assert_eq!(pool.reserved_bytes(), 0);
    assert!(b.history_bytes() <= 1024);
    assert_eq!(replacement.reserved_bytes(), b.history_bytes());
    b.reset();
    assert_eq!(replacement.reserved_bytes(), 0);
}
#[test]
fn persistent_budget_tracks_hidden_primary_reflow_and_keeps_protocol_alive() {
    let pool = HistoryPool::new(12 << 10, 12 << 10);
    let mut t = Terminal::new(TerminalSize::new(40, 6));
    t.set_history_pool(pool.clone());
    t.attach();
    for _ in 0..100 {
        t.feed("中文 e\u{301} long wrapped contents\r\n".as_bytes());
    }
    t.feed(b"\x1b[?1049h\x1b[HEDITOR");
    for (cols, rows) in [(12, 3), (100, 8), (17, 5), (40, 6)] {
        t.resize(TerminalSize::new(cols, rows));
        assert!(t.alternate());
        assert!(line(&t, 0).starts_with("EDITOR"));
        assert_eq!(t.history_bytes(), pool.reserved_bytes());
        assert!(t.history_bytes() <= 12 << 10);
    }
    t.feed(b"\x1b[?1049l\x1b]0;still-live\x07\x1b[6n");
    let events = t.drain_events().collect::<Vec<_>>();
    assert!(events.contains(&TerminalEvent::Title("still-live".into())));
    assert!(events.iter().any(|e| matches!(e, TerminalEvent::Write(_))));
    t.scroll(1000);
    t.feed(b"latest\r\n");
    assert!(t.offset() <= t.history_lines());
    t.reset();
    assert_eq!(pool.reserved_bytes(), 0);
}
#[test]
fn legacy_detach_only_budget_still_releases_on_attach() {
    let pool = HistoryPool::new(8 << 10, 8 << 10);
    let mut t = term();
    t.detach(pool.clone());
    for _ in 0..50 {
        t.feed(b"legacy\r\n");
    }
    assert!(pool.reserved_bytes() > 0);
    t.attach();
    assert_eq!(pool.reserved_bytes(), 0);
    for _ in 0..100 {
        t.feed(b"legacy\r\n");
    }
    assert_eq!(pool.reserved_bytes(), 0);
}

#[test]
fn shrinking_persistent_history_preserves_live_selection_and_clamps_evicted_anchors() {
    let mut t = term();
    let pool = HistoryPool::new(64 << 10, 64 << 10);
    t.set_history_pool(pool);
    for i in 0..40 {
        t.feed(format!("line-{i:03}\r\n").as_bytes());
    }
    t.select((0, 0), (7, 0));
    let selected = t.selection();
    assert!(selected.is_some());
    t.set_history_pool(HistoryPool::new(0, 0));
    assert_eq!(t.history_lines(), 0);
    assert_eq!(t.selection(), selected);
    let pool = HistoryPool::new(64 << 10, 64 << 10);
    t.set_history_pool(pool);
    for i in 0..40 {
        t.feed(format!("later-{i:03}\r\n").as_bytes());
    }
    t.scroll(1000);
    t.select((0, 0), (7, 0));
    assert!(t.selection().is_some());
    t.set_history_pool(HistoryPool::new(0, 0));
    assert_eq!(t.offset(), 0);
    assert_eq!(t.history_lines(), 0);
    assert!(t.selection().is_none_or(|s| s.is_empty()));
    for row in 0..3 {
        let _ = t.row(row);
    }
}

#[test]
fn persistent_budget_keeps_the_existing_ten_thousand_line_cap() {
    let pool = HistoryPool::new(64 << 20, 128 << 20);
    let mut t = Terminal::new(TerminalSize::new(80, 24));
    t.set_history_pool(pool.clone());
    t.attach();
    t.feed("line\r\n".repeat(11000).as_bytes());
    assert_eq!(t.history_lines(), 10_000);
    assert!(t.history_bytes() > 0);
    assert_eq!(pool.reserved_bytes(), t.history_bytes());
    assert!(pool.reserved_bytes() <= 64 << 20);
    assert!(
        !t.drain_events()
            .any(|e| e == TerminalEvent::HistoryTruncated)
    );
}

#[test]
fn title_history_accounting_matches_forced_recount_across_protocol_boundaries() {
    let esc = char::from(27);
    let bell = char::from(7);
    let crlf = String::from_utf8(vec![13, 10]).unwrap();
    for budget in [32 << 10, 2 << 20] {
        for chunk_size in [1, 2, 7, 4096] {
            let pool = HistoryPool::new(budget, budget * 2);
            let reference_pool = HistoryPool::new(budget, budget * 2);
            let mut actual = Terminal::new(TerminalSize::new(32, 4));
            let mut reference = Terminal::new(TerminalSize::new(32, 4));
            actual.set_history_pool(pool.clone());
            reference.set_history_pool(reference_pool.clone());
            let seed = format!(
            "{esc}]8;id=budget-fixture;https://example.invalid/history{bell}{}​{crlf}{esc}]8;;{bell}",
            "中á data ".repeat(5)
        )
        .repeat(80);
            actual.feed(seed.as_bytes());
            reference.feed(seed.as_bytes());
            assert_eq!(
                actual.history_lines(),
                reference.history_lines(),
                "deterministic fixture rows"
            );
            assert_eq!(
                actual.history_bytes(),
                reference.history_bytes(),
                "deterministic fixture bytes"
            );
            actual.scroll(3);
            reference.scroll(3);
            let cases = [
                format!("{esc}]0;普通标题{bell}").into_bytes(),
                format!("{esc}]2;{bell}").into_bytes(),
                format!("{esc}]2;title{esc}{}", char::from(92)).into_bytes(),
                format!("{esc}]0;bad{}{esc}[30S{bell}", char::from(24)).into_bytes(),
                vec![27, 93, 48, 59, 0xff, 7],
                format!("{esc}[?2026h{esc}]2;sync{bell}{esc}[?2026l").into_bytes(),
                format!("{esc}[?1049h{esc}]0;alternate{bell}text{crlf}{esc}[?1049l").into_bytes(),
                format!("{esc}[3J{esc}]0;after clear{bell}").into_bytes(),
                format!("{esc}c{esc}]2;after reset{bell}").into_bytes(),
                vec![0xf0, 27, 93, 50, 59, b'x', 7],
                format!("{esc}[500S{esc}]2;after scroll{bell}").into_bytes(),
            ];
            for (case, bytes) in cases.into_iter().enumerate() {
                for (part, chunk) in bytes.chunks(chunk_size).enumerate() {
                    actual.feed(chunk);
                    reference.feed(chunk);
                    // Force the conservative path without feeding extra bytes into a partial sequence.
                    reference.set_history_pool(reference_pool.clone());
                    assert_eq!(
                        actual.history_lines(),
                        reference.history_lines(),
                        "chunk={chunk_size} case={case} part={part} bytes={chunk:?} actual_bytes={} reference_bytes={}",
                        actual.history_bytes(),
                        reference.history_bytes()
                    );
                    assert_eq!(actual.history_bytes(), reference.history_bytes());
                    assert_eq!(actual.offset(), reference.offset());
                    assert_eq!(actual.cursor(), reference.cursor());
                    for row in 0..4 {
                        assert_eq!(actual.row(row), reference.row(row));
                    }
                    assert_eq!(
                        actual.drain_events().collect::<Vec<_>>(),
                        reference.drain_events().collect::<Vec<_>>()
                    );
                    assert_eq!(pool.reserved_bytes(), actual.history_bytes());
                    assert!(pool.reserved_bytes() <= budget);
                }
                actual.resize(TerminalSize::new(23, 4));
                reference.resize(TerminalSize::new(23, 4));
            }
            drop(actual);
            drop(reference);
            assert_eq!(pool.reserved_bytes(), 0);
            assert_eq!(reference_pool.reserved_bytes(), 0);
        }
    }
}

#[test]
fn mixed_color_history_matches_full_recount_for_each_fragment() {
    let esc = char::from(27);
    let bell = char::from(7);
    let crlf = String::from_utf8(vec![13, 10]).unwrap();
    let cases = [
        format!("{esc}[m{esc}[31mred{esc}[0m{crlf}{esc}]0;标题{bell}"),
        format!("{esc}]2;title{bell}{esc}[1;38;2;12;34;56m中á{esc}[48;5;4m blue{esc}[m{crlf}")
            .repeat(15),
        format!("{esc}[;1;;31mX{esc}[22;39;49m{crlf}").repeat(30),
        format!("{esc}[38:2::12:34:56mcolon{crlf}{esc}[0m"),
        format!("{esc}[?31mprivate{crlf}{esc}[m"),
        format!("{esc}[1 mspace{crlf}{esc}[m"),
        format!("{esc}[31{}m{crlf}", char::from(24)),
        format!("{esc}[500S{esc}[31mafter scroll{crlf}{esc}[0m"),
        format!("{esc}[3J{esc}[31mafter clear{crlf}{esc}[0m"),
        format!("{esc}[?1049h{esc}[31malt{crlf}{esc}[?1049l{esc}[0m"),
        format!("{esc}[?2026h{esc}[32msync{crlf}{esc}[?2026l"),
        format!(
            "{esc}]8;id=mixed-link;https://example.invalid/different-length{bell}{esc}[31mlink{crlf}{esc}]8;;{bell}"
        ),
        format!("{esc}]10;?{bell}{esc}[31mquery{crlf}{esc}[m"),
        format!("{esc}]0;cancel{}{esc}[500S{esc}[m", char::from(24)),
        format!("{esc}[31m{}", ("many rows".to_owned() + &crlf).repeat(150)),
    ];
    for budget in [32 << 10, 2 << 20] {
        for chunk_size in [1, 2, 7, 4096] {
            for (case, bytes) in cases.iter().enumerate() {
                for prefix in [vec![], vec![0xf0], vec![27, 80]] {
                    let pool = HistoryPool::new(budget, budget * 2);
                    let reference_pool = HistoryPool::new(budget, budget * 2);
                    let mut actual = Terminal::new(TerminalSize::new(32, 4));
                    let mut reference = Terminal::new(TerminalSize::new(32, 4));
                    actual.set_history_pool(pool.clone());
                    reference.set_history_pool(reference_pool.clone());
                    let seed=format!("{esc}]8;id=mixed-fixture;https://example.invalid/fixed{bell}{}{crlf}{esc}]8;;{bell}","中á data ".repeat(5)).repeat(80);
                    actual.feed(seed.as_bytes());
                    reference.feed(seed.as_bytes());
                    actual.scroll(3);
                    reference.scroll(3);
                    assert_eq!(actual.history_bytes(), reference.history_bytes());
                    actual.feed(&prefix);
                    reference.feed(&prefix);
                    reference.set_history_pool(reference_pool.clone());
                    for (part, chunk) in bytes.as_bytes().chunks(chunk_size).enumerate() {
                        actual.feed(chunk);
                        reference.feed(chunk);
                        reference.set_history_pool(reference_pool.clone());
                        assert_eq!(
                            (
                                actual.history_lines(),
                                actual.history_bytes(),
                                actual.offset(),
                                actual.cursor()
                            ),
                            (
                                reference.history_lines(),
                                reference.history_bytes(),
                                reference.offset(),
                                reference.cursor()
                            ),
                            "budget={budget} chunk={chunk_size} case={case} prefix={prefix:?} part={part}"
                        );
                        for row in 0..4 {
                            assert_eq!(actual.row(row), reference.row(row));
                        }
                        assert_eq!(
                            actual.drain_events().collect::<Vec<_>>(),
                            reference.drain_events().collect::<Vec<_>>()
                        );
                        assert_eq!(pool.reserved_bytes(), actual.history_bytes());
                        assert!(pool.reserved_bytes() <= budget);
                    }
                    actual.resize(TerminalSize::new(23, 4));
                    reference.resize(TerminalSize::new(23, 4));
                    assert_eq!(
                        (
                            actual.history_lines(),
                            actual.history_bytes(),
                            actual.offset()
                        ),
                        (
                            reference.history_lines(),
                            reference.history_bytes(),
                            reference.offset()
                        )
                    );
                    drop(actual);
                    drop(reference);
                    assert_eq!(pool.reserved_bytes(), 0);
                    assert_eq!(reference_pool.reserved_bytes(), 0);
                }
            }
        }
    }
}
