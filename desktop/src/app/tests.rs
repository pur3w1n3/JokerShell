#[cfg(test)]
mod second_wave_file_tests {
    use super::*;

    fn transfer(id: u64, name: &str, state: &str, done: u64, total: u64, updated_at: u64) -> TransferRecord {
        TransferRecord {
            id,
            session_id: 1,
            protocol: "ftp".into(),
            direction: "download".into(),
            name: name.into(),
            local: format!("C:/tmp/{name}"),
            remote: format!("/remote/{name}"),
            state: state.into(),
            done,
            total,
            offset: 0,
            resumable: true,
            error: None,
            speed: 0,
            eta: None,
            started_at: 0,
            updated_at,
        }
    }

    #[test]
    fn jsonc_parse_and_beautify_all_languages() {
        let jsonc = "{\n // comment\n \"a\": 1,\n /* block */\n \"b\": [1,2,],\n}";
        let v = parse_json_lenient(jsonc).expect("jsonc");
        assert_eq!(v["a"], 1);
        let pretty = beautify_code(jsonc, "json").expect("json beautify");
        assert!(pretty.contains("\"a\": 1"));
        assert!(!pretty.contains("comment"));

        let js = "function f(){const x={};if(x){return 1;}else{return 2;}}";
        let out = beautify_code(js, "js").unwrap();
        assert!(out.contains("function f() {"), "{out}");
        assert!(out.contains("const x= {};"), "{out}");
        assert_eq!(beautify_code(js, "ts").unwrap(), out);

        let css = "a{color:red;margin:0 1px;}";
        let out = beautify_code(css, "css").unwrap();
        assert!(out.contains("a {"), "{out}");
        assert!(out.contains("  color: red;"), "{out}");

        for lang in ["html", "xml", "svg"] {
            let src = "<root><child>text</child></root>";
            let out = beautify_code(src, lang).unwrap();
            assert!(out.contains("<root>\n  <child>\n    text\n  </child>\n</root>"), "{lang}: {out}");
        }

        let sql = "select a,b from t where a=1 and b=2 order by a";
        let out = beautify_code(sql, "sql").unwrap();
        assert!(out.contains("SELECT"), "{out}");
        assert!(out.contains("\nFROM"), "{out}");
        assert!(out.contains("\nWHERE"), "{out}");

        assert!(beautify_code("{not json", "json").is_err());
    }

    #[test]
    fn markdown_inline_spans_preserve_rich_segments() {
        let spans = parse_markdown_spans("a `code` **bold** *it* [link](https://x)");
        let kinds: Vec<i32> = spans.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, vec![0, 1, 0, 2, 0, 3, 0, 4]);
        assert_eq!(spans[1].text, "code");
        assert_eq!(spans[7].text, "link");
        let rows = build_markdown_rows("# Title `x`\n\n- item **b**\n---");
        assert_eq!(rows[0].kind, 1);
        assert!(rows[0].spans.iter().any(|s| s.kind == 1));
        assert_eq!(rows[1].kind, 9);
        assert!(rows.iter().any(|r| r.kind == 8));
    }

    #[test]
    fn csv_truncation_and_rfc4180_quotes() {
        let mut csv = String::from("a,b\n\"line1\nline2\",x\n");
        for i in 0..2005 {
            csv.push_str(&format!("r{i},v{i}\n"));
        }
        let rows = parse_csv_rows(&csv, ',');
        assert_eq!(rows[1][0], "line1\nline2");
        let (_, _, _, label) = build_csv_cells(&csv, ',');
        assert!(label.contains("2000"), "{label}");
        let wide: String = (0..101).map(|i| format!("c{i}")).collect::<Vec<_>>().join(",");
        let (_, _, _, label) = build_csv_cells(&wide, ',');
        assert!(label.contains("100"), "{label}");
        let (_, _, _, none) = build_csv_cells("a,b\n1,2\n", ',');
        assert!(none.is_empty());
    }

    #[test]
    fn transfer_badges_and_bar_summary() {
        let recs = vec![
            transfer(1, "a.bin", "running", 40, 100, 10),
            transfer(2, "b.bin", "paused", 10, 100, 9),
            transfer(3, "c.bin", "completed", 100, 100, 8),
            transfer(4, "d.bin", "failed", 0, 100, 7),
        ];
        let (label, pct, kind) = file_transfer_badge("a.bin", &recs).unwrap();
        assert_eq!(kind, 1);
        assert!(label.contains("传输中"));
        assert!((pct - 40.0).abs() < 0.1);
        let bar = build_transfer_bar(&recs);
        assert!(bar.contains("a.bin"), "{bar}");
        assert!(bar.contains("+1"), "{bar}");
    }

    #[test]
    fn sanitize_auth_report_redacts_secrets() {
        let s = sanitize_auth_report("publickey", "user=alice password=hunter2 token=abc key=xyz ok");
        assert!(s.contains("publickey"));
        assert!(!s.contains("hunter2"));
        assert!(!s.contains("abc"));
        assert!(s.contains("***"));
        let long = sanitize_auth_report("password", &"x".repeat(200));
        assert!(long.chars().count() < 110);
    }

    #[test]
    fn hit_test_file_rows_prefers_panel_and_row() {
        let rows = vec![
            FileRow {
                index: -1, name: "root".into(), is_dir: true, size: "".into(), depth: 0,
                selected: false, expanded: true, icon: "home".into(), icon_tone: 4,
                has_task: false, task_label: "".into(),
                task_percent: 0.0, task_kind: 0,
            },
            FileRow {
                index: 0, name: "dir".into(), is_dir: true, size: "".into(), depth: 1,
                selected: false, expanded: false, icon: "folder".into(), icon_tone: 1,
                has_task: false, task_label: "".into(),
                task_percent: 0.0, task_kind: 0,
            },
        ];
        // body starts at 36 (titlebar)+44 (tabbar), row list starts +156, first row @ +2
        let body_y = 80.0;
        let body_h = 400.0;
        let hit0 = hit_test_file_rows(&rows, 120.0, body_y + 156.0 + 3.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 0.0);
        assert_eq!(hit0, Some(0));
        let hit1 = hit_test_file_rows(&rows, 120.0, body_y + 156.0 + 2.0 + 30.0 + 5.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 0.0);
        assert_eq!(hit1, Some(1));
        let outside = hit_test_file_rows(&rows, 10.0, body_y + 160.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 0.0);
        assert_eq!(outside, None);
        // Scrolled list: the viewport top now maps to the next row instead of row 0.
        let scrolled = hit_test_file_rows(&rows, 120.0, body_y + 156.0 + 3.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 30.0);
        assert_eq!(scrolled, Some(1));
        // Scrolling past the end maps to no row.
        let past_end = hit_test_file_rows(&rows, 120.0, body_y + 156.0 + 3.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 90.0);
        assert_eq!(past_end, None);
    }
}

#[cfg(test)]
mod second_wave_editor_tests {
    use super::*;

    fn blank_editor() -> FileEditorState {
        FileEditorState {
            tab_id: None,
            proto: Protocol::Local,
            sid: None,
            path: "C:/tmp/file".into(),
            name: "file".into(),
            content: String::new(),
            saved_content: String::new(),
            binary: false,
            size: 0,
            loading: false,
            saving: false,
            load_token: 1,
            save_token: 0,
            error: None,
            kind: "text".into(),
            mime: String::new(),
            editable: true,
            preview_image: None,
            archive_format: String::new(),
            archive_entries: Vec::new(),
            archive_dir: String::new(),
            nested_path: Vec::new(),
            view_mode: 0,
            render_content: String::new(),
            highlight_content: String::new(),
            preview_markdown: false,
            find_open: false,
            find_text: String::new(),
            find_result: String::new(),
            find_matches: Vec::new(),
            find_index: 0,
            json_tree: false,
            json_expanded: HashSet::new(),
            json_query: String::new(),
            image_zoom: 1.0,
            image_rotation: 0,
            image_bg: 0,
            image_one_to_one: false,
            image_natural: (0, 0),
            image_pan: (0.0, 0.0),
            archive_query: String::new(),
            csv_preview: false,
            hex_truncated: false,
            lang: "text".into(),
            svg_preview: false,
            archive_truncated: false,
            text_truncated: false,
        }
    }

    fn inspect_dto(kind: &str, content: &str, editable: bool) -> jsh_app_service::FileInspectDto {
        jsh_app_service::FileInspectDto {
            kind: kind.into(),
            size: content.len() as u64,
            mime: "text/plain".into(),
            editable,
            content: content.into(),
            data_url: None,
            archive_format: None,
            entries: Vec::new(),
            truncated: false,
        }
    }

    #[test]
    fn svg_stays_editable_with_preview_flag() {
        let mut ed = blank_editor();
        ed.name = "logo.svg".into();
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#69c"/></svg>"##;
        apply_inspect_result(&mut ed, inspect_dto("text", svg, true));
        assert_eq!(ed.kind, "text");
        assert!(ed.editable);
        assert_eq!(ed.content, svg);
        assert_eq!(ed.lang, "svg");
        assert!(can_beautify_lang(&ed.lang));
        assert!(ed.svg_preview, "SVG 应可渲染预览");
        assert_eq!(ed.view_mode, 1);
    }

    #[test]
    fn jsonc_preview_available_and_nested_extension_used() {
        let mut ed = blank_editor();
        ed.name = "config.json".into();
        let jsonc = "{\n // note\n \"a\": 1,\n \"b\": [2,3],\n}";
        apply_inspect_result(&mut ed, inspect_dto("text", jsonc, true));
        assert_eq!(ed.lang, "json");
        let v = parse_json_lenient(&ed.content).expect("JSONC 应可解析");
        let mut expanded = HashSet::new();
        json_collect_default_expanded(&v, "$", 0, &mut expanded);
        let rows = build_json_rows(&ed.content, &expanded, "");
        assert!(rows.len() >= 4, "JSONC 树应可展开: {}", rows.len());

        // 外层是 zip；嵌套条目按 readme.md 扩展名识别为 Markdown。
        let mut ed2 = blank_editor();
        ed2.name = "bundle.zip".into();
        ed2.nested_path = vec!["docs".into(), "README.md".into()];
        apply_inspect_result(&mut ed2, inspect_dto("text", "# Hello `x` **b**", false));
        assert_eq!(ed2.kind, "text");
        assert!(!ed2.editable);
        assert_eq!(ed2.lang, "md");
        assert!(ed2.preview_markdown);
        assert_eq!(ed2.view_mode, 1);
        assert!(!ed2.svg_preview);
    }
}

#[cfg(test)]
mod second_wave_drop_and_guard_tests {
    use super::*;

    fn frow(index: i32, name: &str, is_dir: bool) -> FileRow {
        FileRow {
            index,
            name: name.into(),
            is_dir,
            size: "".into(),
            depth: 1,
            selected: false,
            expanded: false,
            icon: if is_dir { "folder" } else { "file" }.into(),
            icon_tone: if is_dir { 1 } else { 0 },
            has_task: false,
            task_label: "".into(),
            task_percent: 0.0,
            task_kind: 0,
        }
    }

    #[test]
    fn drop_target_uses_dir_row_and_file_parent() {
        let mut s = new_local_pending(1, 1, None);
        s.file_path = "/root".into();
        s.files = vec![
            FileItem { name: "folderb".into(), path: "/root/folderb".into(), is_dir: true, size: 0 },
            FileItem { name: "note.txt".into(), path: "/root/folderb/note.txt".into(), is_dir: false, size: 5 },
        ];
        let root = frow(-1, "root", true);
        let (dir, hover) = os_drop_target_for_row(&s, Some(&root));
        assert_eq!(dir, "/root");
        assert!(hover.is_none());
        let dir_row = frow(0, "folderb", true);
        let (dir, hover) = os_drop_target_for_row(&s, Some(&dir_row));
        assert_eq!(dir, "/root/folderb");
        assert_eq!(hover.as_deref(), Some("/root/folderb"));
        let file_row = frow(1, "note.txt", false);
        let (dir, hover) = os_drop_target_for_row(&s, Some(&file_row));
        assert_eq!(dir, "/root/folderb");
        assert!(hover.is_none());
        let (dir, hover) = os_drop_target_for_row(&s, None);
        assert_eq!(dir, "/root");
        assert!(hover.is_none());
    }

    #[test]
    fn pure_file_view_only_for_ftp_and_non_wmi_smb() {
        let mut s = new_local_pending(1, 1, None);
        s.protocol = Protocol::Local;
        assert!(!s.file_only());
        s.protocol = Protocol::Ssh;
        assert!(!s.file_only());
        s.protocol = Protocol::Ftp;
        assert!(s.file_only());
        s.protocol = Protocol::Smb;
        s.smb_wmi = false;
        assert!(s.file_only());
        s.smb_wmi = true;
        assert!(!s.file_only());
    }

    #[test]
    fn dirty_editor_detection_does_not_mutate_disk() {
        let mut ed = FileEditorState {
            tab_id: Some(7),
            proto: Protocol::Local,
            sid: None,
            path: "C:/nonexistent/never-written.txt".into(),
            name: "never-written.txt".into(),
            content: "changed".into(),
            saved_content: "original".into(),
            binary: false,
            size: 8,
            loading: false,
            saving: false,
            load_token: 1,
            save_token: 0,
            error: None,
            kind: "text".into(),
            mime: "text/plain".into(),
            editable: true,
            preview_image: None,
            archive_format: String::new(),
            archive_entries: Vec::new(),
            archive_dir: String::new(),
            nested_path: Vec::new(),
            view_mode: 0,
            render_content: String::new(),
            highlight_content: String::new(),
            preview_markdown: false,
            find_open: false,
            find_text: String::new(),
            find_result: String::new(),
            find_matches: Vec::new(),
            find_index: 0,
            json_tree: false,
            json_expanded: HashSet::new(),
            json_query: String::new(),
            image_zoom: 1.0,
            image_rotation: 0,
            image_bg: 0,
            image_one_to_one: false,
            image_natural: (0, 0),
            image_pan: (0.0, 0.0),
            archive_query: String::new(),
            csv_preview: false,
            hex_truncated: false,
            lang: "text".into(),
            svg_preview: false,
            archive_truncated: false,
            text_truncated: false,
        };
        assert!(file_editor_dirty(&ed));
        ed.content = ed.saved_content.clone();
        assert!(!file_editor_dirty(&ed));
        ed.content = "again".into();
        ed.loading = true;
        assert!(!file_editor_dirty(&ed));
    }

    #[test]
    fn archive_visible_entries_synthesizes_nested_jar_dirs() {
        let mut ed = FileEditorState {
            tab_id: None,
            proto: Protocol::Ssh,
            sid: None,
            path: "/root/app.jar".into(),
            name: "app.jar".into(),
            content: String::new(),
            saved_content: String::new(),
            binary: true,
            size: 1024,
            loading: false,
            saving: false,
            load_token: 1,
            save_token: 0,
            error: None,
            kind: "archive".into(),
            mime: "application/x-archive".into(),
            editable: false,
            preview_image: None,
            archive_format: "ZIP".into(),
            archive_entries: vec![
                ArchiveEntryDto {
                    path: "io/netty/bootstrap/Bootstrap.class".into(),
                    name: "Bootstrap.class".into(),
                    is_dir: false,
                    size: 4096,
                    compressed_size: 1800,
                    is_archive: false,
                },
                ArchiveEntryDto {
                    path: "META-INF/".into(),
                    name: "META-INF".into(),
                    is_dir: true,
                    size: 0,
                    compressed_size: 0,
                    is_archive: false,
                },
                ArchiveEntryDto {
                    path: "META-INF/MANIFEST.MF".into(),
                    name: "MANIFEST.MF".into(),
                    is_dir: false,
                    size: 120,
                    compressed_size: 90,
                    is_archive: false,
                },
            ],
            archive_dir: String::new(),
            nested_path: Vec::new(),
            view_mode: 0,
            render_content: String::new(),
            highlight_content: String::new(),
            preview_markdown: false,
            find_open: false,
            find_text: String::new(),
            find_result: String::new(),
            find_matches: Vec::new(),
            find_index: 0,
            json_tree: false,
            json_expanded: HashSet::new(),
            json_query: String::new(),
            image_zoom: 1.0,
            image_rotation: 0,
            image_bg: 0,
            image_one_to_one: false,
            image_natural: (0, 0),
            image_pan: (0.0, 0.0),
            archive_query: String::new(),
            csv_preview: false,
            hex_truncated: false,
            lang: "text".into(),
            svg_preview: false,
            archive_truncated: false,
            text_truncated: false,
        };
        let root_rows = archive_visible_entries(&ed);
        let root_names: Vec<&str> = root_rows.iter().map(|(e, _)| e.name.as_str()).collect();
        assert_eq!(root_names, vec!["META-INF", "io"]);
        assert!(root_rows.iter().all(|(e, _)| e.is_dir));

        ed.archive_dir = "io".into();
        let io_rows = archive_visible_entries(&ed);
        assert_eq!(io_rows.len(), 1);
        assert_eq!(io_rows[0].0.name, "netty");
        assert!(io_rows[0].0.is_dir);

        ed.archive_query = "bootstrap".into();
        let q_rows = archive_visible_entries(&ed);
        assert_eq!(q_rows.len(), 1);
        assert_eq!(q_rows[0].1, "io/netty/bootstrap/Bootstrap.class");
    }

    #[test]
    fn classify_file_icon_matches_system_dirs_and_extensions() {
        assert_eq!(classify_file_icon("root", true, false), ("home", 4));
        assert_eq!(classify_file_icon("etc", true, false), ("folder-cog", 0));
        assert_eq!(classify_file_icon(".ssh", true, false), ("folder-key", 1));
        assert_eq!(classify_file_icon("boot", true, false), ("server", 4));
        assert_eq!(classify_file_icon(".bashrc", false, false), ("terminal", 3));
        assert_eq!(
            classify_file_icon("app.jar", false, false),
            ("file-archive", 1)
        );
        assert_eq!(
            classify_file_icon(".pydistutils.cfg", false, false),
            ("braces", 1)
        );
    }
}
