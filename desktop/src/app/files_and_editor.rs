// ── file panel / editor / transfer helpers ────────────────────────────────

fn line_count(content: &str) -> usize {
    content.split('\n').count().max(1)
}

fn gutter_for(content: &str) -> String {
    (1..=line_count(content))
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn selected_file(s: &Session) -> Option<&FileItem> {
    if s.tree_selected >= 0 {
        s.files.get(s.tree_selected as usize)
    } else {
        None
    }
}

/// 文件操作的「此处」目标目录（与旧版一致）：
/// 选中目录 → 该目录自身；选中文件 → 该文件父目录；空白/无选择 → 当前目录。
fn file_operation_target_dir(s: &Session) -> String {
    match selected_file(s) {
        Some(item) if item.is_dir => item.path.clone(),
        Some(item) => parent_path(s.protocol, &item.path),
        None => s.file_path.clone(),
    }
}

fn file_hint(s: &Session) -> String {
    if let Some(f) = selected_file(s) {
        format!("已选：{}", f.name)
    } else {
        "双击文件打开编辑器".to_string()
    }
}

fn join_service_entry(proto: Protocol, dir: &str, name: &str) -> String {
    match proto {
        Protocol::Local => {
            if dir.is_empty() || dir == "@drives" {
                name.to_string()
            } else {
                std::path::Path::new(dir)
                    .join(name)
                    .to_string_lossy()
                    .to_string()
            }
        }
        Protocol::Smb => {
            let d = dir.trim_matches('/');
            if d.is_empty() {
                name.to_string()
            } else {
                format!("{d}/{name}")
            }
        }
        _ => {
            let d = dir.trim_end_matches('/');
            if d.is_empty() {
                format!("/{name}")
            } else {
                format!("{d}/{name}")
            }
        }
    }
}

fn parent_path(proto: Protocol, path: &str) -> String {
    match proto {
        Protocol::Local => {
            if path.is_empty() || path == "@drives" {
                return "@drives".into();
            }
            let p = std::path::Path::new(path);
            match p.parent() {
                Some(par) if !par.as_os_str().is_empty() => par.to_string_lossy().to_string(),
                _ => "@drives".into(),
            }
        }
        Protocol::Smb => {
            let raw = path.trim_matches('/');
            if raw.is_empty() {
                return "/".into();
            }
            match raw.rsplit_once('/') {
                Some((parent, _)) if !parent.is_empty() => parent.to_string(),
                _ => "/".into(),
            }
        }
        _ => {
            let raw = path.trim_end_matches('/');
            if raw.is_empty() {
                return "/".into();
            }
            match raw.rsplit_once('/') {
                Some((parent, _)) if !parent.is_empty() => parent.to_string(),
                _ => "/".into(),
            }
        }
    }
}

fn validate_entry_name(raw: &str, label: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    if name == "." || name == ".." {
        return Err("名称不能为 . 或 ..".into());
    }
    if name.contains('/') || name.contains('\\') || name.chars().any(|c| c.is_control()) {
        return Err("名称不能包含路径分隔符或控制字符".into());
    }
    Ok(name.to_string())
}

/// 将文本写入系统剪贴板（直接使用原生 Win32 / macOS / Linux 实现，零子进程闪烁）。
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    jsh_clipboard::write_text(text)
}

fn transfer_state_kind(state: &str) -> i32 {
    match state {
        "queued" => 0,
        "running" => 1,
        "paused" => 2,
        "completed" => 3,
        "failed" => 4,
        "cancelled" => 5,
        _ => 0,
    }
}

fn transfer_state_label(kind: i32) -> &'static str {
    match kind {
        0 => "排队中",
        1 => "传输中",
        2 => "已暂停",
        3 => "已完成",
        4 => "失败",
        5 => "已取消",
        _ => "未知",
    }
}

fn format_eta(secs: u64) -> String {
    if secs < 60 {
        format!("剩余 {secs} 秒")
    } else if secs < 3600 {
        format!("剩余 {} 分 {} 秒", secs / 60, secs % 60)
    } else {
        format!("剩余 {} 小时 {} 分", secs / 3600, (secs % 3600) / 60)
    }
}

fn transfer_group_of(state: &str) -> i32 {
    match state {
        "queued" | "running" => 0,
        "paused" => 1,
        _ => 2,
    }
}

fn transfer_group_label(group: i32) -> &'static str {
    match group {
        0 => "进行中",
        1 => "已暂停",
        _ => "历史",
    }
}

fn build_transfer_rows(transfers: &[TransferRecord]) -> (Vec<TransferRow>, String, bool) {
    let mut recs: Vec<&TransferRecord> = transfers.iter().collect();
    // 先按分组（进行中 / 已暂停 / 历史），组内按更新时间倒序。
    recs.sort_by_key(|r| {
        (
            transfer_group_of(&r.state),
            std::cmp::Reverse(r.updated_at),
            std::cmp::Reverse(r.id),
        )
    });
    let active = transfers
        .iter()
        .filter(|r| matches!(r.state.as_str(), "queued" | "running" | "paused"))
        .count();
    let finished = transfers.len().saturating_sub(active);
    let has_terminal = transfers
        .iter()
        .any(|r| matches!(r.state.as_str(), "completed" | "failed" | "cancelled"));
    let group_counts = [0usize, 0, 0];
    let mut counts = [0usize; 3];
    for r in transfers {
        counts[transfer_group_of(&r.state) as usize] += 1;
    }
    let _ = group_counts;
    let summary = format!("活跃 {active} · 已结束 {finished}");
    let mut prev_group: Option<i32> = None;
    let rows: Vec<TransferRow> = recs
        .into_iter()
        .map(|rec| {
            let kind = transfer_state_kind(&rec.state);
            let terminal = kind >= 3;
            let group = transfer_group_of(&rec.state);
            let show_group = prev_group != Some(group);
            prev_group = Some(group);
            let group_label = format!(
                "{}（{}）",
                transfer_group_label(group),
                counts[group as usize]
            );
            let proto_label = match rec.protocol.as_str() {
                "local" => "本地",
                "sftp" => "SFTP",
                "ftp" => "FTP",
                "smb" => "SMB",
                "container" => "容器",
                other => other,
            };
            let direction_label = match (rec.protocol.as_str(), rec.direction.as_str()) {
                ("local", _) => "本地复制",
                (_, "upload") => "上传",
                _ => "下载",
            };
            let mut subtitle = format!("{proto_label} · {direction_label}");
            if rec.resumable {
                subtitle.push_str(" · 可续传");
            } else if rec.protocol == "smb" {
                subtitle.push_str(" · 不可续传");
            }
            let percent = if rec.total > 0 {
                ((rec.done.min(rec.total) as f64) / (rec.total as f64) * 100.0) as f32
            } else if kind == 3 {
                100.0
            } else {
                0.0
            };
            let percent_label = format!("{:.0}%", percent);
            let done_label = format!(
                "{} / {}",
                format_size(rec.done.min(rec.total.max(rec.done))),
                format_size(rec.total)
            );
            let speed_label = if rec.speed > 0 {
                format!("{}/s", format_size(rec.speed))
            } else {
                "".to_string()
            };
            let eta_label = if !terminal {
                rec.eta.map(format_eta).unwrap_or_default()
            } else {
                String::new()
            };
            let paths_label = if rec.direction == "download" && rec.protocol != "local" {
                format!("{} → {}", rec.remote, rec.local)
            } else {
                format!("{} → {}", rec.local, rec.remote)
            };
            TransferRow {
                id: rec.id.min(i32::MAX as u64) as i32,
                name: rec.name.clone().into(),
                protocol: rec.protocol.clone().into(),
                direction: rec.direction.clone().into(),
                state_kind: kind,
                state_label: transfer_state_label(kind).into(),
                subtitle: subtitle.into(),
                percent,
                percent_label: percent_label.into(),
                done_label: done_label.into(),
                speed_label: speed_label.into(),
                eta_label: eta_label.into(),
                paths_label: paths_label.into(),
                error: rec.error.clone().unwrap_or_default().into(),
                resumable: rec.resumable,
                can_pause: !terminal && (rec.state == "running" || rec.state == "queued"),
                can_resume: rec.state == "paused",
                can_cancel: !terminal,
                can_retry: rec.state == "failed" || rec.state == "cancelled",
                terminal,
                group,
                group_label: group_label.into(),
                show_group,
            }
        })
        .collect();
    (rows, summary, has_terminal)
}

fn refresh_transfers(st: &mut Inner) {
    st.transfers = st.backend.service().list_transfers();
    st.transfers_dirty = false;
    st.transfers_last_poll = Instant::now();
}

fn push_transfers_ui(ui: &AppWindow, st: &Inner) {
    let (rows, summary, has_terminal) = build_transfer_rows(&st.transfers);
    ui.set_ws_transfers(model(rows));
    ui.set_ws_transfer_summary(summary.into());
    ui.set_ws_transfer_bar(build_transfer_bar(&st.transfers).into());
    ui.set_ws_transfer_has_terminal(has_terminal);
}

fn refresh_transfers_ui(ui: &AppWindow, st: &mut Inner) {
    refresh_transfers(st);
    push_transfers_ui(ui, st);
}

/// 解析服务返回的十六进制文本（偏移  hex  |ascii|）。
fn build_hex_rows(content: &str) -> Vec<HexRow> {
    content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|row| {
            let offset = row.chars().take(8).collect::<String>();
            let chars: Vec<char> = row.chars().collect();
            let pipe = row.find('|').map(|b| row[..b].chars().count());
            let hex_end = pipe.unwrap_or(chars.len());
            let hex = if chars.len() > 10 {
                chars[10..hex_end.max(10)].iter().collect()
            } else {
                String::new()
            };
            let ascii: String = pipe
                .map(|p| chars[p..].iter().collect())
                .unwrap_or_default();
            HexRow {
                offset: offset.trim_end().into(),
                hex: hex.trim_end().into(),
                ascii: ascii.into(),
            }
        })
        .collect()
}

fn push_file_editor(ui: &AppWindow, st: &Inner) {
    match &st.file_editor {
        Some(ed) => {
            let lines = line_count(&ed.content);
            let is_text = ed.kind == "text";
            let dirty = is_text && ed.editable && ed.content != ed.saved_content && !ed.loading;
            let readonly = ed.loading
                || !is_text
                || !ed.editable
                || (ed.error.is_some() && ed.content.is_empty() && ed.saved_content.is_empty());
            let size_label = if ed.kind == "svg" {
                format!("{} · SVG", format_size(ed.size))
            } else if ed.kind == "image" {
                format!("{} · 图片", format_size(ed.size))
            } else if ed.kind == "archive" {
                format!("{} · 压缩包", format_size(ed.size))
            } else if ed.kind == "hex" {
                format!("{} · 十六进制", format_size(ed.size))
            } else {
                format!("{} · {} 行", format_size(ed.size), lines)
            };
            let archive_label = {
                let mut parts: Vec<String> = ed.nested_path.clone();
                if !ed.archive_dir.is_empty() {
                    parts.push(ed.archive_dir.trim_matches('/').to_string());
                }
                parts.join(" / ")
            };
            let archive_rows: Vec<ArchiveEntryRow> = archive_visible_entries(ed)
                .into_iter()
                .enumerate()
                .map(|(i, (entry, path))| {
                    let name = path
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or(&entry.name)
                        .to_string();
                    ArchiveEntryRow {
                        index: i as i32,
                        name: name.into(),
                        path: path.into(),
                        size: if entry.is_dir {
                            "".into()
                        } else {
                            format_size(entry.size).into()
                        },
                        compressed: if entry.is_dir || entry.compressed_size == 0 {
                            "".into()
                        } else {
                            format_size(entry.compressed_size).into()
                        },
                        ratio: archive_ratio(entry.size, entry.compressed_size).into(),
                        is_dir: entry.is_dir,
                        is_archive: entry.is_archive,
                    }
                })
                .collect();
            ui.set_fe_open(true);
            ui.set_fe_title(ed.path.clone().into());
            ui.set_fe_name(ed.name.clone().into());
            ui.set_fe_content(ed.content.clone().into());
            ui.set_fe_gutter(gutter_for(&ed.content).into());
            ui.set_fe_lines(lines as i32);
            ui.set_fe_dirty(dirty);
            ui.set_fe_binary(ed.binary || !is_text);
            ui.set_fe_loading(ed.loading);
            ui.set_fe_saving(ed.saving);
            ui.set_fe_readonly(readonly);
            ui.set_fe_error(ed.error.clone().unwrap_or_default().into());
            ui.set_fe_size_label(size_label.into());
            ui.set_fe_save_label(if ed.saving { "保存中…" } else { "保存" }.into());
            ui.set_fe_kind(ed.kind.clone().into());
            ui.set_fe_mime(ed.mime.clone().into());
            ui.set_fe_view_mode(ed.view_mode);
            ui.set_fe_render_content(ed.render_content.clone().into());
            ui.set_fe_highlight_content(ed.highlight_content.clone().into());
            ui.set_fe_highlight_lines(model(if is_text {
                build_syntax_lines(&ed.content)
            } else {
                Vec::new()
            }));
            ui.set_fe_preview_markdown(ed.preview_markdown);
            ui.set_fe_md_rows(model(if ed.preview_markdown {
                build_markdown_rows(&ed.content)
            } else {
                Vec::new()
            }));
            ui.set_fe_editable(ed.editable && is_text);
            ui.set_fe_has_preview_image(ed.preview_image.is_some());
            if let Some(img) = &ed.preview_image {
                ui.set_fe_preview_image(img.clone());
            }
            ui.set_fe_archive_format(ed.archive_format.clone().into());
            ui.set_fe_archive_path_label(archive_label.into());
            ui.set_fe_archive_entries(model(archive_rows));
            ui.set_fe_archive_truncated(ed.archive_truncated);
            ui.set_fe_svg_preview(ed.svg_preview);
            ui.set_fe_lang_label(editor_lang_label(&ed.lang).into());
            ui.set_fe_can_beautify(can_beautify_lang(&ed.lang));
            ui.set_fe_can_minify(ed.lang == "json");
            ui.set_fe_find_open(ed.find_open);
            ui.set_fe_find_text(ed.find_text.clone().into());
            ui.set_fe_find_result(ed.find_result.clone().into());
            ui.set_fe_json_available(is_text && parse_json_lenient(&ed.content).is_some());
            ui.set_fe_json_tree(ed.json_tree);
            ui.set_fe_json_query(ed.json_query.clone().into());
            ui.set_fe_json_rows(model(if ed.json_tree && is_text {
                build_json_rows(&ed.content, &ed.json_expanded, &ed.json_query)
            } else {
                Vec::new()
            }));
            ui.set_fe_image_zoom(ed.image_zoom);
            ui.set_fe_image_rotation(ed.image_rotation);
            ui.set_fe_image_bg(ed.image_bg);
            ui.set_fe_image_one_to_one(ed.image_one_to_one);
            ui.set_fe_image_natural_w(ed.image_natural.0 as i32);
            ui.set_fe_image_natural_h(ed.image_natural.1 as i32);
            ui.set_fe_image_pan_x(ed.image_pan.0);
            ui.set_fe_image_pan_y(ed.image_pan.1);
            ui.set_fe_archive_query(ed.archive_query.clone().into());
            ui.set_fe_csv_preview(ed.csv_preview);
            ui.set_fe_hex_truncated(ed.hex_truncated);
            ui.set_fe_hex_rows(model(if ed.kind == "hex" {
                build_hex_rows(&ed.content)
            } else {
                Vec::new()
            }));
            if ed.csv_preview {
                let delim = if ed.lang == "tsv" { '\t' } else { ',' };
                let (cells, w, h, trunc) = build_csv_cells(&ed.content, delim);
                ui.set_fe_csv_cells(model(cells));
                ui.set_fe_csv_width(w);
                ui.set_fe_csv_height(h);
                ui.set_fe_csv_truncated_label(trunc.into());
            } else {
                ui.set_fe_csv_cells(model(Vec::<CsvCellRow>::new()));
                ui.set_fe_csv_width(0.0);
                ui.set_fe_csv_height(0.0);
                ui.set_fe_csv_truncated_label("".into());
            }
        }
        None => {
            ui.set_fe_open(false);
            ui.set_fe_loading(false);
            ui.set_fe_saving(false);
            ui.set_fe_dirty(false);
            ui.set_fe_binary(false);
            ui.set_fe_readonly(false);
            ui.set_fe_error("".into());
            ui.set_fe_content("".into());
            ui.set_fe_gutter("1".into());
            ui.set_fe_lines(1);
            ui.set_fe_title("".into());
            ui.set_fe_name("".into());
            ui.set_fe_size_label("".into());
            ui.set_fe_save_label("保存".into());
            ui.set_fe_kind("text".into());
            ui.set_fe_mime("".into());
            ui.set_fe_view_mode(0);
            ui.set_fe_render_content("".into());
            ui.set_fe_highlight_content("".into());
            ui.set_fe_highlight_lines(model(Vec::<SyntaxLineRow>::new()));
            ui.set_fe_preview_markdown(false);
            ui.set_fe_md_rows(model(Vec::<MarkdownPreviewRow>::new()));
            ui.set_fe_editable(true);
            ui.set_fe_has_preview_image(false);
            ui.set_fe_archive_format("".into());
            ui.set_fe_archive_path_label("".into());
            ui.set_fe_archive_entries(model(Vec::<ArchiveEntryRow>::new()));
            ui.set_fe_archive_truncated(false);
            ui.set_fe_lang_label("".into());
            ui.set_fe_can_beautify(false);
            ui.set_fe_can_minify(false);
            ui.set_fe_svg_preview(false);
            ui.set_fe_csv_truncated_label("".into());
            ui.set_fe_find_open(false);
            ui.set_fe_find_text("".into());
            ui.set_fe_find_result("".into());
            ui.set_fe_find_preview("".into());
            ui.set_fe_json_available(false);
            ui.set_fe_json_tree(false);
            ui.set_fe_json_rows(model(Vec::<JsonTreeRow>::new()));
            ui.set_fe_image_zoom(1.0);
            ui.set_fe_image_rotation(0);
            ui.set_fe_image_bg(0);
            ui.set_fe_image_one_to_one(false);
            ui.set_fe_image_natural_w(0);
            ui.set_fe_image_natural_h(0);
            ui.set_fe_image_pan_x(0.0);
            ui.set_fe_image_pan_y(0.0);
            ui.set_fe_archive_query("".into());
            ui.set_fe_csv_preview(false);
            ui.set_fe_hex_truncated(false);
            ui.set_fe_hex_rows(model(Vec::<HexRow>::new()));
            ui.set_fe_csv_cells(model(Vec::<CsvCellRow>::new()));
            ui.set_fe_csv_width(0.0);
            ui.set_fe_csv_height(0.0);
        }
    }
}

fn restore_focus_if_workspace(st: &mut Inner) {
    if st.page == 1
        && !st.settings_open
        && !st.editor_open
        && !st.prompt_open
        && !st.confirm_open
        && !st.file_editor_open
        && !st.command_open
        && !st.picker_open
    {
        terminal::request_focus(st);
    }
}

fn close_file_editor(ui: &AppWindow, st: &mut Inner) {
    st.file_editor = None;
    st.file_editor_open = false;
    push_file_editor(ui, st);
    restore_focus_if_workspace(st);
    terminal::tick(ui, st);
}

/// 关闭文件编辑器前的未保存确认（关闭按钮 / Esc 共用）。
fn request_close_file_editor(ui: &AppWindow, st: &mut Inner) {
    let Some(ed) = st.file_editor.as_ref() else {
        return;
    };
    if ed.kind == "text"
        && ed.editable
        && ed.content != ed.saved_content
        && !ed.binary
        && !ed.loading
    {
        let name = ed.name.clone();
        terminal::clear_focus(st);
        st.confirm_action = Some(ConfirmAction::DiscardFileEdit);
        st.confirm_open = true;
        ui.set_confirm_third_label("".into());
        ui.set_confirm_third_primary(false);
        ui.set_confirm_check_label("".into());
        ui.set_confirm_checked(false);
        ui.set_confirm_title("放弃未保存的修改".into());
        ui.set_confirm_message(format!("文件「{name}」有未保存的修改，关闭后将丢失。").into());
        ui.set_confirm_label("放弃修改".into());
        ui.set_confirm_open(true);
    } else {
        close_file_editor(ui, st);
    }
}

/// 保存文件编辑器内容（保存按钮 / Ctrl+S 共用）。
fn request_save_file_editor(ui: &AppWindow, st: &mut Inner) {
    let token = st.backend.next_token();
    let mut job_opt = None;
    if let Some(ed) = st.file_editor.as_mut() {
        if ed.loading || ed.binary || ed.saving || ed.kind != "text" || !ed.editable {
            return;
        }
        if ed.error.is_some() && ed.content.is_empty() && ed.saved_content.is_empty() {
            return;
        }
        ed.saving = true;
        ed.save_token = token;
        ed.error = None;
        job_opt = Some(FileJob::WriteFile {
            proto: ed.proto,
            sid: ed.sid.clone(),
            path: ed.path.clone(),
            content: ed.content.clone(),
        });
    }
    if let Some(job) = job_opt {
        push_file_editor(ui, st);
        st.backend.spawn_file_job(token, job);
    }
}

fn open_file_editor_path(
    ui: &AppWindow,
    st: &mut Inner,
    tab_id: Option<i32>,
    proto: Protocol,
    sid: Option<String>,
    path: String,
    name: String,
) {
    terminal::clear_focus(st);
    let token = st.backend.next_token();
    let ed = FileEditorState {
        tab_id,
        proto,
        sid: sid.clone(),
        path: path.clone(),
        name,
        content: String::new(),
        saved_content: String::new(),
        binary: false,
        size: 0,
        loading: true,
        saving: false,
        load_token: token,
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
    };
    st.file_editor = Some(ed);
    st.file_editor_open = true;
    st.backend.spawn_file_job(
        token,
        FileJob::Inspect {
            proto,
            sid,
            path,
            nested: None,
        },
    );
    push_file_editor(ui, st);
}

/// 重新向服务请求查看当前文件（进入/退出压缩包层级时共用）。
fn reinspect_file_editor(ui: &AppWindow, st: &mut Inner) {
    let Some(ed) = st.file_editor.as_mut() else {
        return;
    };
    let token = st.backend.next_token();
    ed.loading = true;
    ed.error = None;
    ed.load_token = token;
    let job = FileJob::Inspect {
        proto: ed.proto,
        sid: ed.sid.clone(),
        path: ed.path.clone(),
        nested: if ed.nested_path.is_empty() {
            None
        } else {
            Some(ed.nested_path.clone())
        },
    };
    st.backend.spawn_file_job(token, job);
    push_file_editor(ui, st);
}

/// 文本预览渲染内容：合法 JSON/JSONC 自动格式化，其余保持原文。
fn render_editor_content(content: &str) -> String {
    let trimmed = content.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Some(value) = parse_json_lenient(trimmed) {
            return serde_json::to_string_pretty(&value).unwrap_or_else(|_| content.to_string());
        }
    }
    content.to_string()
}

/// 去除 JSONC 注释（// 与 /* */）及尾随逗号，保留字符串内容。
fn strip_json_comments_trailing_commas(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escape = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        out.push(c);
        i += 1;
    }
    // 第二轮移除对象/数组尾随逗号（跳过字符串）。
    let vals: Vec<char> = out.chars().collect();
    let mut cleaned = String::with_capacity(out.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escape = false;
    while i < vals.len() {
        let c = vals[i];
        if in_string {
            cleaned.push(c);
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            cleaned.push(c);
            i += 1;
            continue;
        }
        if c == ',' {
            let mut j = i + 1;
            while j < vals.len() && vals[j].is_whitespace() {
                j += 1;
            }
            if j < vals.len() && (vals[j] == '}' || vals[j] == ']') {
                i += 1;
                continue;
            }
        }
        cleaned.push(c);
        i += 1;
    }
    cleaned
}

/// 尝试解析 JSON；失败时按 JSONC（去注释/尾随逗号）再试一次。
fn parse_json_lenient(src: &str) -> Option<serde_json::Value> {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(src.trim()) {
        return Some(v);
    }
    let stripped = strip_json_comments_trailing_commas(src);
    serde_json::from_str::<serde_json::Value>(stripped.trim()).ok()
}

/// 编辑/预览语言（按扩展名）。
fn detect_editor_lang(name: &str) -> &'static str {
    match editor_ext(name).as_str() {
        "json" | "jsonc" | "geojson" | "webmanifest" => "json",
        "js" | "mjs" | "cjs" | "jsx" => "js",
        "ts" | "tsx" | "mts" | "cts" => "ts",
        "css" | "scss" | "less" => "css",
        "html" | "htm" | "xhtml" => "html",
        "xml" | "xsd" | "xsl" => "xml",
        "svg" => "svg",
        "sql" => "sql",
        "md" | "markdown" => "md",
        "csv" => "csv",
        "tsv" => "tsv",
        _ => "text",
    }
}

fn editor_lang_label(lang: &str) -> &'static str {
    match lang {
        "json" => "JSON",
        "js" => "JavaScript",
        "ts" => "TypeScript",
        "css" => "CSS",
        "html" => "HTML",
        "xml" => "XML",
        "svg" => "SVG",
        "sql" => "SQL",
        "md" => "Markdown",
        "csv" => "CSV",
        "tsv" => "TSV",
        _ => "文本",
    }
}

fn can_beautify_lang(lang: &str) -> bool {
    matches!(
        lang,
        "json" | "js" | "ts" | "css" | "html" | "xml" | "svg" | "sql"
    )
}

fn beautify_js(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut indent: usize = 0;
    let mut paren_depth: usize = 0;
    let mut i = 0usize;
    let n = chars.len();
    let trim_spaces = |s: &mut String| {
        while s.ends_with(' ') || s.ends_with('\t') {
            s.pop();
        }
    };
    let nl = |out: &mut String, indent: usize| {
        while out.ends_with(' ') || out.ends_with('\t') {
            out.pop();
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for _ in 0..indent {
            out.push_str("  ");
        }
    };
    while i < n {
        let ch = chars[i];
        let next = if i + 1 < n { chars[i + 1] } else { '\0' };
        if ch == '/' && next == '/' {
            let start = i;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            out.extend(&chars[start..i]);
            if i < n && chars[i] == '\n' {
                i += 1;
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == '/' && next == '*' {
            let start = i;
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(n);
            out.extend(&chars[start..i]);
            continue;
        }
        if ch == '\'' || ch == '"' || ch == '`' {
            let quote = ch;
            let start = i;
            i += 1;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.extend(&chars[start..i.min(n)]);
            continue;
        }
        if ch == '(' {
            paren_depth += 1;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ')' {
            paren_depth = paren_depth.saturating_sub(1);
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '{' {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if j < n && chars[j] == '}' {
                if !out.is_empty()
                    && !out
                        .chars()
                        .last()
                        .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{'))
                {
                    out.push(' ');
                }
                out.push_str("{}");
                i = j + 1;
                continue;
            }
            if !out.is_empty()
                && !out
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{'))
            {
                out.push(' ');
            }
            out.push('{');
            indent += 1;
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            nl(&mut out, indent);
            continue;
        }
        if ch == '}' {
            indent = indent.saturating_sub(1);
            nl(&mut out, indent);
            out.push('}');
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            let peek = if i < n { chars[i] } else { '\0' };
            if peek != '\0' && !matches!(peek, ';' | ',' | ')' | ']' | '.') {
                let rest: String = chars[i..(i + 7).min(n)].iter().collect();
                let is_kw = ["else", "catch", "finally", "while"]
                    .iter()
                    .any(|k| rest.starts_with(k));
                if is_kw {
                    out.push(' ');
                } else {
                    nl(&mut out, indent);
                }
            }
            continue;
        }
        if ch == ';' && paren_depth == 0 {
            out.push(';');
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            if i < n && chars[i] != '}' {
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == '\r' || ch == '\n' {
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            let indent_now = format!("\n{}", "  ".repeat(indent));
            if i < n
                && chars[i] != '}'
                && !out.trim().is_empty()
                && !out.ends_with(&indent_now)
            {
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == ' ' || ch == '\t' {
            if !out.is_empty()
                && !out
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '['))
            {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    trim_spaces(&mut out);
    format!("{}\n", out.trim())
}

fn beautify_css(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut indent: usize = 0;
    let mut i = 0usize;
    let n = chars.len();
    let nl = |out: &mut String, indent: usize| {
        while out.ends_with(' ') || out.ends_with('\t') {
            out.pop();
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for _ in 0..indent {
            out.push_str("  ");
        }
    };
    while i < n {
        let ch = chars[i];
        if ch == '/' && i + 1 < n && chars[i + 1] == '*' {
            let start = i;
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(n);
            out.extend(&chars[start..i]);
            nl(&mut out, indent);
            continue;
        }
        if ch == '\'' || ch == '"' {
            let q = ch;
            let start = i;
            i += 1;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.extend(&chars[start..i.min(n)]);
            continue;
        }
        if ch == '{' {
            while out.ends_with(' ') || out.ends_with('\t') {
                out.pop();
            }
            out.push_str(" {");
            indent += 1;
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            nl(&mut out, indent);
            continue;
        }
        if ch == '}' {
            indent = indent.saturating_sub(1);
            nl(&mut out, indent);
            out.push('}');
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            if i < n {
                out.push('\n');
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == ';' {
            out.push(';');
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            if i < n && chars[i] != '}' {
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == ':' && indent > 0 {
            out.push_str(": ");
            i += 1;
            while i < n && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty()
                && !out
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '{' | ';' | ':'))
            {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    format!("{}\n", out.trim())
}

fn beautify_xml_html(src: &str) -> String {
    let mut normalized = String::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0usize;
    let n = chars.len();
    while i < n {
        let ch = chars[i];
        normalized.push(ch);
        if ch == '>' {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if j < n && chars[j] == '<' {
                normalized.push('\n');
                i = j;
                continue;
            }
        }
        i += 1;
    }
    // 拆分标签与文本（保持 <tag> 内的 > 处理简单场景）。
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_tag = false;
    for ch in normalized.chars() {
        if ch == '<' {
            if !cur.trim().is_empty() {
                tokens.push(cur.trim().to_string());
            }
            cur.clear();
            in_tag = true;
            cur.push(ch);
        } else if ch == '>' && in_tag {
            cur.push(ch);
            tokens.push(cur.clone());
            cur.clear();
            in_tag = false;
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        tokens.push(cur.trim().to_string());
    }
    let void_tags = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    let mut lines: Vec<String> = Vec::new();
    let mut indent: usize = 0;
    for tok in tokens {
        if tok.is_empty() {
            continue;
        }
        let pad = "  ".repeat(indent);
        if tok.starts_with("</") {
            indent = indent.saturating_sub(1);
            let pad = "  ".repeat(indent);
            lines.push(format!("{pad}{tok}"));
        } else if tok.starts_with("<?") || tok.starts_with("<!") || tok.ends_with("/>") {
            lines.push(format!("{pad}{tok}"));
        } else if tok.starts_with('<') {
            lines.push(format!("{pad}{tok}"));
            let inner = tok.trim_start_matches('<');
            let tag_end = inner
                .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
                .unwrap_or(inner.len());
            let tag_name = inner[..tag_end].to_ascii_lowercase();
            if !void_tags.contains(&tag_name.as_str()) {
                indent += 1;
            }
        } else {
            lines.push(format!("{pad}{tok}"));
        }
    }
    format!("{}\n", lines.join("\n"))
}

fn beautify_sql(src: &str) -> String {
    let collapsed: Vec<&str> = src.split_whitespace().collect();
    let collapsed = collapsed.join(" ");
    let keywords: &[&str] = &[
        "SELECT",
        "FROM",
        "WHERE",
        "INNER JOIN",
        "LEFT JOIN",
        "RIGHT JOIN",
        "FULL JOIN",
        "JOIN",
        "ON",
        "GROUP BY",
        "HAVING",
        "ORDER BY",
        "LIMIT",
        "OFFSET",
        "UNION ALL",
        "UNION",
        "INSERT INTO",
        "VALUES",
        "UPDATE",
        "SET",
        "DELETE FROM",
        "AND",
        "OR",
    ];
    // 词法扫描：保留字符串，遇到关键字前后换行。
    let chars: Vec<char> = collapsed.chars().collect();
    let mut tokens: Vec<(String, bool)> = Vec::new(); // (text, is_space)
    let mut i = 0usize;
    let n = chars.len();
    while i < n {
        let ch = chars[i];
        if ch == '\'' || ch == '"' {
            let q = ch;
            let start = i;
            i += 1;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push((chars[start..i.min(n)].iter().collect(), false));
        } else if ch.is_whitespace() {
            let start = i;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            let _ = start;
            tokens.push((" ".to_string(), true));
        } else if ch.is_alphanumeric() || ch == '_' {
            let start = i;
            while i < n && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            tokens.push((chars[start..i].iter().collect(), false));
        } else {
            tokens.push((ch.to_string(), false));
            i += 1;
        }
    }
    let upper = |s: &str| s.to_ascii_uppercase();
    let mut out = String::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let (text, is_space) = &tokens[idx];
        if *is_space {
            if !out.ends_with('\n') && !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            idx += 1;
            continue;
        }
        // 匹配多词关键字（需后续空格+词）
        let mut matched: Option<(&str, usize)> = None;
        if text.chars().all(|c| c.is_ascii_alphabetic() || c == '_') {
            for kw in keywords {
                let parts: Vec<&str> = kw.split(' ').collect();
                if upper(text) != parts[0] {
                    continue;
                }
                let mut tpos = idx;
                let mut ok = true;
                for part in parts.iter().skip(1) {
                    let mut p = tpos + 1;
                    if p < tokens.len() && tokens[p].1 {
                        p += 1;
                    }
                    if p < tokens.len()
                        && !tokens[p].1
                        && upper(&tokens[p].0) == *part
                    {
                        tpos = p;
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    matched = Some((kw, tpos));
                    break;
                }
            }
        }
        if let Some((kw, end)) = matched {
            let prefix = if matches!(kw, "AND" | "OR" | "ON") {
                "\n  "
            } else {
                "\n"
            };
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(prefix);
            } else if out.is_empty() {
                // 首个关键字不加前导换行
            } else {
                out.push_str(prefix.trim_start_matches('\n'));
            }
            out.push_str(kw);
            idx = end + 1;
            continue;
        }
        let t = text.clone();
        if t == ";" {
            out.push_str(";\n\n");
            idx += 1;
            continue;
        }
        out.push_str(&t);
        idx += 1;
    }
    let cleaned: Vec<String> = out
        .lines()
        .map(|l| l.trim_end().to_string())
        .collect();
    format!("{}\n", cleaned.join("\n").trim())
}

fn beautify_code(src: &str, lang: &str) -> Result<String, String> {
    match lang {
        "json" => {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(src.trim()) {
                let pretty = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
                return Ok(format!("{pretty}\n"));
            }
            let stripped = strip_json_comments_trailing_commas(src);
            let v = serde_json::from_str::<serde_json::Value>(stripped.trim())
                .map_err(|e| format!("JSON 解析失败：{e}"))?;
            let pretty = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
            // JSONC：注释会被移除，保留格式化结果。
            Ok(format!("{pretty}\n"))
        }
        "js" | "ts" => Ok(beautify_js(src)),
        "css" => Ok(beautify_css(src)),
        "html" | "xml" | "svg" => Ok(beautify_xml_html(src)),
        "sql" => Ok(beautify_sql(src)),
        _ => Err("当前文件类型不支持美化".into()),
    }
}

/// 将 base64 图片附件解码为 Slint 预览图。
fn decode_attachment_preview(mime: &str, base64_data: &str) -> Option<slint::Image> {
    let data_url = format!("data:{mime};base64,{base64_data}");
    decode_data_url_image(&data_url)
}

fn decode_data_url_image(data_url: &str) -> Option<slint::Image> {
    decode_data_url_image_dims(data_url).map(|(img, _, _)| img)
}

const MAX_PREVIEW_IMAGE_DIM: u32 = 16384;
const MAX_PREVIEW_IMAGE_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_PREVIEW_IMAGE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SVG_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

/// 限制大小的图片解码：防止超大尺寸/解压炸弹拖垮 UI 线程。
fn decode_preview_image_bytes(bytes: &[u8]) -> Option<image::RgbaImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes));
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PREVIEW_IMAGE_DIM);
    limits.max_image_height = Some(MAX_PREVIEW_IMAGE_DIM);
    limits.max_alloc = Some(MAX_PREVIEW_IMAGE_ALLOC_BYTES);
    reader.limits(limits);
    let decoded = reader
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let (w, h) = (decoded.width(), decoded.height());
    if w == 0 || h == 0 || w > MAX_PREVIEW_IMAGE_DIM || h > MAX_PREVIEW_IMAGE_DIM {
        return None;
    }
    let pixels = (w as u64).checked_mul(h as u64)?;
    if pixels > MAX_PREVIEW_IMAGE_PIXELS {
        return None;
    }
    let rgba = decoded.to_rgba8();
    if rgba.as_raw().len() as u64 > MAX_PREVIEW_IMAGE_PIXELS * 4 {
        return None;
    }
    Some(rgba)
}

fn svg_preview_image(content: &str) -> Option<slint::Image> {
    if content.len() > MAX_SVG_PREVIEW_BYTES {
        return None;
    }
    slint::Image::load_from_svg_data(content.as_bytes()).ok()
}

/// 解码 data URL 图片，同时返回原始像素尺寸（图片查看器 1:1 显示用）。
fn decode_data_url_image_dims(data_url: &str) -> Option<(slint::Image, u32, u32)> {
    let (_, b64) = data_url.split_once(',')?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    let decoded = decode_preview_image_bytes(&bytes)?;
    let (w, h) = decoded.dimensions();
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
    buf.make_mut_bytes().copy_from_slice(decoded.as_raw());
    Some((slint::Image::from_rgba8(buf), w, h))
}

/// 解析 Markdown 行内标记为带样式片段（不静默删除标记）：
/// kind: 0 普通 / 1 行内代码 / 2 粗体 / 3 斜体 / 4 链接。
fn parse_markdown_spans(line: &str) -> Vec<MarkdownSpan> {
    let chars: Vec<char> = line.chars().collect();
    let mut spans: Vec<MarkdownSpan> = Vec::new();
    let mut plain = String::new();
    let push_plain = |spans: &mut Vec<MarkdownSpan>, plain: &mut String| {
        if !plain.is_empty() {
            spans.push(MarkdownSpan {
                text: std::mem::take(plain).into(),
                kind: 0,
            });
        }
    };
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(end) = (i + 1..chars.len()).find(|&k| chars[k] == '`') {
                push_plain(&mut spans, &mut plain);
                spans.push(MarkdownSpan {
                    text: chars[i + 1..end].iter().collect::<String>().into(),
                    kind: 1,
                });
                i = end + 1;
                continue;
            }
        }
        if (chars[i] == '*' || chars[i] == '_')
            && i + 1 < chars.len()
            && chars[i + 1] == chars[i]
        {
            let m = chars[i];
            if let Some(end) =
                (i + 2..chars.len().saturating_sub(1)).find(|&k| chars[k] == m && chars[k + 1] == m)
            {
                push_plain(&mut spans, &mut plain);
                spans.push(MarkdownSpan {
                    text: chars[i + 2..end].iter().collect::<String>().into(),
                    kind: 2,
                });
                i = end + 2;
                continue;
            }
        }
        if chars[i] == '*' || chars[i] == '_' {
            let m = chars[i];
            if let Some(end) = (i + 1..chars.len()).find(|&k| chars[k] == m) {
                if end > i + 1 {
                    push_plain(&mut spans, &mut plain);
                    spans.push(MarkdownSpan {
                        text: chars[i + 1..end].iter().collect::<String>().into(),
                        kind: 3,
                    });
                    i = end + 1;
                    continue;
                }
            }
        }
        if chars[i] == '[' {
            if let Some(close) = (i + 1..chars.len()).find(|&k| chars[k] == ']') {
                if chars.get(close + 1) == Some(&'(') {
                    if let Some(end) = (close + 2..chars.len()).find(|&k| chars[k] == ')') {
                        let text: String = chars[i + 1..close].iter().collect();
                        let url: String = chars[close + 2..end].iter().collect();
                        let label = if text.is_empty() { url } else { text };
                        push_plain(&mut spans, &mut plain);
                        spans.push(MarkdownSpan {
                            text: label.into(),
                            kind: 4,
                        });
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        plain.push(chars[i]);
        i += 1;
    }
    push_plain(&mut spans, &mut plain);
    if spans.is_empty() {
        spans.push(MarkdownSpan {
            text: "".into(),
            kind: 0,
        });
    }
    spans
}

fn markdown_row(kind: i32, line: &str, inline: bool) -> MarkdownPreviewRow {
    if !inline {
        return MarkdownPreviewRow {
            kind,
            text: line.to_string().into(),
            spans: model(vec![MarkdownSpan {
                text: line.to_string().into(),
                kind: 0,
            }]),
        };
    }
    let spans = parse_markdown_spans(line);
    let text: String = spans
        .iter()
        .map(|s| s.text.to_string())
        .collect::<Vec<_>>()
        .join("");
    MarkdownPreviewRow {
        kind,
        text: text.into(),
        spans: model(spans),
    }
}

/// 把 Markdown 解析成带样式的预览行（供 Slint 逐行渲染）。
fn build_markdown_rows(source: &str) -> Vec<MarkdownPreviewRow> {
    let mut rows = Vec::new();
    let mut in_code = false;
    for line in source.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            rows.push(markdown_row(6, line, false));
            continue;
        }
        let t = trimmed.trim_start();
        if t.is_empty() {
            rows.push(markdown_row(9, "", false));
        } else if let Some(rest) = t.strip_prefix("### ") {
            rows.push(markdown_row(3, rest, true));
        } else if let Some(rest) = t.strip_prefix("## ") {
            rows.push(markdown_row(2, rest, true));
        } else if let Some(rest) = t.strip_prefix("# ") {
            rows.push(markdown_row(1, rest, true));
        } else if matches!(t, "---" | "***" | "___") {
            rows.push(markdown_row(8, "", false));
        } else if let Some(rest) = t.strip_prefix("> ") {
            rows.push(markdown_row(7, rest, true));
        } else if let Some(rest) = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| t.strip_prefix("+ "))
        {
            rows.push(markdown_row(4, rest, true));
        } else if let Some(dot) = t.find(". ") {
            if dot > 0 && t[..dot].chars().all(|c| c.is_ascii_digit()) {
                let mut spans = vec![MarkdownSpan {
                    text: format!("{} ", &t[..=dot]).into(),
                    kind: 0,
                }];
                spans.extend(parse_markdown_spans(&t[dot + 2..]));
                let text: String = spans
                    .iter()
                    .map(|s| s.text.to_string())
                    .collect::<Vec<_>>()
                    .join("");
                rows.push(MarkdownPreviewRow {
                    kind: 5,
                    text: text.into(),
                    spans: model(spans),
                });
            } else {
                rows.push(markdown_row(0, t, true));
            }
        } else {
            rows.push(markdown_row(0, t, true));
        }
    }
    rows
}

fn editor_ext(name: &str) -> String {
    name.rsplit('.')
        .next()
        .filter(|e| *e != name)
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 解析 CSV/TSV 行（RFC 4180 风格：引号字段可跨行、"" 转义；跳过全空行）。
fn parse_csv_rows(content: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let chars: Vec<char> = content.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if in_quotes {
            if ch == '"' {
                if i + 1 < chars.len() && chars[i + 1] == '"' {
                    field.push('"');
                    i += 2;
                    continue;
                }
                in_quotes = false;
                i += 1;
                continue;
            }
            field.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && field.is_empty() {
            in_quotes = true;
            i += 1;
            continue;
        }
        if ch == delimiter {
            row.push(std::mem::take(&mut field));
            i += 1;
            continue;
        }
        if ch == '\r' || ch == '\n' {
            if ch == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
                i += 1;
            }
            row.push(std::mem::take(&mut field));
            if row.iter().any(|c| !c.trim().is_empty()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
            i += 1;
            continue;
        }
        field.push(ch);
        i += 1;
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        if row.iter().any(|c| !c.trim().is_empty()) {
            rows.push(row);
        }
    }
    rows
}

/// 把 CSV 转成绝对定位的表格单元格（限行/限列，支持横向滚动；返回截断提示）。
fn build_csv_cells(content: &str, delimiter: char) -> (Vec<CsvCellRow>, f32, f32, String) {
    const MAX_ROWS: usize = 2000;
    const MAX_COLS: usize = 100;
    const ROW_H: f32 = 24.0;
    let all_rows = parse_csv_rows(content, delimiter);
    let total_rows = all_rows.len();
    let total_cols = all_rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut rows = all_rows;
    rows.truncate(MAX_ROWS);
    let cols = total_cols.min(MAX_COLS);
    let mut widths = vec![60.0f32; cols];
    for row in &rows {
        for (c, cell) in row.iter().take(cols).enumerate() {
            let w = (cell.chars().count() as f32 * 7.0 + 18.0).clamp(60.0, 320.0);
            widths[c] = widths[c].max(w);
        }
    }
    let mut xs = Vec::with_capacity(cols);
    let mut acc = 0.0f32;
    for w in &widths {
        xs.push(acc);
        acc += *w;
    }
    let mut cells = Vec::new();
    for (r, row) in rows.iter().enumerate() {
        for c in 0..cols {
            cells.push(CsvCellRow {
                x: xs[c],
                y: r as f32 * ROW_H,
                w: widths[c],
                h: ROW_H,
                text: row.get(c).cloned().unwrap_or_default().into(),
                header: r == 0,
                zebra: r % 2 == 1,
            });
        }
    }
    let mut trunc = String::new();
    if total_rows > MAX_ROWS || total_cols > MAX_COLS {
        let mut parts: Vec<String> = Vec::new();
        if total_rows > MAX_ROWS {
            parts.push(format!(
                "共 {total_rows} 行，表格仅显示前 {MAX_ROWS} 行（其余 {} 行未显示）",
                total_rows - MAX_ROWS
            ));
        }
        if total_cols > MAX_COLS {
            parts.push(format!(
                "共 {total_cols} 列，表格仅显示前 {MAX_COLS} 列（其余 {} 列未显示）",
                total_cols - MAX_COLS
            ));
        }
        trunc = parts.join("；") + "，可切换查看全文";
    }
    (cells, acc, rows.len() as f32 * ROW_H, trunc)
}

/// 简单 CSV/TSV 表格排版（支持双引号字段与转义引号），用于表格预览。
fn render_csv_table(content: &str, delimiter: char) -> String {
    fn parse_line(line: &str, delim: char) -> Vec<String> {
        let mut cells = Vec::new();
        let mut cur = String::new();
        let mut chars = line.chars().peekable();
        let mut in_quotes = false;
        while let Some(c) = chars.next() {
            if in_quotes {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        cur.push('"');
                        chars.next();
                    } else {
                        in_quotes = false;
                    }
                } else {
                    cur.push(c);
                }
            } else if c == '"' && cur.is_empty() {
                in_quotes = true;
            } else if c == delim {
                cells.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
        }
        cells.push(cur);
        cells
    }
    let rows: Vec<Vec<String>> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            parse_line(l, delimiter)
                .into_iter()
                .map(|c| c.trim().to_string())
                .collect()
        })
        .collect();
    if rows.is_empty() {
        return content.to_string();
    }
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in &rows {
        let mut line = String::new();
        for (i, width) in widths.iter().enumerate() {
            let cell = row.get(i).map(String::as_str).unwrap_or("");
            line.push_str(cell);
            if i + 1 < cols {
                let pad = width.saturating_sub(cell.chars().count()) + 2;
                line.push_str(&" ".repeat(pad));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Markdown 预览转纯文本：标题分隔、列表圆点、行内强调/代码/链接清理，保留结构。
fn render_markdown_preview(content: &str) -> String {
    fn strip_inline(s: &str) -> String {
        let mut out = String::new();
        let chars: Vec<char> = s.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            if chars[i] == '[' {
                if let Some(close) = chars[i + 1..].iter().position(|c| *c == ']') {
                    let text_end = i + 1 + close;
                    if chars.get(text_end + 1) == Some(&'(') {
                        if let Some(paren) = chars[text_end + 2..].iter().position(|c| *c == ')') {
                            let url_end = text_end + 2 + paren;
                            let label: String = chars[i + 1..text_end].iter().collect();
                            let url: String = chars[text_end + 2..url_end].iter().collect();
                            out.push_str(&label);
                            if !url.is_empty() {
                                out.push_str(&format!(" ({url})"));
                            }
                            i = url_end + 1;
                            continue;
                        }
                    }
                }
            }
            if chars[i] == '*' || chars[i] == '`' || chars[i] == '_' {
                i += 1;
                continue;
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    }
    let mut out = String::new();
    let mut in_code = false;
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            out.push_str("───── 代码块 ─────\n");
            continue;
        }
        if in_code {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("### ") {
            out.push_str("▸ ");
            out.push_str(&strip_inline(rest));
            out.push('\n');
        } else if let Some(rest) = trimmed.strip_prefix("## ") {
            out.push_str("■ ");
            out.push_str(&strip_inline(rest));
            out.push('\n');
            out.push_str("────────────────────────────\n");
        } else if let Some(rest) = trimmed.strip_prefix("# ") {
            out.push_str("█ ");
            out.push_str(&strip_inline(rest).to_uppercase());
            out.push('\n');
            out.push_str("════════════════════════════\n");
        } else if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            out.push_str("  • ");
            out.push_str(&strip_inline(rest));
            out.push('\n');
        } else if let Some(rest) = trimmed.strip_prefix("> ") {
            out.push_str("  │ ");
            out.push_str(&strip_inline(rest));
            out.push('\n');
        } else {
            out.push_str(&strip_inline(line));
            out.push('\n');
        }
    }
    out
}

/// 高亮/源码预览：带行号的等宽文本（便于逐行阅读，保留原文）。
fn render_code_numbered(content: &str) -> String {
    let mut out = String::new();
    for (i, line) in content.lines().enumerate() {
        out.push_str(&format!("{:>4} │ {}\n", i + 1, line));
    }
    out
}

/// 彩色词法高亮：按行生成最多 8 个 token 段（关键字/字符串/注释/数字/标点/普通）。
fn build_syntax_lines(source: &str) -> Vec<SyntaxLineRow> {
    const KEYWORDS: &[&str] = &[
        "fn",
        "let",
        "mut",
        "const",
        "var",
        "function",
        "def",
        "return",
        "if",
        "else",
        "for",
        "while",
        "loop",
        "break",
        "continue",
        "import",
        "export",
        "from",
        "class",
        "struct",
        "impl",
        "pub",
        "use",
        "mod",
        "async",
        "await",
        "match",
        "true",
        "false",
        "null",
        "nil",
        "None",
        "True",
        "False",
        "select",
        "where",
        "insert",
        "update",
        "delete",
        "echo",
        "set",
        "local",
        "then",
        "fi",
        "do",
        "done",
        "end",
        "try",
        "catch",
        "throw",
        "new",
        "this",
        "self",
        "in",
        "is",
        "not",
        "and",
        "or",
        "as",
        "type",
        "interface",
        "enum",
        "static",
        "sudo",
        "cd",
        "ls",
        "cat",
        "grep",
        "ssh",
    ];
    fn push_span(spans: &mut Vec<(String, i32)>, text: String, kind: i32) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = spans.last_mut() {
            if last.1 == kind {
                last.0.push_str(&text);
                return;
            }
        }
        if spans.len() >= 8 {
            if let Some(last) = spans.last_mut() {
                last.0.push_str(&text);
            }
            return;
        }
        spans.push((text, kind));
    }
    let mut out = Vec::new();
    // 跨行状态：块注释 /* ... */ 与三引号字符串（单/双引号各三个）。
    let mut block_comment = false;
    let mut triple: Option<char> = None;
    for (line_idx, line) in source.lines().enumerate() {
        let chars: Vec<char> = line.chars().collect();
        let mut spans: Vec<(String, i32)> = Vec::new();
        let mut i = 0usize;
        while i < chars.len() {
            // 延续上一行的块注释
            if block_comment {
                let start = i;
                while i < chars.len() {
                    if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                        i += 2;
                        block_comment = false;
                        break;
                    }
                    i += 1;
                }
                push_span(&mut spans, chars[start..i].iter().collect(), 3);
                continue;
            }
            // 延续上一行的三引号字符串
            if let Some(q) = triple {
                let start = i;
                while i < chars.len() {
                    if chars[i] == q
                        && i + 2 < chars.len()
                        && chars[i + 1] == q
                        && chars[i + 2] == q
                    {
                        i += 3;
                        triple = None;
                        break;
                    }
                    i += 1;
                }
                push_span(&mut spans, chars[start..i].iter().collect(), 2);
                continue;
            }
            let c = chars[i];
            // 块注释开始
            if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                let start = i;
                i += 2;
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                block_comment = !closed;
                push_span(&mut spans, chars[start..i].iter().collect(), 3);
                continue;
            }
            if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                let rest: String = chars[i..].iter().collect();
                push_span(&mut spans, rest, 3);
                break;
            }
            if c == '#' && chars[..i].iter().all(|ch| ch.is_whitespace()) {
                let rest: String = chars[i..].iter().collect();
                push_span(&mut spans, rest, 3);
                break;
            }
            if c == '"' || c == '\'' || c == '`' {
                let quote = c;
                let start = i;
                // 三引号字符串：本行未闭合时延续到后续行。
                if i + 2 < chars.len() && chars[i + 1] == quote && chars[i + 2] == quote {
                    i += 3;
                    let mut closed = false;
                    while i < chars.len() {
                        if chars[i] == quote
                            && i + 2 < chars.len()
                            && chars[i + 1] == quote
                            && chars[i + 2] == quote
                        {
                            i += 3;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    triple = if closed { None } else { Some(quote) };
                    push_span(&mut spans, chars[start..i].iter().collect(), 2);
                    continue;
                }
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 2;
                        continue;
                    }
                    if chars[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let lit: String = chars[start..i].iter().collect();
                push_span(&mut spans, lit, 2);
                continue;
            }
            if c.is_ascii_alphabetic() || c == '_' {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                let kind = if KEYWORDS.contains(&word.as_str()) {
                    1
                } else {
                    0
                };
                push_span(&mut spans, word, kind);
                continue;
            }
            if c.is_ascii_digit() {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
                {
                    i += 1;
                }
                let num: String = chars[start..i].iter().collect();
                push_span(&mut spans, num, 4);
                continue;
            }
            if c == ' ' || c == '\t' {
                let start = i;
                while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                    i += 1;
                }
                let ws = chars[start..i]
                    .iter()
                    .map(|ch| {
                        if *ch == '\t' {
                            "\u{00A0}\u{00A0}\u{00A0}\u{00A0}"
                        } else {
                            "\u{00A0}"
                        }
                    })
                    .collect::<String>();
                if let Some(last) = spans.last_mut() {
                    last.0.push_str(&ws);
                } else {
                    push_span(&mut spans, ws, 0);
                }
                continue;
            }
            let start = i;
            while i < chars.len()
                && !chars[i].is_ascii_alphanumeric()
                && chars[i] != '_'
                && !chars[i].is_whitespace()
                && !matches!(chars[i], '"' | '\'' | '`')
            {
                if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                    break;
                }
                i += 1;
            }
            if i == start {
                i += 1;
            }
            let punct: String = chars[start..i].iter().collect();
            push_span(&mut spans, punct, 5);
        }
        let mut row = SyntaxLineRow {
            number: (line_idx + 1) as i32,
            t0: String::new().into(),
            k0: 0,
            t1: String::new().into(),
            k1: 0,
            t2: String::new().into(),
            k2: 0,
            t3: String::new().into(),
            k3: 0,
            t4: String::new().into(),
            k4: 0,
            t5: String::new().into(),
            k5: 0,
            t6: String::new().into(),
            k6: 0,
            t7: String::new().into(),
            k7: 0,
        };
        for (si, (text, kind)) in spans.into_iter().enumerate() {
            match si {
                0 => {
                    row.t0 = text.into();
                    row.k0 = kind;
                }
                1 => {
                    row.t1 = text.into();
                    row.k1 = kind;
                }
                2 => {
                    row.t2 = text.into();
                    row.k2 = kind;
                }
                3 => {
                    row.t3 = text.into();
                    row.k3 = kind;
                }
                4 => {
                    row.t4 = text.into();
                    row.k4 = kind;
                }
                5 => {
                    row.t5 = text.into();
                    row.k5 = kind;
                }
                6 => {
                    row.t6 = text.into();
                    row.k6 = kind;
                }
                _ => {
                    row.t7 = text.into();
                    row.k7 = kind;
                }
            }
        }
        out.push(row);
    }
    out
}

/// 应用服务返回的文件查看结果（text / image / archive / hex）。
fn apply_inspect_result(ed: &mut FileEditorState, dto: jsh_app_service::FileInspectDto) {
    ed.kind = dto.kind.clone();
    ed.mime = dto.mime.clone();
    ed.size = dto.size;
    ed.editable = dto.editable;
    ed.error = None;
    ed.view_mode = 0;
    ed.preview_image = None;
    ed.preview_markdown = false;
    ed.highlight_content.clear();
    ed.json_tree = false;
    ed.json_expanded.clear();
    ed.json_query.clear();
    ed.image_zoom = 1.0;
    ed.image_rotation = 0;
    ed.image_bg = 0;
    ed.image_one_to_one = false;
    ed.image_natural = (0, 0);
    ed.image_pan = (0.0, 0.0);
    ed.archive_query.clear();
    ed.csv_preview = false;
    ed.hex_truncated = false;
    ed.svg_preview = false;
    ed.archive_truncated = false;
    ed.text_truncated = dto.truncated;
    // 嵌套压缩包条目按当前条目扩展名（而非外层压缩包文件名）判断预览类型。
    let active_name = if let Some(last) = ed.nested_path.last() {
        path_basename(last).to_string()
    } else if !ed.name.is_empty() {
        ed.name.clone()
    } else {
        path_basename(&ed.path).to_string()
    };
    let ext = editor_ext(&active_name);
    let lang = detect_editor_lang(&active_name);
    ed.lang = lang.to_string();
    match dto.kind.as_str() {
        "image" => {
            ed.binary = true;
            ed.content.clear();
            ed.saved_content.clear();
            ed.render_content.clear();
            ed.archive_entries.clear();
            ed.archive_format.clear();
            if let Some((img, w, h)) = dto.data_url.as_deref().and_then(decode_data_url_image_dims)
            {
                ed.preview_image = Some(img);
                ed.image_natural = (w, h);
            }
            if ed.preview_image.is_none() {
                ed.error = Some("图片解码失败或格式不受支持".into());
            }
        }
        "archive" => {
            ed.binary = true;
            ed.content.clear();
            ed.saved_content.clear();
            ed.render_content.clear();
            ed.archive_format = dto.archive_format.unwrap_or_default();
            ed.archive_entries = dto.entries;
            ed.archive_truncated = dto.truncated;
            ed.archive_dir.clear();
        }
        "hex" => {
            ed.binary = true;
            ed.editable = false;
            ed.hex_truncated = dto.truncated;
            ed.content = dto.content.clone();
            ed.saved_content = dto.content.clone();
            ed.render_content = dto.content;
            ed.archive_entries.clear();
            ed.archive_format.clear();
        }
        _ => {
            ed.binary = false;
            ed.editable = dto.editable;
            ed.content = dto.content.clone();
            ed.saved_content = dto.content.clone();
            ed.archive_entries.clear();
            ed.archive_format.clear();
            if ext == "svg" {
                // SVG 保留文本源码（可编辑时支持编辑/高亮/预览来回切换），不再强制只读图片。
                ed.render_content = render_editor_content(&dto.content);
                ed.highlight_content = render_code_numbered(&dto.content);
                if let Some(img) = svg_preview_image(&dto.content) {
                    ed.preview_image = Some(img);
                    ed.svg_preview = true;
                    ed.view_mode = 1;
                }
            } else if lang == "md" {
                ed.render_content = render_markdown_preview(&dto.content);
                ed.preview_markdown = true;
                ed.highlight_content = render_code_numbered(&dto.content);
                ed.view_mode = 1;
            } else if lang == "csv" || lang == "tsv" {
                ed.render_content =
                    render_csv_table(&dto.content, if lang == "tsv" { '\t' } else { ',' });
                ed.csv_preview = true;
                ed.highlight_content = render_code_numbered(&dto.content);
                ed.view_mode = 1;
            } else {
                ed.render_content = render_editor_content(&dto.content);
                ed.highlight_content = render_code_numbered(&dto.content);
            }
        }
    }
    // 重新应用文件内查找（若查找条打开）。
    if ed.find_open && !ed.find_text.trim().is_empty() {
        refresh_editor_find(ed);
    } else {
        ed.find_matches.clear();
        ed.find_index = 0;
        ed.find_result.clear();
    }
}

/// 更新文件内查找命中（按行匹配，大小写不敏感）。
fn refresh_editor_find(ed: &mut FileEditorState) {
    let needle = ed.find_text.trim().to_lowercase();
    ed.find_matches.clear();
    if needle.is_empty() {
        ed.find_index = 0;
        ed.find_result.clear();
        return;
    }
    if ed.kind == "text" || ed.kind == "hex" {
        for (i, line) in ed.content.lines().enumerate() {
            if line.to_lowercase().contains(&needle) {
                ed.find_matches.push(i + 1);
            }
        }
    }
    if ed.find_matches.is_empty() {
        ed.find_index = 0;
        ed.find_result = "无匹配".into();
    } else {
        if ed.find_index >= ed.find_matches.len() {
            ed.find_index = 0;
        }
        ed.find_result = format!(
            "{} / {} 处（第 {} 行）",
            ed.find_index + 1,
            ed.find_matches.len(),
            ed.find_matches[ed.find_index]
        );
    }
}

/// 压缩包当前层按 archive_dir 过滤后的可见条目（目录项按层级前缀直接子项显示）。
fn json_kind(v: &serde_json::Value) -> i32 {
    match v {
        serde_json::Value::Object(_) => 0,
        serde_json::Value::Array(_) => 1,
        serde_json::Value::String(_) => 2,
        serde_json::Value::Number(_) => 3,
        serde_json::Value::Bool(_) => 4,
        serde_json::Value::Null => 5,
    }
}

fn json_preview(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(m) => format!("{{… {} 个字段}}", m.len()),
        serde_json::Value::Array(a) => format!("[… {} 项]", a.len()),
        serde_json::Value::String(t) => {
            let mut t = t.clone();
            if t.chars().count() > 80 {
                t = t.chars().take(80).collect::<String>() + "…";
            }
            format!("\"{t}\"")
        }
        other => other.to_string(),
    }
}

fn json_has_children(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(m) => !m.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        _ => false,
    }
}

/// 子树中是否有节点（键名或值预览）包含检索词。
fn json_subtree_matches(v: &serde_json::Value, key: &str, query: &str) -> bool {
    if key.to_lowercase().contains(query) || json_preview(v).to_lowercase().contains(query) {
        return true;
    }
    match v {
        serde_json::Value::Object(m) => m
            .iter()
            .any(|(k, child)| json_subtree_matches(child, k, query)),
        serde_json::Value::Array(a) => a
            .iter()
            .enumerate()
            .any(|(i, child)| json_subtree_matches(child, &format!("[{i}]"), query)),
        _ => false,
    }
}

fn walk_json(
    v: &serde_json::Value,
    key: String,
    path: String,
    depth: i32,
    expanded: &HashSet<String>,
    query: &str,
    out: &mut Vec<JsonTreeRow>,
) {
    if out.len() >= 500 {
        return;
    }
    let has_children = json_has_children(v);
    let searching = !query.is_empty();
    if searching && !json_subtree_matches(v, &key, query) {
        return;
    }
    // 检索时自动展开命中路径；否则按用户展开状态（初始根节点已在展开集合中）。
    let is_expanded = expanded.contains(&path) || (searching && has_children);
    out.push(JsonTreeRow {
        path: path.clone().into(),
        key: key.into(),
        preview: json_preview(v).into(),
        depth,
        kind: json_kind(v),
        has_children,
        expanded: has_children && is_expanded,
    });
    if !has_children || !is_expanded {
        return;
    }
    match v {
        serde_json::Value::Object(m) => {
            for (k, child) in m {
                walk_json(
                    child,
                    k.clone(),
                    format!("{path}.{k}"),
                    depth + 1,
                    expanded,
                    query,
                    out,
                );
            }
        }
        serde_json::Value::Array(a) => {
            for (i, child) in a.iter().enumerate() {
                walk_json(
                    child,
                    format!("[{i}]"),
                    format!("{path}[{i}]"),
                    depth + 1,
                    expanded,
                    query,
                    out,
                );
            }
        }
        _ => {}
    }
}

/// 按 JSON 树路径（$ / $.a / $.a[0]）取值。
fn json_value_at<'a>(root: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut cur = root;
    let mut rest = path.strip_prefix('$')?;
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix('.') {
            let end = stripped.find(['.', '[']).unwrap_or(stripped.len());
            cur = cur.get(&stripped[..end])?;
            rest = &stripped[end..];
        } else {
            let stripped = rest.strip_prefix('[')?;
            let end = stripped.find(']')?;
            cur = cur.get(stripped[..end].parse::<usize>().ok()?)?;
            rest = &stripped[end + 1..];
        }
    }
    Some(cur)
}

/// 自检：最近一次 JSON 树复制的文本。
pub(crate) fn last_json_copy_for_test(inner: &Rc<RefCell<Inner>>) -> Option<String> {
    inner.borrow().last_json_copy.clone()
}

fn build_json_rows(source: &str, expanded: &HashSet<String>, query: &str) -> Vec<JsonTreeRow> {
    let Some(v) = parse_json_lenient(source) else {
        return Vec::new();
    };
    let q = query.trim().to_lowercase();
    let mut out = Vec::new();
    walk_json(&v, "$".into(), "$".into(), 0, expanded, &q, &mut out);
    out
}

/// 默认展开前两层容器节点（对应旧版 JSON 树 depth < 2 默认展开）。
fn json_collect_default_expanded(
    v: &serde_json::Value,
    path: &str,
    depth: i32,
    out: &mut HashSet<String>,
) {
    if depth >= 2 || !json_has_children(v) {
        return;
    }
    out.insert(path.to_string());
    match v {
        serde_json::Value::Object(m) => {
            for (k, child) in m {
                json_collect_default_expanded(child, &format!("{path}.{k}"), depth + 1, out);
            }
        }
        serde_json::Value::Array(a) => {
            for (i, child) in a.iter().enumerate() {
                json_collect_default_expanded(child, &format!("{path}[{i}]"), depth + 1, out);
            }
        }
        _ => {}
    }
}

fn json_collect_paths(v: &serde_json::Value, path: &str, out: &mut HashSet<String>) {
    if !json_has_children(v) {
        return;
    }
    out.insert(path.to_string());
    match v {
        serde_json::Value::Object(m) => {
            for (k, child) in m {
                json_collect_paths(child, &format!("{path}.{k}"), out);
            }
        }
        serde_json::Value::Array(a) => {
            for (i, child) in a.iter().enumerate() {
                json_collect_paths(child, &format!("{path}[{i}]"), out);
            }
        }
        _ => {}
    }
}

/// 压缩率（压缩后/原始）；目录或未知压缩大小时留空。
fn archive_ratio(size: u64, compressed: u64) -> String {
    if size == 0 || compressed == 0 {
        return String::new();
    }
    format!("{:.0}%", compressed as f64 * 100.0 / size as f64)
}

/// 自检：压缩率格式化。
pub(crate) fn archive_ratio_for_test(size: u64, compressed: u64) -> String {
    archive_ratio(size, compressed)
}

/// 按文件名与目录语义映射图标与色调（对齐原版 `ui/src/lib/fileKind.ts` + `fileIcon.tsx`）。
/// 色调：0=灰 1=琥珀 2=主题青绿 3=绿 4=蓝 5=橙 6=紫 7=红。
fn classify_file_icon(name: &str, is_dir: bool, expanded: bool) -> (&'static str, i32) {
    let trimmed = name.trim_matches(['/', '\\']);
    let lower = trimmed.to_ascii_lowercase();
    if is_dir {
        if trimmed.len() == 2 && trimmed.ends_with(':') {
            return ("hard-drive", 2);
        }
        return match lower.as_str() {
            "home" | "root" | "users" => ("home", 4),
            "etc" | ".config" | "config" | "conf" | ".vscode" | ".idea" => ("folder-cog", 0),
            ".ssh" | "ssh" | "keys" | "certs" | "ssl" | "tls" => ("folder-key", 1),
            ".git" | ".github" | ".gitlab" => ("folder-git", 2),
            "boot" | "dev" | "proc" | "sys" | "run" | "srv" | "usr" | "opt" | "var" | "mnt"
            | "snap" | "lib" | "lib32" | "lib64" | "libx32" => ("server", 4),
            "bin" | "sbin" => ("terminal", 3),
            "media" | "images" | "img" | "assets" | "pictures" => ("file-image", 3),
            "tmp" | "temp" | "cache" | ".cache" => ("clock", 0),
            "node_modules" | "packages" | "vendor" | "dist" | "build" | "target" => {
                ("package", 1)
            }
            "data" | "db" | "database" | "mysql" | "postgres" | "redis" => ("database", 4),
            "logs" | "log" => ("file-text", 1),
            _ => (if expanded { "folder-open" } else { "folder" }, 1),
        };
    }
    match lower.as_str() {
        ".bashrc" | ".zshrc" | ".profile" | ".bash_profile" | ".zprofile" | ".zshenv"
        | "makefile" | "cmakelists.txt" | "justfile" | "jenkinsfile" => return ("terminal", 3),
        "dockerfile" | "containerfile" | "docker-compose.yml" | "docker-compose.yaml"
        | "compose.yml" | "compose.yaml" => return ("package", 4),
        "cargo.toml" | "package.json" | "go.mod" | "pom.xml" | "requirements.txt" => {
            return ("package", 1)
        }
        ".gitignore" | ".gitattributes" | ".gitmodules" | ".gitconfig" => {
            return ("folder-git", 5)
        }
        ".env" | ".env.local" | ".env.example" | ".env.production" => return ("shield-check", 3),
        _ => {}
    }
    if lower.ends_with(".tar.gz")
        || lower.ends_with(".tar.bz2")
        || lower.ends_with(".tar.xz")
        || lower.ends_with(".tar.zst")
    {
        return ("file-archive", 1);
    }
    let ext = lower.rsplit('.').next().unwrap_or("");
    match ext {
        "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" => ("terminal", 3),
        "json" | "jsonc" | "json5" | "jsonl" | "yaml" | "yml" | "toml" | "ini" | "conf"
        | "cfg" | "properties" | "xml" => ("braces", 1),
        "zip" | "jar" | "war" | "ear" | "apk" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2"
        | "xz" | "zst" | "cab" | "whl" | "nupkg" | "vsix" => ("file-archive", 1),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" | "tif" | "tiff"
        | "avif" | "heic" => ("file-image", 3),
        "rs" => ("file-code", 7),
        "html" | "htm" | "css" | "scss" | "less" | "vue" | "svelte" | "jsx" | "tsx" | "js"
        | "mjs" | "cjs" | "java" => ("file-code", 5),
        "ts" | "mts" | "py" | "go" | "rb" | "php" | "cs" | "swift" | "kt" | "c" | "h" | "cc"
        | "cpp" | "hpp" | "lua" | "pl" | "dart" | "zig" | "slint" => ("file-code", 4),
        "md" | "markdown" | "txt" | "log" | "out" | "err" | "csv" | "tsv" | "diff" | "patch" => {
            ("file-text", 0)
        }
        "pdf" => ("file-text", 7),
        "doc" | "docx" | "rtf" => ("file-text", 4),
        "xls" | "xlsx" | "ods" => ("file-text", 3),
        "ppt" | "pptx" => ("file-text", 5),
        "db" | "sqlite" | "sqlite3" | "sql" | "dump" | "duckdb" => ("database", 4),
        "key" | "pem" | "ppk" | "pub" | "p12" | "pfx" => ("key", 1),
        "crt" | "cer" | "der" | "csr" => ("shield", 3),
        "gpg" | "asc" | "kdbx" => ("lock", 7),
        "exe" | "msi" | "dll" | "so" | "dylib" | "bin" | "elf" | "class" | "dat" | "iso"
        | "img" | "deb" | "rpm" => ("binary", 5),
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "mp3" | "wav" | "flac" | "ogg" => {
            ("file-image", 6)
        }
        _ => ("file", 0),
    }
}

fn archive_visible_entries(ed: &FileEditorState) -> Vec<(ArchiveEntryDto, String)> {
    let dir = ed.archive_dir.trim_matches('/');
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let query = ed.archive_query.trim().to_lowercase();
    if !query.is_empty() {
        // 有检索词时跨层级过滤全部条目。
        return ed
            .archive_entries
            .iter()
            .filter(|e| e.path.to_lowercase().contains(&query))
            .map(|e| (e.clone(), e.path.trim_matches('/').to_string()))
            .collect();
    }
    let mut dirs: std::collections::BTreeMap<String, (ArchiveEntryDto, String)> =
        std::collections::BTreeMap::new();
    let mut files: Vec<(ArchiveEntryDto, String)> = Vec::new();
    for e in &ed.archive_entries {
        let norm = e.path.trim_matches('/');
        if norm.is_empty() {
            continue;
        }
        let rel = if prefix.is_empty() {
            norm
        } else if let Some(rest) = norm.strip_prefix(&prefix) {
            rest
        } else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        if let Some((first, _)) = rel.split_once('/') {
            // ZIP/JAR 常省略显式目录项（仅含 io/netty/Foo.class）：自动合成直接子目录节点以便逐层展开。
            let dir_path = if prefix.is_empty() {
                first.to_string()
            } else {
                format!("{prefix}{first}")
            };
            dirs.entry(dir_path.clone()).or_insert_with(|| {
                (
                    ArchiveEntryDto {
                        path: dir_path.clone(),
                        name: first.to_string(),
                        is_dir: true,
                        size: 0,
                        compressed_size: 0,
                        is_archive: false,
                    },
                    dir_path,
                )
            });
        } else if e.is_dir {
            let dir_path = norm.to_string();
            dirs.insert(dir_path.clone(), (e.clone(), dir_path));
        } else {
            files.push((e.clone(), norm.to_string()));
        }
    }
    files.sort_by(|a, b| a.0.name.to_lowercase().cmp(&b.0.name.to_lowercase()));
    let mut out: Vec<(ArchiveEntryDto, String)> = dirs.into_values().collect();
    out.extend(files);
    out
}

fn open_file_editor_for_item(ui: &AppWindow, st: &mut Inner, idx: usize, item: FileItem) {
    let (tab_id, proto, sid) = {
        let s = &st.sessions[idx];
        (s.id, s.protocol, s.service_sid.clone())
    };
    open_file_editor_path(ui, st, Some(tab_id), proto, sid, item.path, item.name);
}

/// `--view workspace-transfers` preview: generate a small real local-copy task
/// (completed) plus a real failing local-copy (failed) through the service.
fn seed_preview_transfers(st: &Inner) {
    let dir = st.backend.data_dir().join("preview-transfer");
    let _ = std::fs::create_dir_all(&dir);
    let src = dir.join("deploy-bundle.bin");
    if !src.is_file() {
        let block = vec![b'J'; 1024 * 1024];
        let _ = std::fs::write(&src, &block);
    }
    let dst = dir.join("deploy-bundle-copy.bin");
    let bad = dir.join("missing-dir").join("broken-copy.bin");
    let from = src.to_string_lossy().to_string();
    let to = dst.to_string_lossy().to_string();
    let bad_to = bad.to_string_lossy().to_string();
    let service = st.backend.service().clone();
    st.backend.handle().spawn(async move {
        let _ = service.local_copy(&from, &to).await;
        let _ = service.local_copy(&from, &bad_to).await;
    });
}

fn spawn_file_job_ui(st: &mut Inner, job: FileJob, tab_id: Option<i32>, refresh_dir: bool) -> u64 {
    let is_remote_transfer = matches!(
        &job,
        FileJob::Upload { proto, .. }
            | FileJob::Download { proto, .. }
            | FileJob::UploadDir { proto, .. }
            | FileJob::DownloadDir { proto, .. }
            | FileJob::UploadCompressed { proto, .. }
            | FileJob::DownloadCompressed { proto, .. }
            if *proto != Protocol::Local
    );
    if is_remote_transfer {
        // 发起远端上传/下载时自动展开右侧「传输」侧边栏，便于实时查看进度与断点暂停/继续/重试。
        if let Some(idx) = tab_id
            .and_then(|tid| st.sessions.iter().position(|s| s.id == tid))
            .or_else(|| st.active_index())
        {
            if st.sessions[idx].right_panel != 4 {
                st.sessions[idx].right_panel = 4;
                st.transfers_dirty = true;
                defer_ui_action(st, |ui| ui.set_ws_right_panel(4));
            }
        }
    }
    let token = st.backend.next_token();
    if tab_id.is_some() {
        st.pending_file_ops.insert(
            token,
            PendingFileOp {
                tab_id,
                refresh_dir,
            },
        );
    }
    st.backend.spawn_file_job(token, job);
    token
}

#[cfg(test)]
mod preview_image_limit_tests {
    use super::*;

    #[test]
    fn preview_image_decode_accepts_small_and_rejects_invalid() {
        let img = image::RgbaImage::from_pixel(2, 3, image::Rgba([200, 30, 30, 255]));
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        let decoded = decode_preview_image_bytes(&cursor.into_inner()).unwrap();
        assert_eq!(decoded.dimensions(), (2, 3));
        assert!(decode_preview_image_bytes(b"not an image").is_none());
    }

    #[test]
    fn svg_preview_rejects_oversized_source() {
        let huge = "a".repeat(MAX_SVG_PREVIEW_BYTES + 1);
        assert!(svg_preview_image(&huge).is_none());
    }
}

