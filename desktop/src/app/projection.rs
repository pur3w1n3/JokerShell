// ── theme application (Slint global `Theme`) ──────────────────────────────

/// Apply whole-window opacity (40–100%). On Windows this uses a layered
/// top-level window with uniform alpha so text, terminal and panels fade
/// together. No-op on other platforms / before the native window exists.
#[cfg(target_os = "windows")]
pub(crate) fn apply_window_opacity(ui: &AppWindow, opacity: u32) -> bool {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, SetLayeredWindowAttributes, SetWindowLongW, GWL_EXSTYLE, LWA_ALPHA,
        WS_EX_LAYERED,
    };

    let percent = clamp_window_opacity(opacity);
    let hwnd = ui
        .window()
        .with_winit_window(|w| {
            let handle = w.window_handle().ok()?;
            match handle.as_raw() {
                RawWindowHandle::Win32(h) => Some(h.hwnd.get() as *mut std::ffi::c_void),
                _ => None,
            }
        })
        .flatten();
    let Some(hwnd) = hwnd else { return false };
    if hwnd.is_null() {
        return false;
    }
    let alpha = ((percent * 255 + 50) / 100).clamp(0, 255) as u8;
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let layered = (ex & WS_EX_LAYERED as i32) != 0;
        if percent < 100 {
            if !layered {
                SetWindowLongW(hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED as i32);
            }
            SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
        } else if layered {
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        }
    }
    true
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn apply_window_opacity(_ui: &AppWindow, _opacity: u32) -> bool {
    true
}

fn apply_theme(ui: &AppWindow, settings: &Settings) {
    let bg = get_background(&settings.background);
    let accent = get_accent(&settings.accent);
    let term = resolve_term_theme(&settings.term_theme, bg.light);
    let theme = ui.global::<Theme>();

    theme.set_bg(parse_hex(bg.bg));
    theme.set_panel(parse_hex(bg.panel));
    theme.set_raised(parse_hex(bg.raised));
    theme.set_input(parse_hex(bg.input));
    theme.set_line(parse_hex(bg.line));
    theme.set_linehi(parse_hex(bg.linehi));
    theme.set_txt1(parse_hex(bg.txt1));
    theme.set_txt2(parse_hex(bg.txt2));
    theme.set_txt3(parse_hex(bg.txt3));
    theme.set_ok(parse_hex(bg.ok));
    theme.set_warn(parse_hex(bg.warn));
    theme.set_danger(parse_hex(bg.danger));
    theme.set_onterm(parse_hex(bg.onterm));

    let ac = parse_hex(accent.accent);
    theme.set_accent(ac);
    theme.set_accent_bright(mix_white(ac, 0.12));
    theme.set_accent_dim(with_alpha(ac, if bg.light { 0.12 } else { 0.14 }));
    theme.set_on_accent(parse_hex(accent.on_accent));
    theme.set_light(bg.light);

    if bg.light {
        theme.set_icon_blue(parse_hex("#1d4ed8"));
        theme.set_icon_orange(parse_hex("#c2410c"));
        theme.set_icon_purple(parse_hex("#6d28d9"));
        theme.set_icon_pink(parse_hex("#be185d"));
    } else {
        theme.set_icon_blue(parse_hex("#6cb2f0"));
        theme.set_icon_orange(parse_hex("#fb923c"));
        theme.set_icon_purple(parse_hex("#c39be8"));
        theme.set_icon_pink(parse_hex("#f472b6"));
    }

    theme.set_term_bg(parse_hex(term.bg));
    theme.set_term_fg(parse_hex(term.fg));
    theme.set_term_cursor(parse_hex(term.cursor));
    theme.set_term_dark(term.dark);

    let font_scale = settings.ui_font as f32 / 13.0;
    let zoom = settings.ui_scale as f32 / 100.0;
    theme.set_font_scale(font_scale);
    theme.set_zoom(zoom);
    theme.set_text_scale((font_scale * zoom).clamp(0.72, 1.9));
    theme.set_layout_scale(zoom.clamp(0.75, 1.5));
    theme.set_compact(settings.compact);

    theme.set_term_font_size(settings.term_font_size as f32);
    theme.set_term_line_height(settings.term_line_height as f32 / 100.0);
    let family = if settings.term_font.trim().is_empty() {
        DEFAULT_TERM_FONT.to_string()
    } else {
        settings.term_font.trim().to_string()
    };
    theme.set_term_font_family(family.into());
    theme.set_cursor_style(settings.term_cursor.clone().into());
    theme.set_ui_font_family(UI_FONT_FAMILY.into());
    // 原版 .jsh-overlay：color-mix(#03070b 66%, transparent) + blur(8px) saturate(1.1)
    theme.set_scrim(Color::from_argb_u8(168, 3, 7, 11));
    theme.set_theme_name(format!("{} · {}", bg.name, accent.name).into());
    apply_window_opacity(ui, settings.window_opacity);
}

// ── projection: home ──────────────────────────────────────────────────────

fn to_list_row(r: &crate::model::Row, privacy: bool) -> ListRow {
    ListRow {
        kind: if r.kind == crate::model::RowKind::Section {
            0
        } else {
            1
        },
        id: r.id,
        name: r.name.clone().into(),
        protocol: r.protocol.as_str().into(),
        address: r.address.clone().into(),
        username: r.username.clone().into(),
        auth: r.auth.clone().into(),
        group: r.group.clone().into(),
        domain: r.domain.clone().into(),
        os: r.os.as_str().into(),
        fav: r.fav,
        privacy,
        section_count: r.section_count,
    }
}

fn push_home(ui: &AppWindow, st: &Inner) {
    ui.set_home_focused_id(st.home_focus_id);
    let privacy_map: std::collections::HashMap<String, bool> = st
        .backend
        .service()
        .list_profiles()
        .into_iter()
        .map(|p| (p.id, p.privacy))
        .collect();
    let rows: Vec<ListRow> = st
        .model
        .rows()
        .iter()
        .map(|r| {
            let privacy = if r.kind == crate::model::RowKind::Card {
                st.model
                    .find(r.id)
                    .and_then(|c| privacy_map.get(&c.service_id).copied())
                    .unwrap_or(false)
            } else {
                false
            };
            to_list_row(r, privacy)
        })
        .collect();
    ui.set_rows(model(rows));

    let group_rows = st.model.group_rows();
    let builtin_groups: Vec<GroupItem> = group_rows
        .iter()
        .filter(|g| g.builtin)
        .map(|g| GroupItem {
            key: g.key.clone().into(),
            name: g.name.clone().into(),
            count: g.count as i32,
            builtin: true,
            active: g.active,
        })
        .collect();
    let custom_groups: Vec<GroupItem> = group_rows
        .iter()
        .filter(|g| !g.builtin)
        .map(|g| GroupItem {
            key: g.key.clone().into(),
            name: g.name.clone().into(),
            count: g.count as i32,
            builtin: false,
            active: g.active,
        })
        .collect();
    ui.set_groups(model(builtin_groups));
    ui.set_custom_groups(model(custom_groups));
    ui.set_workspaces(model(
        st.workspaces
            .iter()
            .map(|w| SharedString::from(w.as_str()))
            .collect(),
    ));

    let counts: Vec<i32> = st.model.proto_counts().iter().map(|c| *c as i32).collect();
    ui.set_proto_counts(model(counts));
    ui.set_proto_tab(st.model.proto_tab as i32);
    ui.set_sort_mode(match st.model.sort_mode {
        crate::model::SortMode::Protocol => 0,
        crate::model::SortMode::Name => 1,
        crate::model::SortMode::Recent => 2,
    });
    ui.set_list_compact(st.model.list_compact);
    ui.set_current_group_name(st.model.current_group_name().into());
    ui.set_result_count(st.model.filtered().len() as i32);
    ui.set_has_any(!st.model.connections.is_empty());
    ui.set_page(st.page);
    ui.set_session_count(st.top_level_session_count() as i32);
    ui.set_status_left(compute_status_left(st).into());
}

/// 计算底栏左侧真实状态文案（不再硬编码"已连接"）：
/// 区分当前活动会话的真实阶段，并在有后台连接中会话时附带连接中数量。
fn compute_status_left(st: &Inner) -> String {
    let connecting_count = st
        .sessions
        .iter()
        .filter(|s| s.phase == Phase::Connecting)
        .count();
    let active_phase = if st.page == 1 {
        st.active_index().map(|i| st.sessions[i].phase)
    } else {
        None
    };
    let base = match active_phase {
        Some(Phase::Connecting) => "连接中",
        Some(Phase::Ready) => "已连接",
        Some(Phase::Failed) => "连接失败",
        Some(Phase::Disconnected) => "已断开",
        None => "就绪",
    };
    if connecting_count > 0 {
        if active_phase == Some(Phase::Connecting) {
            if connecting_count > 1 {
                format!("{base} · 共 {connecting_count} 个连接中")
            } else {
                base.to_string()
            }
        } else {
            format!("{base} · {connecting_count} 个连接中")
        }
    } else {
        base.to_string()
    }
}

/// Reload connections + groups from the shared service and refresh the home page.
fn reload_home(ui: &AppWindow, st: &mut Inner) {
    let backend = st.backend.clone();
    let service = backend.service();
    let profiles = service.list_profiles();
    let conns: Vec<Connection> = profiles
        .iter()
        .map(backend::connection_from_profile)
        .collect();
    let service_groups = service.list_groups();
    let combined = backend::combined_groups(&st.prefs, &service_groups);
    st.model.replace_from_service(conns, combined);
    if st.picker_open {
        refresh_picker_filter(st);
        push_connection_picker(ui, st);
    }
    push_home(ui, st);
}

// ── projection: workspace ─────────────────────────────────────────────────

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

fn local_entries(backend: &Backend, path: &str) -> Result<Vec<FileItem>, String> {
    let service = backend.service();
    let raw = if path == "@drives" || path.is_empty() {
        service.list_local_drives()?
    } else {
        service.read_local_dir(path)?
    };
    let mut items = Vec::with_capacity(raw.len());
    for v in raw {
        let name = v
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let is_dir = v.get("isDir").and_then(|x| x.as_bool()).unwrap_or(false);
        let size = v.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
        let item_path = v
            .get("path")
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| join_path(path, &name));
        items.push(FileItem {
            name,
            path: item_path,
            is_dir,
            size,
        });
    }
    Ok(items)
}

fn join_path(dir: &str, name: &str) -> String {
    if dir == "@drives" {
        return name.to_string();
    }
    if dir.ends_with('\\') || dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn dir_entry_to_item(e: DirEntryItem) -> FileItem {
    FileItem {
        name: e.name,
        path: e.path,
        is_dir: e.is_dir,
        size: e.size,
    }
}

/// 把目录树缓存按当前展开集合压平成可索引的行列表（索引与回调/选中一致）。
/// 目录排序/隐藏文件过滤（目录恒置顶；0 名称升序 / 1 名称降序 / 2 大小降序 / 3 大小升序）。
fn sort_file_items(items: &mut Vec<FileItem>, show_hidden: bool, sort_mode: i32) {
    if !show_hidden {
        items.retain(|f| !f.name.starts_with('.'));
    }
    items.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            let name_cmp = a.name.to_lowercase().cmp(&b.name.to_lowercase());
            match sort_mode {
                1 => name_cmp.reverse(),
                2 => b.size.cmp(&a.size).then_with(|| name_cmp),
                3 => a.size.cmp(&b.size).then_with(|| name_cmp),
                _ => name_cmp,
            }
        })
    });
}

fn sorted_children(s: &Session, dir: &str) -> Vec<FileItem> {
    let mut items = s.tree_children.get(dir).cloned().unwrap_or_default();
    sort_file_items(&mut items, s.file_show_hidden, s.file_sort_mode);
    items
}

fn flatten_tree_files(s: &mut Session) {
    let expanded = &s.tree_expanded;
    let show_hidden = s.file_show_hidden;
    let sort_mode = s.file_sort_mode;
    let root = s.file_path.clone();
    let mut flat = Vec::new();
    let mut depths = HashMap::new();
    fn walk(
        s: &Session,
        dir: &str,
        depth: usize,
        expanded: &HashSet<String>,
        show_hidden: bool,
        sort_mode: i32,
        flat: &mut Vec<FileItem>,
        depths: &mut HashMap<String, usize>,
    ) {
        let mut items = sorted_children(s, dir);
        let _ = show_hidden;
        let _ = sort_mode;
        for item in items.drain(..) {
            depths.insert(item.path.clone(), depth);
            let is_dir = item.is_dir;
            let path = item.path.clone();
            flat.push(item);
            if is_dir && expanded.contains(&path) {
                walk(
                    s,
                    &path,
                    depth + 1,
                    expanded,
                    show_hidden,
                    sort_mode,
                    flat,
                    depths,
                );
            }
        }
    }
    walk(
        s,
        &root,
        1,
        expanded,
        show_hidden,
        sort_mode,
        &mut flat,
        &mut depths,
    );
    s.files = flat;
    s.tree_depths = depths;
}

/// 按当前视图模式（树 / 扁平）从目录缓存重建 `s.files`。
fn rebuild_tree_files(s: &mut Session) {
    if s.file_view_tree {
        flatten_tree_files(s);
    } else {
        let root = s.file_path.clone();
        s.files = sorted_children(s, &root);
        s.tree_depths.clear();
    }
}

/// 目录树过滤：把包含匹配项的祖先目录自动展开，使扁平索引仍覆盖所有命中行。
fn expand_ancestors_for_filter(s: &mut Session) {
    if !s.file_view_tree {
        return;
    }
    let filter = s.file_filter.trim().to_lowercase();
    if filter.is_empty() {
        return;
    }
    let all: Vec<FileItem> = s.tree_children.values().flatten().cloned().collect();
    let root = s.file_path.clone();
    for item in all {
        if !item.name.to_lowercase().contains(&filter) {
            continue;
        }
        let mut p = item.path.clone();
        for _ in 0..64 {
            if p == root || p.is_empty() {
                break;
            }
            let parent = parent_path(s.protocol, &p);
            if parent == p {
                break;
            }
            if s.tree_children.contains_key(&parent) {
                s.tree_expanded.insert(parent.clone());
            }
            p = parent;
        }
    }
}

/// 展开/折叠目录树中的一个目录节点；未缓存时懒加载子项（Local 同步，远端异步）。
fn toggle_tree_expand(ui: &AppWindow, st: &mut Inner, idx: usize, path: &str) {
    let expanded = st.sessions[idx].tree_expanded.contains(path);
    if expanded {
        st.sessions[idx].tree_expanded.remove(path);
        rebuild_tree_files(&mut st.sessions[idx]);
        push_file_panel(ui, st);
        return;
    }
    st.sessions[idx].tree_expanded.insert(path.to_string());
    st.sessions[idx].tree_errors.remove(path);
    if st.sessions[idx].tree_children.contains_key(path) {
        rebuild_tree_files(&mut st.sessions[idx]);
        push_file_panel(ui, st);
        return;
    }
    let proto = st.sessions[idx].protocol;
    let backend = st.backend.clone();
    if proto == Protocol::Local {
        match local_entries(&backend, path) {
            Ok(items) => {
                st.sessions[idx]
                    .tree_children
                    .insert(path.to_string(), items);
                rebuild_tree_files(&mut st.sessions[idx]);
                push_file_panel(ui, st);
            }
            Err(e) => {
                st.sessions[idx].tree_expanded.remove(path);
                st.sessions[idx]
                    .tree_errors
                    .insert(path.to_string(), e.clone());
                st.sessions[idx]
                    .tree_children
                    .insert(path.to_string(), Vec::new());
                rebuild_tree_files(&mut st.sessions[idx]);
                push_file_panel(ui, st);
                notify(ui, &st.toast_gen, format!("展开目录失败：{e}"));
            }
        }
        return;
    }
    if st.sessions[idx].tree_loading.contains(path) {
        return;
    }
    let Some(sid) = st.sessions[idx].service_sid.clone() else {
        st.sessions[idx].tree_expanded.remove(path);
        notify(ui, &st.toast_gen, "会话尚未就绪，无法列出目录");
        return;
    };
    let token = backend.next_token();
    st.sessions[idx]
        .tree_pending
        .insert(token, path.to_string());
    st.sessions[idx].tree_loading.insert(path.to_string());
    backend.spawn_list_dir(sid, path.to_string(), token, proto);
    push_file_panel(ui, st);
}

fn path_basename(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
}

/// 文件行关联的传输任务摘要：优先进行中/排队/暂停/失败，其次最近完成。
fn file_transfer_badge(name: &str, transfers: &[TransferRecord]) -> Option<(String, f32, i32)> {
    let rank = |state: &str| match state {
        "running" => 0,
        "queued" => 1,
        "paused" => 2,
        "failed" => 3,
        "cancelled" => 4,
        "completed" => 5,
        _ => 6,
    };
    let mut best: Option<&TransferRecord> = None;
    for r in transfers {
        let matched = r.name == name
            || path_basename(&r.local) == name
            || path_basename(&r.remote) == name;
        if !matched {
            continue;
        }
        match best {
            None => best = Some(r),
            Some(cur) => {
                let (nr, cr) = (rank(&r.state), rank(&cur.state));
                if nr < cr || (nr == cr && r.updated_at >= cur.updated_at) {
                    best = Some(r);
                }
            }
        }
    }
    let r = best?;
    let kind = transfer_state_kind(&r.state);
    let percent = if r.total > 0 {
        ((r.done.min(r.total) as f64) / (r.total as f64) * 100.0) as f32
    } else if kind == 3 {
        100.0
    } else {
        0.0
    };
    let dir = if r.direction == "upload" { "↑" } else { "↓" };
    Some((
        format!("{dir} {}", transfer_state_label(kind)),
        percent,
        kind,
    ))
}

/// 底栏传输摘要：最多 3 项 + 其余数量；没有任务时返回空串。
fn build_transfer_bar(transfers: &[TransferRecord]) -> String {
    if transfers.is_empty() {
        return String::new();
    }
    let rank = |state: &str| match state {
        "running" => 0,
        "queued" => 1,
        "paused" => 2,
        "failed" => 3,
        "cancelled" => 4,
        "completed" => 5,
        _ => 6,
    };
    let mut recs: Vec<&TransferRecord> = transfers.iter().collect();
    recs.sort_by_key(|r| (rank(&r.state), std::cmp::Reverse(r.updated_at)));
    let total = recs.len();
    let parts: Vec<String> = recs
        .into_iter()
        .take(3)
        .map(|r| {
            let kind = transfer_state_kind(&r.state);
            let pct = if r.total > 0 {
                ((r.done.min(r.total) as f64) / (r.total as f64) * 100.0) as f32
            } else if kind == 3 {
                100.0
            } else {
                0.0
            };
            if kind == 1 || kind == 2 || kind == 0 {
                format!("{} {} {}%", r.name, transfer_state_label(kind), pct.round() as i32)
            } else {
                format!("{} {}", r.name, transfer_state_label(kind))
            }
        })
        .collect();
    let mut out = parts.join(" · ");
    if total > 3 {
        out.push_str(&format!(" +{}", total - 3));
    }
    out
}

fn build_files(s: &Session, transfers: &[TransferRecord]) -> (Vec<FileRow>, String) {
    let filter = s.file_filter.trim().to_lowercase();
    let busy = s.files_loading && s.files.is_empty();
    let failed = s.file_error.is_some();
    if busy || failed {
        return (
            Vec::new(),
            if s.file_view_tree {
                "目录树 · 0 项".to_string()
            } else {
                "列表 · 0 项".to_string()
            },
        );
    }
    // 树视图的过滤集合：命中项 + 其祖先目录（祖先已由 expand_ancestors_for_filter 展开）。
    let keep: Option<HashSet<String>> = if filter.is_empty() {
        None
    } else if s.file_view_tree {
        let mut set = HashSet::new();
        let root = s.file_path.clone();
        for f in &s.files {
            if f.name.to_lowercase().contains(&filter) {
                let mut p = f.path.clone();
                for _ in 0..64 {
                    set.insert(p.clone());
                    if p == root {
                        break;
                    }
                    let parent = parent_path(s.protocol, &p);
                    if parent == p || parent.is_empty() {
                        break;
                    }
                    p = parent;
                }
            }
        }
        Some(set)
    } else {
        None
    };
    let mut rows = Vec::new();
    let mut count = 0usize;
    if s.file_view_tree {
        let root_label = if s.file_path == "@drives" || s.file_path.is_empty() {
            "此电脑".to_string()
        } else {
            s.file_path.clone()
        };
        let (root_icon, root_tone) = if s.file_path == "@drives" || s.file_path.is_empty() {
            ("hard-drive", 2)
        } else {
            classify_file_icon(&root_label, true, true)
        };
        rows.push(FileRow {
            index: -1,
            name: root_label.into(),
            is_dir: true,
            size: "".into(),
            depth: 0,
            selected: s.tree_selected == -1,
            expanded: true,
            icon: root_icon.into(),
            icon_tone: root_tone,
            has_task: false,
            task_label: "".into(),
            task_percent: 0.0,
            task_kind: 0,
        });
        count += 1;
    }
    for (idx, f) in s.files.iter().enumerate() {
        let matches = if let Some(set) = &keep {
            set.contains(&f.path)
        } else if filter.is_empty() {
            true
        } else {
            f.name.to_lowercase().contains(&filter)
        };
        if !matches {
            continue;
        }
        let task = file_transfer_badge(&f.name, transfers);
        let (has_task, task_label, task_percent, task_kind) = match task {
            Some((label, percent, kind)) => (true, label, percent, kind),
            None => (false, String::new(), 0.0, 0),
        };
        let expanded = s.file_view_tree && f.is_dir && s.tree_expanded.contains(&f.path);
        let (icon, icon_tone) = classify_file_icon(&f.name, f.is_dir, expanded);
        rows.push(FileRow {
            index: idx as i32,
            name: f.name.clone().into(),
            is_dir: f.is_dir,
            size: if f.is_dir {
                "".into()
            } else {
                format_size(f.size).into()
            },
            depth: if s.file_view_tree {
                s.tree_depths.get(&f.path).copied().unwrap_or(1) as i32
            } else {
                0
            },
            selected: s.tree_selected == idx as i32,
            expanded,
            icon: icon.into(),
            icon_tone,
            has_task,
            task_label: task_label.into(),
            task_percent,
            task_kind,
        });
        count += 1;
    }
    let label = if s.file_view_tree {
        format!("目录树 · {count} 项")
    } else {
        format!("列表 · {count} 项")
    };
    (rows, label)
}

/// 原地更新文件列表的选中高亮与底部提示，不替换 VecModel，确保 Slint 行的 TouchArea 不被重建，
/// 从而保证双击文件（SFTP / 本地 / FTP / SMB）能稳定触发 `double-clicked` 打开内置编辑器。
fn update_file_selection_in_place(
    ui: &AppWindow,
    st: &Inner,
    old_sel: i32,
    new_sel: i32,
) -> bool {
    let model_rc = ui.get_ws_files();
    let Some(vec_model) = model_rc.as_any().downcast_ref::<VecModel<FileRow>>() else {
        return false;
    };
    let len = vec_model.row_count();
    for pos in 0..len {
        if let Some(mut row) = vec_model.row_data(pos) {
            let want = row.index == new_sel;
            if row.selected != want && (row.index == old_sel || row.index == new_sel || row.selected) {
                row.selected = want;
                vec_model.set_row_data(pos, row);
            }
        }
    }
    if let Some(s) = st.active_index().map(|i| &st.sessions[i]) {
        ui.set_ws_file_hint(file_hint(s).into());
    }
    true
}

/// Project only the file-panel props (keeps the path/filter input bindings stable).
fn push_file_panel(ui: &AppWindow, st: &Inner) {
    let (rows, label, tree, loading, error, hint) = match st.active_index().map(|i| &st.sessions[i])
    {
        Some(s) => {
            let (rows, label) = build_files(s, &st.transfers);
            (
                rows,
                label,
                s.file_view_tree,
                s.files_loading,
                s.file_error.clone().unwrap_or_default(),
                file_hint(s),
            )
        }
        None => (
            Vec::new(),
            "目录树 · 0 项".to_string(),
            true,
            false,
            String::new(),
            "双击文件打开编辑器".to_string(),
        ),
    };
    ui.set_ws_files(model(rows));
    ui.set_ws_file_count_label(label.into());
    ui.set_ws_file_tree(tree);
    ui.set_ws_files_loading(loading);
    ui.set_ws_file_error(error.into());
    ui.set_ws_file_hint(hint.into());
    let (show_hidden, follow_cwd, sort_mode, crumbs) = match st.active_index().map(|i| &st.sessions[i]) {
        Some(s) => (s.file_show_hidden, s.file_follow_cwd, s.file_sort_mode, path_crumbs(s)),
        None => (true, true, 0, Vec::new()),
    };
    ui.set_ws_file_show_hidden(show_hidden);
    ui.set_ws_file_follow_cwd(follow_cwd);
    ui.set_ws_file_sort_mode(sort_mode);
    ui.set_ws_path_crumbs(model(crumbs));
    if let Some(s) = st.active_index().map(|i| &st.sessions[i]) {
        ui.set_ws_file_path(file_operation_target_dir(s).into());
    }
}

/// 生成路径面包屑（每段包含标签与跳转目标）。
fn path_crumbs(s: &Session) -> Vec<PathCrumb> {
    let mut out: Vec<PathCrumb> = Vec::new();
    let display = file_operation_target_dir(s);
    let path = display.trim();
    if path.is_empty() || path == "@drives" {
        return out;
    }
    if s.protocol == Protocol::Local {
        out.push(PathCrumb {
            label: "此电脑".into(),
            target: "@drives".into(),
        });
        let norm = path.replace('/', "\\");
        let trimmed = norm.trim_end_matches('\\');
        let mut acc = String::new();
        let chars: Vec<char> = trimmed.chars().collect();
        let mut start = 0usize;
        if chars.len() >= 2 && chars[1] == ':' {
            acc.push_str(&chars[0..2].iter().collect::<String>());
            out.push(PathCrumb {
                label: acc.clone().into(),
                target: format!("{acc}\\").into(),
            });
            start = 2;
        }
        for seg in trimmed[start..].split('\\').filter(|x| !x.is_empty()) {
            if !acc.ends_with('\\') {
                acc.push('\\');
            }
            acc.push_str(seg);
            out.push(PathCrumb {
                label: seg.to_string().into(),
                target: acc.clone().into(),
            });
        }
    } else {
        out.push(PathCrumb {
            label: "/".into(),
            target: "/".into(),
        });
        let mut acc = String::new();
        for seg in path.split('/').filter(|x| !x.is_empty()) {
            acc.push('/');
            acc.push_str(seg);
            out.push(PathCrumb {
                label: seg.to_string().into(),
                target: acc.clone().into(),
            });
        }
    }
    out
}

/// 打开当前选中文件/目录的属性弹框。
fn open_file_props(ui: &AppWindow, st: &Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let s = &st.sessions[idx];
    let Some(item) = selected_file(s) else {
        notify(ui, &st.toast_gen, "请先选择文件或目录");
        return;
    };
    let proto_label = match s.protocol {
        Protocol::Local => "本地文件系统",
        Protocol::Ftp => "FTP",
        Protocol::Smb => "SMB",
        Protocol::Ssh => "SFTP",
        other => other.as_str(),
    };
    ui.set_file_props_name(item.name.clone().into());
    ui.set_file_props_path(item.path.clone().into());
    ui.set_file_props_kind(if item.is_dir { "文件夹" } else { "文件" }.into());
    ui.set_file_props_size(
        if item.is_dir {
            String::new()
        } else {
            format!("{} ({} 字节)", format_size(item.size), item.size)
        }
        .into(),
    );
    ui.set_file_props_protocol(proto_label.into());
    ui.set_file_props_can_chmod(s.protocol == Protocol::Ssh);
    ui.set_file_props_perms(if item.is_dir { "0755" } else { "0644" }.into());
    ui.set_file_props_open(true);
}

