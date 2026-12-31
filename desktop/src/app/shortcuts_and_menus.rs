// ── shortcuts / shortcut help ─────────────────────────────────────────────

/// 构建某个范围（全局 / 终端内 / 终端外）的快捷键行。
/// `show_custom = true` 用于设置页（显示自定义绑定）；`false` 用于快捷键总览（显示默认目录）。
fn shortcut_rows_for_scope(
    custom: Option<&BTreeMap<String, String>>,
    scope: &str,
    recording: Option<&str>,
) -> Vec<ShortcutRow> {
    crate::shortcuts::SHORTCUT_CATALOG
        .iter()
        .filter(|c| c.scope == scope)
        .map(|c| {
            let action_id = c.id.unwrap_or("");
            let is_recording = !action_id.is_empty() && recording == Some(action_id);
            let keys = match (c.id, custom) {
                (Some(id), Some(map)) => crate::shortcuts::display_keys(map, id),
                _ => c.keys.to_string(),
            };
            ShortcutRow {
                scope: c.scope.into(),
                keys: keys.into(),
                label: c.label.into(),
                action_id: action_id.into(),
                editable: c.id.is_some(),
                recording: is_recording,
            }
        })
        .collect()
}

/// 把快捷键行模型同步到设置页（含自定义/录制态）与快捷键总览（默认目录）。
pub(crate) fn push_shortcut_ui(ui: &AppWindow, st: &Inner) {
    let custom = &st.prefs.shortcuts.custom;
    let rec = st.recording_shortcut;
    let sched = |scope: &str, custom: Option<&BTreeMap<String, String>>| {
        model(shortcut_rows_for_scope(custom, scope, custom.and(rec)))
    };
    ui.set_settings_shortcut_rows_global(sched("全局", Some(custom)));
    ui.set_settings_shortcut_rows_terminal(sched("终端内", Some(custom)));
    ui.set_settings_shortcut_rows_outside(sched("终端外", Some(custom)));
    ui.set_help_shortcut_rows_global(sched("全局", None));
    ui.set_help_shortcut_rows_terminal(sched("终端内", None));
    ui.set_help_shortcut_rows_outside(sched("终端外", None));
}

/// 点击设置页「修改 / 取消」：进入或退出快捷键录制。
pub(crate) fn toggle_shortcut_recording(ui: &AppWindow, st: &mut Inner, action_id: &str) {
    if !st.settings_open {
        return;
    }
    let Some(&static_id) = crate::shortcuts::EDITABLE_ACTIONS
        .iter()
        .find(|candidate| **candidate == action_id)
    else {
        return;
    };
    if st.recording_shortcut == Some(static_id) {
        st.recording_shortcut = None;
    } else {
        st.recording_shortcut = Some(static_id);
    }
    push_shortcut_ui(ui, st);
}

/// 录制快捷键期间独占全部按键：Esc 取消，合法组合保存并提示冲突。
fn record_shortcut_key(
    ui: &AppWindow,
    st: &mut Inner,
    key: &jsh_terminal_view::Key,
    mods: &jsh_terminal_view::Modifiers,
    meta: bool,
) -> bool {
    let Some(action_id) = st.recording_shortcut else {
        return false;
    };
    if matches!(key, jsh_terminal_view::Key::Escape) {
        st.recording_shortcut = None;
        push_shortcut_ui(ui, st);
        return true;
    }
    let Some(combo) = crate::shortcuts::combo_from_event(key, mods, meta, mods.shift) else {
        // 不构成组合键（如单独字母/修饰键）：留在录制态等下一个按键，不触发其它快捷键。
        return true;
    };
    let mut custom = st.prefs.shortcuts.custom.clone();
    match crate::shortcuts::bind_recorded_combo(&mut custom, action_id, &combo) {
        Ok(normalized) => {
            st.prefs.shortcuts.custom = custom;
            st.recording_shortcut = None;
            if let Some(err) = persist_prefs_now(st) {
                notify(ui, &st.toast_gen, format!("保存快捷键失败：{err}"));
            }
            push_shortcut_ui(ui, st);
            notify(ui, &st.toast_gen, format!("快捷键已更新为 {normalized}"));
        }
        Err(msg) => {
            // 冲突/非法：保持录制状态，与现版一致只提示错误。
            notify(ui, &st.toast_gen, msg);
        }
    }
    true
}

/// 设置页「恢复默认」：清空全部自定义快捷键并持久化。
pub(crate) fn reset_custom_shortcuts(ui: &AppWindow, st: &mut Inner) {
    st.recording_shortcut = None;
    let had_custom = !st.prefs.shortcuts.custom.is_empty();
    st.prefs.shortcuts.custom.clear();
    if had_custom {
        if let Some(err) = persist_prefs_now(st) {
            notify(ui, &st.toast_gen, format!("保存快捷键失败：{err}"));
            push_shortcut_ui(ui, st);
            return;
        }
    }
    push_shortcut_ui(ui, st);
    notify(ui, &st.toast_gen, "已恢复全部默认快捷键");
}

/// 全局快捷键总览弹层（Ctrl+Shift+/）。
pub(crate) fn open_shortcut_help(ui: &AppWindow, st: &mut Inner) {
    if st.command_open
        || st.settings_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
        || st.shortcuts_help_open
        || st.picker_open
    {
        return;
    }
    if st.vault_mode_is_uninitialized() {
        return;
    }
    close_ctx_menu(ui, st);
    st.shortcuts_help_open = true;
    st.right_panel_input_focused = false;
    terminal::clear_focus(st);
    push_shortcut_ui(ui, st);
    ui.set_shortcut_help_open(true);
}

pub(crate) fn close_shortcut_help(ui: &AppWindow, st: &mut Inner, restore: bool) {
    if !st.shortcuts_help_open {
        return;
    }
    st.shortcuts_help_open = false;
    ui.set_shortcut_help_open(false);
    if restore {
        restore_focus_if_workspace(st);
    }
    terminal::tick(ui, st);
}

/// 弹层/对话框是否占用键盘（对应原版 overlayOpen 与模态框）。
fn shortcut_overlay_open(st: &Inner) -> bool {
    st.command_open
        || st.settings_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
        || st.shortcuts_help_open
        || st.picker_open
        || st.server_mod_open
        || st.update_modal_open
        || st.vault_mode_is_uninitialized()
}

/// 切换顶层标签（循环：+1 下一个 / -1 上一个），对应原版 `cycleTab`。
fn cycle_top_tab(ui: &AppWindow, st: &mut Inner, delta: i32) {
    let ids: Vec<i32> = st
        .sessions
        .iter()
        .filter(|s| !s.pane_secondary && s.detached_window.is_none())
        .map(|s| s.id)
        .collect();
    if ids.is_empty() {
        return;
    }
    let cur = ids.iter().position(|id| *id == st.active_sid);
    let next_idx = match cur {
        Some(i) => (i as i32 + delta).rem_euclid(ids.len() as i32) as usize,
        None if delta < 0 => ids.len() - 1,
        None => 0,
    };
    activate_top_tab(ui, st, ids[next_idx]);
}

/// 跳到第 N 个顶层标签（1..=9），对应原版 `gotoTab`。
fn goto_top_tab(ui: &AppWindow, st: &mut Inner, n: i32) {
    if n < 1 {
        return;
    }
    let id = st
        .sessions
        .iter()
        .filter(|s| !s.pane_secondary && s.detached_window.is_none())
        .nth((n - 1) as usize)
        .map(|s| s.id);
    if let Some(id) = id {
        activate_top_tab(ui, st, id);
    }
}

fn activate_top_tab(ui: &AppWindow, st: &mut Inner, id: i32) {
    let same = st.active_sid == id;
    st.active_sid = id;
    if let Some(idx) = st.sessions.iter().position(|s| s.id == id) {
        st.sessions[idx].has_output = false;
    }
    st.page = 1;
    st.right_panel_input_focused = false;
    st.forwards_dirty = true;
    if !same {
        terminal::on_active_pane_switched(st);
    }
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    push_home(ui, st);
}

/// 按几何方向在分屏窗格间移动焦点（对应原版 `focusPaneDirection`）。
fn focus_pane_direction(ui: &AppWindow, st: &mut Inner, dir: &str) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let Some(panes) = st.sessions[idx].panes.clone() else {
        return;
    };
    let (leaves, _) = panes.root.layout();
    let cur_id = panes.active_leaf;
    let Some(cur) = leaves.iter().find(|l| l.leaf_id == cur_id) else {
        return;
    };
    let ccx = cur.rect.x + cur.rect.w / 2.0;
    let ccy = cur.rect.y + cur.rect.h / 2.0;
    let mut best: Option<(i32, f32)> = None;
    for l in &leaves {
        if l.leaf_id == cur_id {
            continue;
        }
        let lcx = l.rect.x + l.rect.w / 2.0;
        let lcy = l.rect.y + l.rect.h / 2.0;
        let delta: f32;
        let in_span: bool;
        match dir {
            "left" => {
                in_span = l.rect.x + l.rect.w <= cur.rect.x + 0.001;
                delta = ccx - lcx;
            }
            "right" => {
                in_span = l.rect.x >= cur.rect.x + cur.rect.w - 0.001;
                delta = lcx - ccx;
            }
            "up" => {
                in_span = l.rect.y + l.rect.h <= cur.rect.y + 0.001;
                delta = ccy - lcy;
            }
            _ => {
                in_span = l.rect.y >= cur.rect.y + cur.rect.h - 0.001;
                delta = lcy - ccy;
            }
        }
        if !in_span || delta <= 0.0 {
            continue;
        }
        // 优先同一行/列上有重叠的窗格，其次取最近中心距离。
        let ortho = match dir {
            "left" | "right" => (lcy - ccy).abs(),
            _ => (lcx - ccx).abs(),
        };
        let score = delta + ortho * 2.0;
        if best.is_none_or(|(_, s)| score < s) {
            best = Some((l.leaf_id, score));
        }
    }
    if let Some((leaf_id, _)) = best {
        focus_leaf_callback(ui, st, leaf_id);
    }
}

/// 删除连接前的确认框（右键菜单 / Delete 键共用）。
fn open_delete_connection_confirm(ui: &AppWindow, st: &mut Inner, cid: i32) {
    let Some(c) = st.model.find(cid).cloned() else {
        return;
    };
    terminal::clear_focus(st);
    st.confirm_action = Some(ConfirmAction::DeleteConnection {
        service_id: c.service_id.clone(),
        name: c.name.clone(),
    });
    st.confirm_open = true;
    ui.set_confirm_title("删除连接".into());
    ui.set_confirm_message(
        format!(
            "删除连接「{}」（{} {}）？\n\n该操作不可恢复，保存的凭证也会一并删除。",
            c.name,
            c.protocol.as_str(),
            c.address()
        )
        .into(),
    );
    ui.set_confirm_label("删除连接".into());
    ui.set_confirm_third_label("".into());
    ui.set_confirm_third_primary(false);
    ui.set_confirm_check_label("".into());
    ui.set_confirm_checked(false);
    ui.set_confirm_open(true);
}

/// 首页键盘导航（对应现版 ConnectionsPage：↑↓ 选择、Enter 连接、F2 编辑、Delete 删除、Esc 取消焦点）。
fn handle_home_nav_key(
    ui: &AppWindow,
    st: &mut Inner,
    key: &jsh_terminal_view::Key,
) -> Option<bool> {
    let ids: Vec<i32> = {
        let rows = ui.get_rows();
        (0..rows.row_count())
            .filter_map(|i| rows.row_data(i))
            .filter(|r| r.kind == 1)
            .map(|r| r.id)
            .collect()
    };
    match key {
        jsh_terminal_view::Key::Up | jsh_terminal_view::Key::Down => {
            if ids.is_empty() {
                return Some(true);
            }
            let up = matches!(key, jsh_terminal_view::Key::Up);
            let cur = ids.iter().position(|id| *id == st.home_focus_id);
            let next = match (cur, up) {
                (Some(i), true) => i.saturating_sub(1),
                (Some(i), false) => (i + 1).min(ids.len() - 1),
                (None, true) => ids.len() - 1,
                (None, false) => 0,
            };
            st.home_focus_id = ids[next];
            ui.set_home_focused_id(st.home_focus_id);
            ensure_home_focus_visible(ui, st);
            Some(true)
        }
        jsh_terminal_view::Key::Enter => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                open_profile_session(ui, st, st.home_focus_id);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Function(2) => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                let id = st.home_focus_id;
                open_editor_edit(ui, st, id);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Delete => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                let id = st.home_focus_id;
                open_delete_connection_confirm(ui, st, id);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Escape => {
            if st.home_focus_id >= 0 {
                st.home_focus_id = -1;
                ui.set_home_focused_id(-1);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Text(t) if t == " " => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                open_profile_session(ui, st, st.home_focus_id);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Function(10) => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                let id = st.home_focus_id;
                open_home_card_ctx(ui, st, id, 420.0, 260.0);
                Some(true)
            } else {
                Some(false)
            }
        }
        _ => None,
    }
}

/// 计算首页焦点卡片所在行 y，滚动使其进入视口（最多 3 行上下文）。
fn ensure_home_focus_visible(ui: &AppWindow, st: &Inner) {
    if st.home_focus_id < 0 {
        return;
    }
    let rows = ui.get_rows();
    let compact = st.model.list_compact;
    let theme_compact = st.settings_saved.compact;
    let scale = (st.settings_saved.ui_scale as f32 / 100.0).clamp(0.75, 1.5);
    let card_h = (if compact {
        52.0
    } else if theme_compact {
        56.0
    } else {
        64.0
    }) * scale;
    let mut y = 0.0f32;
    let mut found = false;
    for i in 0..rows.row_count() {
        let Some(r) = rows.row_data(i) else { continue };
        let h = if r.kind == 0 {
            if i == 0 {
                22.0
            } else {
                30.0
            }
        } else {
            card_h
        };
        if r.kind == 1 && r.id == st.home_focus_id {
            found = true;
            break;
        }
        y += h + 8.0;
    }
    if !found {
        return;
    }
    // 让焦点卡片位于视口上方约 1.2 张卡片处（避免边缘遮挡）；至少 0。
    let scroll = (y - card_h * 1.2).max(0.0);
    ui.set_home_scroll_y(scroll);
}

/// 窗口宿主键的全局层：录制快捷键、Alt+F4、退出、Ctrl+F 路由、弹层 Esc、应用快捷键。
/// 返回 `true` 表示按键已被应用消费（不再交给终端/图形编码）。
pub(crate) fn handle_global_host_key(
    ui: &AppWindow,
    st: &mut Inner,
    key: &jsh_terminal_view::Key,
    mods: &jsh_terminal_view::Modifiers,
    meta: bool,
) -> bool {
    // 1) 录制快捷键优先独占全部按键。
    if st.recording_shortcut.is_some() {
        return record_shortcut_key(ui, st, key, mods, meta);
    }
    // 1b) 右键菜单打开时独占导航键（↑/↓/Home/End/Enter/Esc），其它键吞掉避免误触终端。
    if st.ctx_menu.is_some() {
        return handle_ctx_menu_key(ui, st, key);
    }

    // 2) Alt+F4：独立窗口按默认关闭策略把标签交还主窗口，主窗口按应用级退出处理。
    if mods.alt
        && !mods.ctrl
        && !mods.shift
        && !meta
        && matches!(key, jsh_terminal_view::Key::Function(4))
    {
        if let Some(window_id) = st.detached_window_id {
            if st.file_editor.as_ref().is_some_and(file_editor_dirty) {
                let name = st
                    .file_editor
                    .as_ref()
                    .map(|ed| ed.name.clone())
                    .unwrap_or_default();
                terminal::clear_focus(st);
                st.confirm_action = Some(ConfirmAction::DetachedWindowDiscard { window_id });
                st.confirm_open = true;
                ui.set_confirm_third_label("".into());
                ui.set_confirm_third_primary(false);
                ui.set_confirm_check_label("".into());
                ui.set_confirm_checked(false);
                ui.set_confirm_danger(true);
                ui.set_confirm_title("放弃未保存的修改并关闭窗口".into());
                ui.set_confirm_message(
                    format!("文件「{name}」有未保存的修改，关闭独立窗口后将丢失。").into(),
                );
                ui.set_confirm_label("放弃修改并关闭".into());
                ui.set_confirm_open(true);
            } else if st.container_window {
                close_detached_window(ui, st, window_id);
            } else {
                merge_detached_to_main(ui, st);
            }
        } else {
            request_quit(ui, st);
        }
        return true;
    }

    let matched = crate::shortcuts::match_shortcut(&st.prefs.shortcuts.custom, key, mods, meta);

    // 3) 退出是最高优先级（弹层、输入框、终端内都生效）。
    if matched.as_ref().is_some_and(|m| m.id == "quit-app") {
        request_quit(ui, st);
        return true;
    }

    // 3b) 活动中心是轻量浮层：Esc 优先收起它，不影响终端/其它弹层。
    if st.activity_open && matches!(key, jsh_terminal_view::Key::Escape) {
        st.activity_open = false;
        ui.set_activity_open(false);
        return true;
    }

    // 4) Ctrl+F 全局路由（与原版 resolveCtrlFRoute 对齐）。
    if let jsh_terminal_view::Key::Text(text) = key {
        let lower = text.to_ascii_lowercase();
        if mods.ctrl && !mods.shift && !mods.alt && !meta && lower == "f" {
            // 文件编辑器：Ctrl+F 打开/关闭文件内查找条（不触发终端查找）。
            if st.file_editor_open {
                if let Some(ed) = st.file_editor.as_mut() {
                    if ed.kind == "text" || ed.kind == "hex" {
                        ed.find_open = !ed.find_open;
                        if !ed.find_open {
                            ed.find_result.clear();
                        } else {
                            refresh_editor_find(ed);
                        }
                    }
                }
                push_file_editor(ui, st);
                return true;
            }
            return route_ctrl_f(ui, st);
        }
    }

    // 5) 弹层打开时：严格按视觉 z-order 从上到下处理 Esc/Enter，其余快捷键不生效。
    if st.command_open || st.picker_open {
        return false;
    }
    if st.confirm_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_confirm(ui, st);
            return true;
        }
        if matches!(key, jsh_terminal_view::Key::Enter) && !ui.get_confirm_danger() {
            defer_ui_action(st, |ui| ui.invoke_confirm_accept());
            return true;
        }
        return false;
    }
    if st.prompt_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_prompt(ui, st);
            return true;
        }
        return false;
    }
    if ui.get_file_props_open() {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            ui.set_file_props_open(false);
            restore_focus_if_workspace(st);
            return true;
        }
        return false;
    }
    if st.server_mod_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_server_mod(ui, st);
            return true;
        }
        return false;
    }
    if st.update_modal_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            st.update_modal_open = false;
            ui.set_update_modal_open(false);
            restore_focus_if_workspace(st);
            return true;
        }
        return false;
    }
    if st.shortcuts_help_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_shortcut_help(ui, st, true);
            return true;
        }
        return false;
    }
    if st.file_editor_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            // Esc：先关闭查找条，再关闭编辑器（脏文件弹确认）。
            let find_open = st.file_editor.as_ref().is_some_and(|ed| ed.find_open);
            if find_open {
                if let Some(ed) = st.file_editor.as_mut() {
                    ed.find_open = false;
                }
                push_file_editor(ui, st);
            } else {
                request_close_file_editor(ui, st);
            }
            return true;
        }
        if let jsh_terminal_view::Key::Text(text) = key {
            let lower = text.to_ascii_lowercase();
            if mods.ctrl && !mods.alt && !meta && lower == "s" {
                request_save_file_editor(ui, st);
                return true;
            }
            if mods.ctrl && !mods.shift && !mods.alt && !meta && lower == "f" {
                // Ctrl+F：打开/关闭文件内查找条（只对文本/HEX 视图有效）。
                if let Some(ed) = st.file_editor.as_mut() {
                    let can_find = ed.kind == "text" || ed.kind == "hex";
                    if can_find {
                        ed.find_open = !ed.find_open;
                        if !ed.find_open {
                            ed.find_result.clear();
                        } else {
                            refresh_editor_find(ed);
                        }
                    }
                }
                push_file_editor(ui, st);
                return true;
            }
        }
        return false;
    }
    if st.editor_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_editor(ui, st);
            return true;
        }
        return false;
    }
    if st.settings_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_settings(ui, st, false);
            return true;
        }
        return false;
    }
    if st.vault_mode_is_uninitialized() {
        return false;
    }
    if st.right_panel_input_focused {
        // AI 输入框内 Ctrl+V / Cmd+V：剪贴板包含图片时转为附件（纯文本粘贴仍交给输入框）。
        let in_ai_input = st.page == 1
            && st
                .active_index()
                .is_some_and(|i| st.sessions[i].right_panel == 2);
        if in_ai_input
            && !mods.alt
            && (mods.ctrl || meta)
            && matches!(key, jsh_terminal_view::Key::Text(t) if t.eq_ignore_ascii_case("v"))
            && paste_clipboard_image_into_ai(ui, st)
        {
            return true;
        }
        return false;
    }

    // 5b) 文件面板获得焦点时的面板级快捷键：Ctrl+F（在更早路由）、Esc、F2、Delete、F5。
    if st.page == 1 && (st.file_panel_focused || st.file_panel_input_focused || st.file_path_input_focused) {
        if st.file_panel_input_focused || st.file_path_input_focused {
            if matches!(key, jsh_terminal_view::Key::Escape) {
                if st.file_path_input_focused {
                    // Esc 放弃路径草稿：UI 收到递增 tick 后恢复为当前已加载路径，不触发目录加载。
                    ui.set_file_path_reset_tick(ui.get_file_path_reset_tick() + 1);
                    st.file_path_input_focused = false;
                    return true;
                }
                let mut cleared = false;
                if let Some(idx) = st.active_index() {
                    if !st.sessions[idx].file_filter.is_empty() {
                        st.sessions[idx].file_filter.clear();
                        expand_ancestors_for_filter(&mut st.sessions[idx]);
                        rebuild_tree_files(&mut st.sessions[idx]);
                        cleared = true;
                    }
                }
                if cleared {
                    ui.set_ws_file_filter("".into());
                    push_file_panel(ui, st);
                } else {
                    st.file_panel_input_focused = false;
                    st.file_panel_focused = false;
                }
                return true;
            }
        } else {
            // 文件面板 Ctrl+C / Ctrl+V：支持本地 ↔ 资源管理器 ↔ 远端（SFTP/FTP/SMB）复制粘贴。
            if let jsh_terminal_view::Key::Text(t) = key {
                if (mods.ctrl || meta) && !mods.alt && !mods.shift {
                    let lower = t.to_ascii_lowercase();
                    if lower == "c" {
                        copy_selected_file_item(ui, st);
                        return true;
                    }
                    if lower == "v" {
                        paste_files_into_active(ui, st);
                        return true;
                    }
                }
            }
            match key {
                jsh_terminal_view::Key::Escape => {
                    let mut cleared = false;
                    if let Some(idx) = st.active_index() {
                        if !st.sessions[idx].file_filter.is_empty() {
                            st.sessions[idx].file_filter.clear();
                            expand_ancestors_for_filter(&mut st.sessions[idx]);
                            rebuild_tree_files(&mut st.sessions[idx]);
                            cleared = true;
                        }
                    }
                    if cleared {
                        ui.set_ws_file_filter("".into());
                        push_file_panel(ui, st);
                    } else {
                        st.file_panel_focused = false;
                    }
                    return true;
                }
                jsh_terminal_view::Key::Function(2) => {
                    let has_selection = st
                        .active_index()
                        .is_some_and(|idx| selected_file(&st.sessions[idx]).is_some());
                    if has_selection {
                        defer_ui_action(st, |ui| ui.invoke_file_rename());
                    } else {
                        notify(ui, &st.toast_gen, "请先选择要重命名的文件或文件夹");
                    }
                    return true;
                }
                jsh_terminal_view::Key::Delete => {
                    let has_selection = st
                        .active_index()
                        .is_some_and(|idx| selected_file(&st.sessions[idx]).is_some());
                    if has_selection {
                        defer_ui_action(st, |ui| ui.invoke_file_delete());
                    } else {
                        notify(ui, &st.toast_gen, "请先选择要删除的文件或文件夹");
                    }
                    return true;
                }
                jsh_terminal_view::Key::Function(5) => {
                    load_active_dir(ui, st, None);
                    return true;
                }
                _ => {}
            }
        }
    }

    // 6) 输入控件/终端搜索框聚焦时快捷键不生效（保留输入语义）。
    let search_input_focused = st.page == 1 && terminal_search_input_focused(st);
    if search_input_focused {
        return false;
    }
    if st.home_search_focused || st.file_panel_input_focused || st.file_path_input_focused {
        return false;
    }

    // 首页键盘导航（不依赖快捷键匹配表，也不影响全局快捷键）。
    if st.page == 0 {
        if let Some(handled) = handle_home_nav_key(ui, st, key) {
            return handled;
        }
    }

    // 终端多行粘贴确认：粘贴包含换行且设置开启时先弹确认框（对应现版 confirmMultilinePaste）。
    if st.page == 1
        && st.settings_saved.confirm_multiline_paste
        && terminal::has_terminal_focus(st)
        && terminal::active_session_terminal(st).is_some()
    {
        let is_paste = match key {
            jsh_terminal_view::Key::Text(t) => {
                let lower = t.to_ascii_lowercase();
                lower == "v" && mods.ctrl && !mods.alt && !meta
            }
            jsh_terminal_view::Key::Insert => mods.shift && !mods.ctrl && !mods.alt && !meta,
            _ => false,
        };
        if is_paste {
            let text = terminal::clipboard_read_text(st);
            if jsh_terminal_view::needs_multiline_paste_confirm(&text) {
                let lines = jsh_terminal_view::paste_line_count(&text);
                let mut preview: String = text.chars().take(400).collect();
                if text.chars().count() > 400 {
                    preview.push('…');
                }
                terminal::clear_focus(st);
                st.confirm_action = Some(ConfirmAction::PasteMultiline { text });
                st.confirm_open = true;
                ui.set_confirm_title("确认粘贴多行内容".into());
                ui.set_confirm_message(
                    format!("将粘贴 {lines} 行文本到终端：\n\n{preview}").into(),
                );
                ui.set_confirm_label("确认粘贴".into());
                ui.set_confirm_third_label("".into());
                ui.set_confirm_third_primary(false);
                ui.set_confirm_danger(false);
                ui.set_confirm_check_label(
                    "以后不再提示（静默粘贴多行内容，可在 设置 → 终端 中重新开启）".into(),
                );
                ui.set_confirm_checked(false);
                ui.set_confirm_open(true);
                return true;
            }
        }
    }

    // 原生附加的常用快捷键：Ctrl+, 打开设置、Ctrl+B 切文件面板、Ctrl+Shift+P 兼容旧原生键位。
    if let jsh_terminal_view::Key::Text(text) = key {
        let lower = text.to_ascii_lowercase();
        if mods.ctrl && !mods.alt && !meta {
            if lower == "," || (lower == "<" && mods.shift) {
                open_settings(ui, st, 0);
                return true;
            }
            if lower == "b" && !mods.shift && st.page == 1 {
                toggle_files_active(ui, st);
                return true;
            }
            if lower == "p" && mods.shift {
                open_command_palette(ui, st);
                return true;
            }
        }
    }

    let Some(m) = matched else {
        return false;
    };

    // 7) 终端/图形焦点下：仅 inTerminal 档拦截，其余交给终端/远端。
    let terminal_like = st.page == 1
        && st
            .active_index()
            .is_some_and(|idx| st.sessions[idx].graphics() || terminal::has_terminal_focus(st));
    if terminal_like && !m.in_terminal {
        return false;
    }

    match m.id {
        "new-terminal" => {
            open_local_tab(ui, st);
            true
        }
        "close-tab" => {
            if st.page == 1 && st.active_sid >= 0 {
                close_tab(ui, st, st.active_sid);
            }
            true
        }
        "undo-close" => {
            undo_closed_tab(ui, st);
            true
        }
        "cycle-tab" => {
            cycle_top_tab(ui, st, m.num.unwrap_or(1));
            true
        }
        "goto-tab" => {
            goto_top_tab(ui, st, m.num.unwrap_or(1));
            true
        }
        "command-palette" => {
            open_command_palette(ui, st);
            true
        }
        "shortcuts-help" => {
            open_shortcut_help(ui, st);
            true
        }
        "focus-pane" => {
            focus_pane_direction(ui, st, m.arg.unwrap_or("left"));
            true
        }
        "split-pane" => {
            let dir = if m.arg == Some("vertical") { 1 } else { 0 };
            split_active_leaf(ui, st, dir);
            true
        }
        _ => false,
    }
}

/// Ctrl+F 路由：文件编辑器放行；弹层抑制；文件面板→聚焦过滤框；图形放行；终端→打开搜索；
/// 纯文件会话（FTP / 非 WMI SMB）→聚焦文件过滤框；首页/无会话→抑制。
fn route_ctrl_f(ui: &AppWindow, st: &mut Inner) -> bool {
    if st.right_panel_input_focused {
        return false;
    }
    if st.file_editor_open {
        return false;
    }
    if shortcut_overlay_open(st) {
        return true;
    }
    if st.page != 1 || st.active_index().is_none() {
        return true;
    }
    if st.file_panel_input_focused
        || (st.file_panel_focused
            && st
                .active_index()
                .is_some_and(|idx| st.sessions[idx].files_open))
    {
        ui.set_file_filter_focus_request(ui.get_file_filter_focus_request() + 1);
        return true;
    }
    let Some(idx) = st.active_index() else {
        return true;
    };
    if st.sessions[idx].graphics() {
        // 图形画布焦点：Ctrl+F 交给远端（与现版 passthrough 一致）。
        return false;
    }
    if st.sessions[idx].file_only() {
        ui.set_file_filter_focus_request(ui.get_file_filter_focus_request() + 1);
        return true;
    }
    if st.sessions[idx].terminal.is_some() && st.sessions[idx].phase == Phase::Ready {
        let slot = st.active_pane_slot();
        terminal::open_search_in_slot(ui, st, slot);
        return true;
    }
    true
}

fn terminal_search_input_focused(st: &Inner) -> bool {
    terminal::active_search_open(st)
}

// ── generic context menu (right click) ───────────────────────────────────

fn ctx_proto_icon(proto: Protocol) -> &'static str {
    match proto {
        Protocol::Ssh => "terminal",
        Protocol::Rdp => "monitor",
        Protocol::Vnc => "eye",
        Protocol::Telnet => "telnet",
        Protocol::Ftp | Protocol::Smb => "folder-search",
        Protocol::Serial => "cable",
        Protocol::Local => "laptop",
    }
}

fn push_ctx_menu_ui(ui: &AppWindow, st: &Inner) {
    let Some(menu) = &st.ctx_menu else {
        ui.set_ctx_open(false);
        ui.set_ctx_items(model(Vec::<MenuItem>::new()));
        ui.set_ctx_selected(-1);
        return;
    };
    let items: Vec<MenuItem> = menu
        .entries
        .iter()
        .map(|e| MenuItem {
            id: e.id.clone().into(),
            label: e.label.clone().into(),
            hint: e.hint.clone().into(),
            icon: e.icon.into(),
            danger: e.danger,
            disabled: e.disabled,
            reason: e.reason.clone().into(),
            separator: e.separator,
        })
        .collect();
    ui.set_ctx_items(model(items));
    ui.set_ctx_open(true);
    ui.set_ctx_selected(menu.selected.map(|i| i as i32).unwrap_or(-1));
    ui.set_ctx_x(menu.x);
    ui.set_ctx_y(menu.y);
    ui.set_ctx_header_title(menu.header_title.clone().into());
    ui.set_ctx_header_subtitle(menu.header_subtitle.clone().into());
    ui.set_ctx_header_icon(menu.header_icon.into());
}

fn open_ctx_menu(
    ui: &AppWindow,
    st: &mut Inner,
    x: f32,
    y: f32,
    header: (&str, String, &'static str),
    entries: Vec<CtxEntry>,
) {
    let selected = entries
        .iter()
        .position(|e| !e.separator && !e.disabled && !e.id.is_empty());
    st.ctx_menu = Some(CtxMenuState {
        entries,
        selected,
        x: x.max(0.0),
        y: y.max(0.0),
        header_title: header.0.to_string(),
        header_subtitle: header.1,
        header_icon: header.2,
    });
    push_ctx_menu_ui(ui, st);
}

pub(crate) fn close_ctx_menu(ui: &AppWindow, st: &mut Inner) {
    if st.ctx_menu.take().is_some() {
        push_ctx_menu_ui(ui, st);
    }
}

pub(crate) fn ctx_hover(ui: &AppWindow, st: &mut Inner, index: i32) {
    let Some(menu) = st.ctx_menu.as_mut() else {
        return;
    };
    let idx = index.max(0) as usize;
    if menu
        .entries
        .get(idx)
        .is_some_and(|e| !e.separator && !e.disabled && !e.id.is_empty())
    {
        menu.selected = Some(idx);
        ui.set_ctx_selected(idx as i32);
    }
}

fn ctx_move_selection(ui: &AppWindow, st: &mut Inner, delta: i32) {
    let Some(menu) = st.ctx_menu.as_mut() else {
        return;
    };
    let n = menu.entries.len();
    if n == 0 {
        return;
    }
    let start = menu.selected.unwrap_or(0) as i32;
    let mut cur = start;
    for _ in 0..n {
        cur = (cur + delta).rem_euclid(n as i32);
        let e = &menu.entries[cur as usize];
        if !e.separator && !e.disabled && !e.id.is_empty() {
            menu.selected = Some(cur as usize);
            ui.set_ctx_selected(cur);
            return;
        }
    }
}

fn handle_ctx_menu_key(ui: &AppWindow, st: &mut Inner, key: &jsh_terminal_view::Key) -> bool {
    let Some(menu) = &st.ctx_menu else {
        return false;
    };
    if matches!(key, jsh_terminal_view::Key::Escape) {
        close_ctx_menu(ui, st);
        restore_focus_if_workspace(st);
        return true;
    }
    if matches!(key, jsh_terminal_view::Key::Up) {
        ctx_move_selection(ui, st, -1);
        return true;
    }
    if matches!(key, jsh_terminal_view::Key::Down) {
        ctx_move_selection(ui, st, 1);
        return true;
    }
    if matches!(key, jsh_terminal_view::Key::Enter)
        || matches!(key, jsh_terminal_view::Key::Text(t) if t == " ")
    {
        if let Some(idx) = menu.selected {
            if let Some(e) = menu.entries.get(idx).cloned() {
                if !e.disabled {
                    close_ctx_menu(ui, st);
                    handle_ctx_pick(ui, st, &e.id);
                }
            }
        }
        return true;
    }
    // 菜单打开期间吞掉其它按键，不让终端/全局快捷键误触。
    true
}

pub(crate) fn ctx_pick(ui: &AppWindow, st: &mut Inner, id: String, _index: i32) {
    // 鼠标点击可能发生在任意菜单项上：先关闭菜单再分发动作。
    close_ctx_menu(ui, st);
    handle_ctx_pick(ui, st, &id);
}

fn open_home_card_ctx(ui: &AppWindow, st: &mut Inner, id: i32, x: f32, y: f32) {
    let Some(c) = st.model.find(id).cloned() else {
        return;
    };
    let entries = vec![
        CtxEntry::item(format!("conn-connect:{id}"), "连接")
            .hint("Enter")
            .icon("connect"),
        CtxEntry::item(format!("conn-edit:{id}"), "编辑")
            .hint("F2")
            .icon("pencil"),
        CtxEntry::item(format!("conn-dup:{id}"), "复制连接").icon("copy"),
        CtxEntry::item(
            format!("conn-fav:{id}"),
            if c.fav { "取消收藏" } else { "收藏" },
        )
        .icon("star"),
        CtxEntry::sep(),
        CtxEntry::item(format!("conn-move:{id}"), "移动到分组").icon("folder"),
        CtxEntry::item(format!("conn-copy-group:{id}"), "复制到分组").icon("folder-plus"),
        CtxEntry::sep(),
        CtxEntry::item(format!("conn-delete:{id}"), "删除连接")
            .icon("trash")
            .danger(),
    ];
    open_ctx_menu(
        ui,
        st,
        x,
        y,
        (
            &c.name,
            format!("{} · {}", c.protocol.as_str(), c.address()),
            ctx_proto_icon(c.protocol),
        ),
        entries,
    );
}

fn open_group_pick_ctx(ui: &AppWindow, st: &mut Inner, conn_id: i32, for_copy: bool) {
    let Some(c) = st.model.find(conn_id).cloned() else {
        return;
    };
    let groups = st.model.custom_group_names();
    let mut entries: Vec<CtxEntry> = Vec::new();
    if for_copy {
        for g in &groups {
            let mut e =
                CtxEntry::item(format!("gp-copy:{conn_id}\u{1f}{g}"), g.clone()).icon("folder");
            if c.group.as_deref() == Some(g.as_str()) {
                e = e.hint("当前");
            }
            entries.push(e);
        }
        if c.group.is_some() {
            entries.push(
                CtxEntry::item(format!("gp-copy-ungroup:{conn_id}"), "复制到未分组").icon("folder"),
            );
        }
        entries.push(
            CtxEntry::item(format!("gp-copy-custom:{conn_id}"), "复制到分组…").icon("folder-plus"),
        );
        open_ctx_menu(
            ui,
            st,
            st.ctx_menu.as_ref().map_or(120.0, |m| m.x + 16.0),
            st.ctx_menu.as_ref().map_or(120.0, |m| m.y + 16.0),
            (
                "复制到分组",
                format!(
                    "{} · 当前分组：{}",
                    c.name,
                    c.group.as_deref().unwrap_or("不分组")
                ),
                "copy",
            ),
            entries,
        );
    } else {
        for g in &groups {
            let mut e =
                CtxEntry::item(format!("gp-move:{conn_id}\u{1f}{g}"), g.clone()).icon("folder");
            if c.group.as_deref() == Some(g.as_str()) {
                e = e.disabled("已在其中");
            }
            entries.push(e);
        }
        if c.group.is_some() {
            entries.push(
                CtxEntry::item(format!("gp-move-ungroup:{conn_id}"), "移出分组").icon("folder"),
            );
        }
        entries.push(
            CtxEntry::item(format!("gp-move-custom:{conn_id}"), "输入分组名…").icon("folder-plus"),
        );
        open_ctx_menu(
            ui,
            st,
            st.ctx_menu.as_ref().map_or(120.0, |m| m.x + 16.0),
            st.ctx_menu.as_ref().map_or(120.0, |m| m.y + 16.0),
            (
                "移动到分组",
                format!(
                    "{} · 当前分组：{}",
                    c.name,
                    c.group.as_deref().unwrap_or("不分组")
                ),
                "folder",
            ),
            entries,
        );
    }
}

fn open_home_group_ctx(ui: &AppWindow, st: &mut Inner, name: &str, x: f32, y: f32) {
    if !st.model.custom_group_names().iter().any(|g| g == name) {
        return;
    }
    let entries = vec![
        CtxEntry::item(format!("grp-new:{name}"), "在此分组新建连接").icon("plus"),
        CtxEntry::item(format!("grp-rename:{name}"), "重命名分组").icon("pencil"),
        CtxEntry::item(format!("grp-delete:{name}"), "删除分组")
            .icon("trash")
            .danger(),
    ];
    open_ctx_menu(ui, st, x, y, (name, "自定义分组".into(), "folder"), entries);
}

fn open_home_blank_ctx(ui: &AppWindow, st: &mut Inner, x: f32, y: f32) {
    if st.model.connections.is_empty() && st.model.custom_group_names().is_empty() {
        // 空库：仅保留新建/导入
    }
    let entries = vec![
        CtxEntry::item("home-new", "新建连接").icon("plus"),
        CtxEntry::item("home-import", "导入连接…").icon("upload"),
        CtxEntry::sep(),
        CtxEntry::item("home-refresh", "刷新").icon("refresh"),
    ];
    open_ctx_menu(ui, st, x, y, ("", String::new(), ""), entries);
}

/// 终端右键菜单（宿主事件 ContextMenu 触发；坐标为终端视图内相对坐标，此处按窗口偏移近似）。
pub(crate) fn open_terminal_ctx_menu(ui: &AppWindow, st: &mut Inner, x: f32, y: f32) {
    if st.ctx_menu.is_some()
        || st.settings_open
        || st.command_open
        || st.picker_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
    {
        return;
    }
    let Some(idx) = st.active_index() else {
        return;
    };
    let has_selection = terminal::active_session_terminal(st)
        .map(|t| t.borrow().selected_text().is_some_and(|s| !s.is_empty()))
        .unwrap_or(false);
    let is_ssh = st.sessions[idx].protocol == Protocol::Ssh;
    let has_terminal = terminal::active_session_terminal(st).is_some();
    let mut entries = vec![
        if has_selection {
            CtxEntry::item("term-copy", "复制选中")
                .hint("Ctrl+C")
                .icon("copy")
        } else {
            CtxEntry::item("term-copy", "复制选中")
                .hint("Ctrl+C")
                .icon("copy")
                .disabled("没有选中内容")
        },
        CtxEntry::item("term-paste", "粘贴")
            .hint("Ctrl+V")
            .icon("upload"),
        CtxEntry::item("term-select-all", "全选").icon("grid"),
        CtxEntry::item("term-clear", "清屏").icon("trash"),
        CtxEntry::item(
            "term-toggle-copy-on-select",
            if st.terminal_mgr.copy_on_select {
                "选中自动复制：开"
            } else {
                "选中自动复制：关"
            },
        )
        .icon("copy"),
        CtxEntry::item("term-export-log", "导出终端输出…").icon("download"),
        CtxEntry::sep(),
        CtxEntry::item("term-search", "搜索终端内容")
            .hint("Ctrl+F")
            .icon("search"),
        CtxEntry::item("term-reset-zoom", "重置字号")
            .hint("Ctrl+0")
            .icon("refresh"),
    ];
    if is_ssh && has_terminal {
        entries.push(CtxEntry::sep());
        entries
            .push(CtxEntry::item("term-server-modify", "服务端修改（登录审计面）…").icon("shield"));
    }
    // 优先使用当前活跃终端窗格的真实逻辑原点（分屏下也能精确落到鼠标位置）。
    let (menu_x, menu_y) = if let Some((ox, oy)) = terminal::active_pane_origin(st) {
        (ox + x, oy + y)
    } else {
        let offset_x = if st.sessions[idx].files_open {
            st.prefs.file_panel_width.clamp(220, 640) as f32 + 52.0
        } else {
            52.0
        };
        (x + offset_x, y + 120.0)
    };
    open_ctx_menu(
        ui,
        st,
        menu_x,
        menu_y,
        (
            "终端",
            format!(
                "{} · {}",
                st.sessions[idx].name,
                st.sessions[idx].user_host()
            ),
            "terminal",
        ),
        entries,
    );
}

fn defer_ui_action(st: &mut Inner, action: impl FnOnce(&AppWindow) + 'static) {
    st.pending_ui_action.push_back(Box::new(action));
}

fn open_tab_ctx(ui: &AppWindow, st: &mut Inner, id: i32, x: f32, y: f32) {
    let Some(sess) = st
        .sessions
        .iter()
        .find(|s| s.id == id && !s.pane_secondary && s.detached_window.is_none())
    else {
        return;
    };
    let name = sess.name.clone();
    let proto = sess.protocol;
    let subtitle = format!("{} · {}", proto.as_str(), sess.user_host());
    let host_ip = sess.host.clone();
    let top_count = st.top_level_session_count();
    let graphics = sess.graphics();
    let mut entries = vec![CtxEntry::item(format!("tab-close:{id}"), "关闭")
        .hint("Ctrl+W")
        .icon("close")];
    if top_count > 1 {
        entries.push(CtxEntry::item(format!("tab-close-others:{id}"), "关闭其它").icon("close"));
        entries.push(CtxEntry::item(format!("tab-close-right:{id}"), "关闭右侧标签").icon("close"));
    }
    if graphics {
        entries.push(
            CtxEntry::item(format!("tab-detach:{id}"), "在新窗口中打开")
                .icon("expand")
                .disabled("图形会话仅支持单窗格"),
        );
    } else {
        entries.push(CtxEntry::item(format!("tab-detach:{id}"), "在新窗口中打开").icon("expand"));
    }
    entries.push(
        CtxEntry::item("tab-close-all", "关闭全部")
            .icon("trash")
            .danger(),
    );
    entries.push(CtxEntry::sep());
    entries.push(
        CtxEntry::item(format!("tab-copy-ip:{id}"), format!("复制IP地址（{host_ip}）")).icon("copy"),
    );
    entries.push(
        CtxEntry::item(
            "tab-toggle-recording",
            if st.recording_enabled {
                "关闭会话录像"
            } else {
                "开启会话录像（默认关闭）"
            },
        )
        .icon("record"),
    );
    entries.push(
        CtxEntry::item(
            format!("tab-recording-status:{id}"),
            if st.recording_enabled {
                "查看该标签会话录像状态"
            } else {
                "查看该标签会话录像状态（录像未开启）"
            },
        )
        .icon("info"),
    );
    entries.push(
        CtxEntry::item(format!("tab-new:{id}"), "新建标签页")
            .hint("同连接新标签")
            .icon("plus"),
    );
    open_ctx_menu(
        ui,
        st,
        x,
        y,
        (&name, subtitle, ctx_proto_icon(proto)),
        entries,
    );
}

fn open_file_ctx(ui: &AppWindow, st: &mut Inner, index: i32, x: f32, y: f32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    // 合成根行（index < 0，如 @drives / 根目录）不是真实子项：使用当前目录菜单，
    // 不能 index.max(0) 误指向第一个子项。
    if index < 0 {
        open_file_blank_ctx(ui, st, x, y);
        return;
    }
    let Some(item) = st.sessions[idx].files.get(index as usize).cloned() else {
        return;
    };
    // 右键对象同时成为当前选中项，保证右键菜单的“到此处”/新建/上传目标
    // 与工具栏操作和列表视觉高亮完全一致。
    if st.sessions[idx].tree_selected != index {
        st.sessions[idx].tree_selected = index;
        push_file_panel(ui, st);
    }
    let proto = st.sessions[idx].protocol;
    let is_local = proto == Protocol::Local;
    let is_remote = !is_local;
    let header_subtitle = if item.is_dir {
        "文件夹".to_string()
    } else {
        format!("{} 字节", item.size)
    };
    let icon = if item.is_dir { "folder" } else { "file" };
    let mut entries: Vec<CtxEntry> = Vec::new();
    if item.is_dir {
        entries.push(CtxEntry::item(format!("file-enter:{index}"), "进入目录").icon("folder"));
        if is_local {
            entries.push(
                CtxEntry::item(format!("file-open-folder:{index}"), "在文件管理器中打开")
                    .icon("folder-search"),
            );
        }
    } else {
        entries.push(CtxEntry::item(format!("file-open:{index}"), "在内置编辑器打开").icon("file"));
        if is_local {
            entries.push(
                CtxEntry::item(format!("file-open-system:{index}"), "用系统程序打开")
                    .icon("laptop"),
            );
        }
    }
    if item.is_dir && (is_local || proto == Protocol::Ssh) {
        entries
            .push(CtxEntry::item(format!("file-cd:{index}"), "在终端进入此目录").icon("terminal"));
    }
    if is_local || proto == Protocol::Ssh {
        entries.push(
            CtxEntry::item(format!("file-send-path:{index}"), "发送路径到终端").icon("terminal"),
        );
    }
    entries.push(CtxEntry::sep());
    entries.push(CtxEntry::item("file-new-folder", "新建目录").icon("folder-plus"));
    entries.push(CtxEntry::item("file-new-file", "新建文件").icon("file"));
    if is_remote {
        entries.push(CtxEntry::item("file-upload", "上传文件到此处…").icon("upload"));
    }
    if matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
        entries.push(CtxEntry::item("file-upload-dir", "上传目录到此处…（递归）").icon("upload"));
    }
    if item.is_dir {
        let mut entry =
            CtxEntry::item(format!("file-download:{index}"), "下载目录到本地…").icon("download");
        if !matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
            entry = entry.disabled("当前协议不支持目录递归下载");
        }
        entries.push(entry);
    } else {
        entries.push(
            CtxEntry::item(format!("file-download:{index}"), "下载/另存为…").icon("download"),
        );
    }
    if proto == Protocol::Ssh {
        entries.push(
            CtxEntry::item("file-compress-upload", "压缩上传到此处（tar.gz）").icon("upload"),
        );
        entries.push(
            CtxEntry::item(
                format!("file-compress-download:{index}"),
                "压缩下载（tar.gz）",
            )
            .icon("download"),
        );
    }
    entries.push(CtxEntry::sep());
    entries.push(
        CtxEntry::item(
            format!("file-copy-item:{index}"),
            if item.is_dir { "复制目录" } else { "复制文件" },
        )
        .hint("Ctrl+C")
        .icon("copy"),
    );
    entries.push(
        CtxEntry::item("file-paste-here", "粘贴到此处")
            .hint("Ctrl+V")
            .icon("upload"),
    );
    entries.push(CtxEntry::item(format!("file-copy-name:{index}"), "复制文件名").icon("copy"));
    let mut copy_path_entry =
        CtxEntry::item(format!("file-copy-path:{index}"), "复制路径").icon("copy");
    if item.path.is_empty() {
        copy_path_entry = copy_path_entry.disabled("无可用路径");
    }
    entries.push(copy_path_entry);
    entries.push(
        CtxEntry::item(format!("file-rename:{index}"), "重命名")
            .hint("F2")
            .icon("pencil"),
    );
    entries.push(CtxEntry::item(format!("file-props:{index}"), "查看属性").icon("info"));
    entries.push(
        CtxEntry::item(
            format!("file-delete:{index}"),
            if item.is_dir {
                "删除目录"
            } else {
                "删除文件"
            },
        )
        .hint("Del")
        .icon("trash")
        .danger(),
    );
    entries.push(CtxEntry::sep());
    entries.push(
        CtxEntry::item("file-refresh", "刷新")
            .hint("F5")
            .icon("refresh"),
    );
    open_ctx_menu(ui, st, x, y, (&item.name, header_subtitle, icon), entries);
}

/// 文件列表空白处右键：目标固定为当前目录（同时清除行选中，避免误用旧目标）。
fn open_file_blank_ctx(ui: &AppWindow, st: &mut Inner, x: f32, y: f32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    if st.sessions[idx].tree_selected != -1 {
        st.sessions[idx].tree_selected = -1;
        push_file_panel(ui, st);
    }
    let proto = st.sessions[idx].protocol;
    let dir = st.sessions[idx].file_path.clone();
    let subtitle = if dir.is_empty() { "当前目录".to_string() } else { dir.clone() };
    let mut entries: Vec<CtxEntry> = Vec::new();
    entries.push(CtxEntry::item("file-new-folder", "新建目录").icon("folder-plus"));
    entries.push(CtxEntry::item("file-new-file", "新建文件").icon("file"));
    entries.push(CtxEntry::item(
        "file-upload",
        if proto == Protocol::Local {
            "本地复制文件到此处…"
        } else {
            "上传文件到此处…"
        },
    )
    .icon("upload"));
    if matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
        entries.push(CtxEntry::item("file-upload-dir", "上传目录到此处…（递归）").icon("upload"));
    }
    if proto == Protocol::Ssh {
        entries.push(CtxEntry::item("file-compress-upload", "压缩上传到此处（tar.gz）").icon("upload"));
    }
    entries.push(CtxEntry::sep());
    entries.push(
        CtxEntry::item("file-paste-here", "粘贴到此处")
            .hint("Ctrl+V")
            .icon("upload"),
    );
    entries.push(
        CtxEntry::item("file-refresh", "刷新")
            .hint("F5")
            .icon("refresh"),
    );
    open_ctx_menu(ui, st, x, y, ("当前目录", subtitle, "folder"), entries);
}

/// 统一下载入口（下载按钮 / 远端行拖出 / 本地目录拖出）：
/// 目录：FTP/SMB 递归下载，SFTP 压缩下载；文件：另存为，FTP 已存在同名本地文件时询问断点续传。
fn begin_item_download(ui: &AppWindow, st: &mut Inner, idx: usize, item: &FileItem) {
    let (tab_id, proto, sid) = {
        let s = &st.sessions[idx];
        (s.id, s.protocol, s.service_sid.clone())
    };
    if item.is_dir {
        match proto {
            Protocol::Ssh | Protocol::Ftp | Protocol::Smb => {
                let Some(sid) = sid else {
                    notify(ui, &st.toast_gen, "会话尚未就绪，无法下载目录");
                    return;
                };
                let Some(dir) = native_pick_folder(ui, st, "下载目录到本地：选择保存目录")
                else {
                    return;
                };
                spawn_file_job_ui(
                    st,
                    FileJob::DownloadDir {
                        proto,
                        sid: Some(sid),
                        remote_path: item.path.clone(),
                        local_dir: dir.to_string_lossy().to_string(),
                    },
                    Some(tab_id),
                    false,
                );
            }
            _ => notify(
                ui,
                &st.toast_gen,
                "目录下载仅支持远端会话（本地目录请直接在文件管理器操作）",
            ),
        }
        return;
    }
    let title = if proto == Protocol::Local {
        "本地复制（下载）：另存为"
    } else {
        "下载文件：另存为"
    };
    let Some(path) = native_save_file(
        ui,
        st,
        title,
        &item.name,
        &[FileFilter::new("所有文件", &["*.*"])],
    ) else {
        return;
    };
    let local_path = path.to_string_lossy().to_string();
    if proto == Protocol::Ftp {
        let exists_size = std::fs::metadata(&path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        if exists_size > 0 {
            terminal::clear_focus(st);
            st.confirm_action = Some(ConfirmAction::FtpDownloadResume {
                tab_id,
                proto,
                sid,
                remote_path: item.path.clone(),
                local_path,
            });
            st.confirm_open = true;
            ui.set_confirm_third_label("从断点续传".into());
            ui.set_confirm_third_primary(true);
            ui.set_confirm_check_label("".into());
            ui.set_confirm_checked(false);
            ui.set_confirm_danger(true);
            ui.set_confirm_title("FTP 断点续传".into());
            ui.set_confirm_message(
                format!(
                    "本地已存在同名文件（{}），是否从断点续传？\n选择「从断点续传」将按已有长度续传（服务器不支持 REST 时回退全量）；选择「覆盖原文件」将重新全量下载。",
                    format_size(exists_size)
                )
                .into(),
            );
            ui.set_confirm_label("覆盖原文件".into());
            ui.set_confirm_open(true);
            return;
        }
    }
    spawn_file_job_ui(
        st,
        FileJob::Download {
            proto,
            sid,
            remote_path: item.path.clone(),
            local_path,
            resume: None,
        },
        Some(tab_id),
        true,
    );
}

fn handle_tab_file_ctx(ui: &AppWindow, st: &mut Inner, kind: &str, rest: &str, id: &str) {
    match kind {
        // ── 标签菜单 ─────────────────────────────────────────────────
        "tab-close" => {
            if let Ok(tid) = rest.parse::<i32>() {
                close_tab(ui, st, tid);
            }
        }
        "tab-close-others" => {
            let Ok(tid) = rest.parse::<i32>() else { return };
            let others: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| !s.pane_secondary && s.detached_window.is_none() && s.id != tid)
                .map(|s| s.id)
                .collect();
            for other in others {
                close_tab(ui, st, other);
            }
        }
        "tab-close-right" => {
            let Ok(tid) = rest.parse::<i32>() else { return };
            let ids: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| !s.pane_secondary && s.detached_window.is_none())
                .map(|s| s.id)
                .collect();
            if let Some(pos) = ids.iter().position(|x| *x == tid) {
                for other in ids.into_iter().skip(pos + 1) {
                    close_tab(ui, st, other);
                }
            }
        }
        "tab-close-all" => {
            let ids: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| !s.pane_secondary && s.detached_window.is_none())
                .map(|s| s.id)
                .collect();
            for tid in ids {
                close_tab(ui, st, tid);
            }
        }
        "tab-detach" => {
            let Ok(tid) = rest.parse::<i32>() else { return };
            if let Some(pos) = st
                .sessions
                .iter()
                .position(|s| s.id == tid && !s.pane_secondary && s.detached_window.is_none())
            {
                if st.sessions[pos].graphics() {
                    notify(ui, &st.toast_gen, "图形会话（RDP/VNC）不支持分离窗口");
                    return;
                }
                activate_top_tab(ui, st, tid);
                detach_leaf_to_window(ui, st, None);
            }
        }
        "tab-copy-ip" => {
            let Ok(tid) = rest.parse::<i32>() else { return };
            let Some(sess) = st.sessions.iter().find(|s| s.id == tid) else {
                return;
            };
            let ip = sess.host.clone();
            match copy_to_clipboard(&ip) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制 IP 地址：{ip}")),
                Err(e) => notify(ui, &st.toast_gen, format!("复制 IP 地址失败：{e}")),
            }
        }
        "tab-toggle-recording" => toggle_session_recording(ui, st),
        "tab-recording-status" => {
            let tab_id = rest.parse::<i32>().ok();
            let sess = tab_id.and_then(|tid| {
                st.sessions
                    .iter()
                    .find(|s| s.id == tid)
                    .map(|s| (s.name.clone(), s.service_sid.clone()))
            });
            let Some((name, sid)) = sess else {
                notify(ui, &st.toast_gen, "该标签已关闭，无法查询录像状态");
                return;
            };
            if !st.recording_enabled {
                notify(
                    ui,
                    &st.toast_gen,
                    format!("标签「{name}」：全局会话录像未开启，当前没有录像"),
                );
                return;
            }
            match sid.and_then(|sid| st.backend.service().get_session_recording(&sid).ok()) {
                Some(raw) => {
                    let label = serde_json::from_str::<serde_json::Value>(&raw)
                        .ok()
                        .map(|v| {
                            let active = v.get("active").and_then(|x| x.as_bool()).unwrap_or(false);
                            let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("");
                            let bytes = v.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                            if active {
                                format!("标签「{name}」正在录像：{path}（{bytes} 字节）")
                            } else {
                                format!("标签「{name}」已开启录像选项，尚无录像文件")
                            }
                        })
                        .unwrap_or(raw);
                    notify(ui, &st.toast_gen, label);
                }
                None => notify(
                    ui,
                    &st.toast_gen,
                    format!("标签「{name}」没有可查询的录像状态（会话未就绪或已断开）"),
                ),
            }
        }
        "tab-new" => {
            if let Ok(tid) = rest.parse::<i32>() {
                duplicate_session_by_id(ui, st, tid);
            } else {
                open_local_tab(ui, st);
            }
        }
        // ── 文件列表菜单 ─────────────────────────────────────────────
        "file-open" => {
            if let Ok(i) = rest.parse::<i32>() {
                defer_ui_action(st, move |ui| ui.invoke_file_activated(i));
            }
        }
        "file-enter" => {
            if let Ok(i) = rest.parse::<i32>() {
                // 进入目录/打开文件走双击激活路径：目录进入子目录，文件打开编辑器。
                defer_ui_action(st, move |ui| ui.invoke_file_activated(i));
            }
        }
        "file-refresh" => {
            load_active_dir(ui, st, None);
        }
        "file-new-folder" => defer_ui_action(st, |ui| ui.invoke_file_new_folder()),
        "file-new-file" => defer_ui_action(st, |ui| ui.invoke_file_new_file()),
        "file-upload" => defer_ui_action(st, |ui| ui.invoke_file_upload()),
        "file-download" | "file-rename" | "file-delete" | "file-props" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            st.sessions[idx].tree_selected = i;
            push_file_panel(ui, st);
            match kind {
                "file-download" => defer_ui_action(st, |ui| ui.invoke_file_download()),
                "file-rename" => defer_ui_action(st, |ui| ui.invoke_file_rename()),
                "file-props" => defer_ui_action(st, |ui| ui.invoke_file_props()),
                _ => defer_ui_action(st, |ui| ui.invoke_file_delete()),
            }
        }
        "file-upload-dir" => {
            defer_ui_action(st, |ui| ui.invoke_file_upload_dir());
        }
        "file-compress-upload" => {
            defer_ui_action(st, |ui| ui.invoke_file_compress_upload());
        }
        "file-compress-download" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            st.sessions[idx].tree_selected = i;
            push_file_panel(ui, st);
            defer_ui_action(st, |ui| ui.invoke_file_compress_download());
        }
        "file-copy-name" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            let Some(item) = st.sessions[idx].files.get(i as usize).cloned() else {
                return;
            };
            match copy_to_clipboard(&item.name) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制文件名：{}", item.name)),
                Err(e) => notify(ui, &st.toast_gen, format!("复制文件名失败：{e}")),
            }
        }
        "file-copy-item" => {
            if let Ok(i) = rest.parse::<i32>() {
                if let Some(idx) = st.active_index() {
                    st.sessions[idx].tree_selected = i;
                    push_file_panel(ui, st);
                }
            }
            copy_selected_file_item(ui, st);
        }
        "file-paste-here" => {
            paste_files_into_active(ui, st);
        }
        "file-copy-path" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            let Some(item) = st.sessions[idx].files.get(i as usize).cloned() else {
                return;
            };
            match copy_to_clipboard(&item.path) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制路径：{}", item.path)),
                Err(e) => notify(ui, &st.toast_gen, format!("复制路径失败：{e}")),
            }
        }
        "file-cd" | "file-send-path" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            if i < 0 {
                return;
            }
            let Some(idx) = st.active_index() else { return };
            let Some(item) = st.sessions[idx].files.get(i as usize).cloned() else {
                return;
            };
            // 校验焦点窗格终端属于当前文件面板所属会话，防止分屏/多标签协议错配。
            let Some(focused_idx) = terminal::focused_terminal_session_index(st) else {
                notify(ui, &st.toast_gen, "当前焦点窗格没有可用的终端");
                return;
            };
            let expected_tab_id = st.sessions[idx].id;
            if st.sessions[focused_idx].id != expected_tab_id {
                notify(
                    ui,
                    &st.toast_gen,
                    "当前焦点窗格属于其它会话，已阻止发送当前文件面板的路径；请先聚焦当前标签的终端窗格",
                );
                return;
            }
            if st.sessions[focused_idx].graphics() || st.sessions[focused_idx].terminal.is_none() {
                notify(ui, &st.toast_gen, "当前焦点窗格没有可用的终端");
                return;
            }
            let protocol = st.sessions[focused_idx].protocol;
            let target_path = if kind == "file-cd" && !item.is_dir {
                parent_path(protocol, &item.path)
            } else {
                item.path.clone()
            };
            let local_windows_cmd = protocol == Protocol::Local && cfg!(windows);
            let line = match build_file_shell_line(kind, protocol, &target_path, local_windows_cmd) {
                Ok(line) => line,
                Err(e) => {
                    notify(ui, &st.toast_gen, format!("无法发送路径：{e}"));
                    return;
                }
            };
            if let Err(e) =
                terminal::send_line_to_active_session(ui, st, expected_tab_id, &line)
            {
                notify(ui, &st.toast_gen, e);
                return;
            }
            if kind == "file-cd" {
                restore_focus_if_workspace(st);
            }
        }
        "file-open-system" | "file-open-folder" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            let Some(item) = st.sessions[idx].files.get(i as usize).cloned() else {
                return;
            };
            if let Err(e) = open_in_system(&item.path, kind == "file-open-folder") {
                notify(ui, &st.toast_gen, format!("打开失败：{e}"));
            }
        }
        _ => {
            let _ = id;
        }
    }
}

/// 本地 Windows（cmd.exe）路径：拒绝会触发变量/延迟展开或引号逃逸的字符。
fn windows_cmd_path_is_safe(path: &str) -> bool {
    !path.is_empty() && !path.chars().any(|c| c.is_control() || matches!(c, '"' | '%' | '!'))
}

/// 生成发往终端的路径行：本地 Windows 终端为 cmd.exe，须用双引号并拒绝
/// `%`/`!`/`"`/控制字符；远端 SSH 与非 Windows 本地 shell 继续使用 POSIX 单引号转义。
fn build_file_shell_line(
    kind: &str,
    protocol: Protocol,
    path: &str,
    local_windows_cmd: bool,
) -> Result<String, String> {
    if protocol == Protocol::Local && local_windows_cmd {
        if !windows_cmd_path_is_safe(path) {
            return Err("路径包含 cmd.exe 特殊字符（% ! \" 或控制字符），已拒绝发送".into());
        }
        return Ok(if kind == "file-cd" {
            format!("cd /d \"{path}\"")
        } else {
            format!("\"{path}\" ")
        });
    }
    let quoted = format!("'{}'", path.replace('\'', "'\\''"));
    Ok(if kind == "file-cd" {
        format!("cd {quoted}")
    } else {
        format!("{quoted} ")
    })
}

/// 用系统文件管理器/默认程序打开本地路径。
fn open_in_system(path: &str, reveal_in_folder: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer.exe");
        if reveal_in_folder {
            cmd.arg(format!("/select,{path}"));
        } else {
            cmd.arg(path);
        }
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if reveal_in_folder {
            cmd.arg("-R");
        }
        cmd.arg(path);
        cmd.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if reveal_in_folder {
            std::path::Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string())
        } else {
            path.to_string()
        };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Err("当前平台不支持".into())
}

#[derive(Clone, Debug)]
pub(crate) struct FileClipboardItem {
    pub(crate) proto: Protocol,
    pub(crate) sid: Option<String>,
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) is_dir: bool,
}

/// 复制文件面板当前选中文件/目录（Ctrl+C / 右键菜单共用）：
/// - 本地会话：同步写入系统文件剪贴板（CF_HDROP），可直接粘贴到资源管理器或任意远端会话；
/// - 远端会话（SFTP/FTP/SMB）：记录到应用内文件剪贴板，可在本地会话目录按 Ctrl+V 粘贴下载。
pub(crate) fn copy_selected_file_item(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
        notify(ui, &st.toast_gen, "请先选择要复制的文件或目录");
        return;
    };
    let proto = st.sessions[idx].protocol;
    let sid = st.sessions[idx].service_sid.clone();
    if item.path.is_empty() || item.path == "@drives" {
        notify(ui, &st.toast_gen, "当前选中项不可复制");
        return;
    }
    st.file_clip = Some(FileClipboardItem {
        proto,
        sid,
        path: item.path.clone(),
        name: item.name.clone(),
        is_dir: item.is_dir,
    });
    if proto == Protocol::Local {
        match jsh_clipboard::write_files(std::slice::from_ref(&item.path)) {
            Ok(_) => notify(
                ui,
                &st.toast_gen,
                format!("已复制「{}」（可按 Ctrl+V 粘贴到资源管理器或其它会话）", item.name),
            ),
            Err(_) => notify(
                ui,
                &st.toast_gen,
                format!("已复制「{}」（应用内剪贴板，可按 Ctrl+V 粘贴）", item.name),
            ),
        }
    } else {
        notify(
            ui,
            &st.toast_gen,
            format!("已复制远端项目「{}」（可切换到本地目录按 Ctrl+V 粘贴下载）", item.name),
        );
    }
}

/// 粘贴文件到当前文件面板目标目录（Ctrl+V / 右键菜单共用）：
/// 1. 优先读取系统文件剪贴板（资源管理器或本地会话 Ctrl+C 复制的本地文件/目录），
///    粘贴到本地目录执行本地复制（同目录自动生成副本名），粘贴到 SFTP/FTP/SMB 自动上传；
/// 2. 否则使用应用内文件剪贴板（远端 SFTP/FTP/SMB 项目粘贴到本地目录直接下载）。
pub(crate) fn paste_files_into_active(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let (tab_id, proto, sid, dir, ready) = {
        let s = &st.sessions[idx];
        (
            s.id,
            s.protocol,
            s.service_sid.clone(),
            file_operation_target_dir(s),
            s.phase == Phase::Ready,
        )
    };
    if !matches!(
        proto,
        Protocol::Local | Protocol::Ssh | Protocol::Ftp | Protocol::Smb
    ) {
        notify(ui, &st.toast_gen, "当前会话不支持粘贴文件");
        return;
    }
    if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
        notify(ui, &st.toast_gen, "请先进入目标目录再粘贴");
        return;
    }
    if proto != Protocol::Local && (!ready || sid.is_none()) {
        notify(ui, &st.toast_gen, "会话尚未就绪，无法粘贴上传");
        return;
    }

    // 1) 优先读取系统文件剪贴板（CF_HDROP / file-url / uri-list）
    let mut local_sources: Vec<std::path::PathBuf> = jsh_clipboard::read_files()
        .unwrap_or_default()
        .into_iter()
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists())
        .collect();

    // 若系统剪贴板无文件且应用内剪贴板记录的是本地路径，则回退使用应用内记录。
    if local_sources.is_empty() {
        if let Some(clip) = st.file_clip.as_ref().filter(|c| c.proto == Protocol::Local) {
            let p = std::path::PathBuf::from(&clip.path);
            if p.exists() {
                local_sources.push(p);
            }
        }
    }

    if !local_sources.is_empty() {
        let mut ok_files = 0usize;
        let mut ok_dirs = 0usize;
        for path in local_sources {
            if path.is_dir() {
                match proto {
                    Protocol::Ssh => {
                        spawn_file_job_ui(
                            st,
                            FileJob::UploadCompressed {
                                proto,
                                sid: sid.clone(),
                                local_path: path.to_string_lossy().to_string(),
                                remote_dir: dir.clone(),
                            },
                            Some(tab_id),
                            true,
                        );
                        ok_dirs += 1;
                    }
                    Protocol::Local | Protocol::Ftp | Protocol::Smb => {
                        spawn_file_job_ui(
                            st,
                            FileJob::UploadDir {
                                proto,
                                sid: sid.clone(),
                                local_path: path.to_string_lossy().to_string(),
                                remote_dir: dir.clone(),
                            },
                            Some(tab_id),
                            true,
                        );
                        ok_dirs += 1;
                    }
                    _ => {}
                }
            } else {
                spawn_file_job_ui(
                    st,
                    FileJob::Upload {
                        proto,
                        sid: sid.clone(),
                        remote_dir: dir.clone(),
                        local_path: path.to_string_lossy().to_string(),
                    },
                    Some(tab_id),
                    true,
                );
                ok_files += 1;
            }
        }
        let verb = if proto == Protocol::Local {
            "复制"
        } else {
            "上传"
        };
        notify(
            ui,
            &st.toast_gen,
            format!("已开始粘贴{verb}：{ok_files} 个文件、{ok_dirs} 个目录 → {dir}"),
        );
        return;
    }

    // 2) 应用内远端文件剪贴板 → 粘贴到本地目录（直接下载）
    if let Some(clip) = st.file_clip.clone() {
        if proto == Protocol::Local && clip.proto != Protocol::Local {
            let dir_canon = match std::fs::canonicalize(&dir) {
                Ok(p) if p.is_dir() => p,
                Ok(_) => {
                    notify(ui, &st.toast_gen, "粘贴目标不是目录");
                    return;
                }
                Err(e) => {
                    notify(ui, &st.toast_gen, format!("粘贴目标目录不可访问：{e}"));
                    return;
                }
            };
            let remote_name = match jsh_app_service::safe_local_entry_name(&clip.name) {
                Ok(name) => name.to_string(),
                Err(e) => {
                    notify(ui, &st.toast_gen, format!("无法粘贴：{e}"));
                    return;
                }
            };
            if clip.is_dir {
                match clip.proto {
                    Protocol::Ftp | Protocol::Smb => {
                        spawn_file_job_ui(
                            st,
                            FileJob::DownloadDir {
                                proto: clip.proto,
                                sid: clip.sid,
                                remote_path: clip.path,
                                local_dir: dir_canon.to_string_lossy().to_string(),
                            },
                            Some(tab_id),
                            true,
                        );
                        notify(ui, &st.toast_gen, format!("已开始粘贴下载目录「{}」→ {dir}", clip.name));
                    }
                    Protocol::Ssh => {
                        spawn_file_job_ui(
                            st,
                            FileJob::DownloadCompressed {
                                proto: clip.proto,
                                sid: clip.sid,
                                remote_path: clip.path,
                                local_dir: dir_canon.to_string_lossy().to_string(),
                            },
                            Some(tab_id),
                            true,
                        );
                        notify(ui, &st.toast_gen, format!("已开始粘贴压缩下载目录「{}」→ {dir}", clip.name));
                    }
                    _ => {}
                }
            } else {
                let dest = dir_canon.join(&remote_name);
                if !dest.starts_with(&dir_canon) || dest.parent() != Some(dir_canon.as_path()) {
                    notify(ui, &st.toast_gen, "粘贴目标路径越界，已拒绝");
                    return;
                }
                if let Ok(meta) = std::fs::symlink_metadata(&dest) {
                    if meta.file_type().is_symlink() {
                        notify(ui, &st.toast_gen, "粘贴目标为符号链接，已拒绝覆盖");
                        return;
                    }
                }
                let local_dest = dest.to_string_lossy().to_string();
                spawn_file_job_ui(
                    st,
                    FileJob::Download {
                        proto: clip.proto,
                        sid: clip.sid,
                        remote_path: clip.path,
                        local_path: local_dest,
                        resume: Some(false),
                    },
                    Some(tab_id),
                    true,
                );
                notify(ui, &st.toast_gen, format!("已开始粘贴下载「{}」→ {dir}", clip.name));
            }
            return;
        }
        if proto != Protocol::Local && clip.proto != Protocol::Local {
            notify(ui, &st.toast_gen, "远端之间暂不支持直连粘贴，请先粘贴到本地目录再上传");
            return;
        }
    }

    notify(ui, &st.toast_gen, "剪贴板中没有可粘贴的文件");
}

/// 复制终端选区（Ctrl+C / Ctrl+Shift+C / 右键菜单共用）。
pub(crate) fn copy_terminal_selection(ui: &AppWindow, st: &mut Inner) {
    if let Some(term) = terminal::active_session_terminal(st) {
        let text = term.borrow().selected_text().unwrap_or_default();
        if !text.is_empty() {
            match copy_to_clipboard(&text) {
                Ok(()) => {
                    term.borrow_mut().clear_selection();
                    notify(ui, &st.toast_gen, "已复制选中内容");
                }
                Err(e) => notify(ui, &st.toast_gen, format!("复制失败：{e}")),
            }
        }
        terminal::request_focus(st);
        terminal::tick(ui, st);
    }
}

/// 取消终端选区并恢复终端焦点（选区浮条「取消」按钮）。
pub(crate) fn clear_terminal_selection(ui: &AppWindow, st: &mut Inner) {
    if let Some(term) = terminal::active_session_terminal(st) {
        term.borrow_mut().clear_selection();
    }
    terminal::request_focus(st);
    st.terminal_mgr.dirty = true;
    terminal::tick(ui, st);
}

/// 粘贴系统剪贴板到终端（Ctrl+V / Ctrl+Shift+V / 右键菜单共用，统一尊重多行粘贴确认设置）。
pub(crate) fn paste_into_terminal(ui: &AppWindow, st: &mut Inner) {
    if terminal::active_session_terminal(st).is_some() {
        let text = terminal::clipboard_read_text(st);
        if text.is_empty() {
            notify(ui, &st.toast_gen, "剪贴板为空");
        } else if st.settings_saved.confirm_multiline_paste
            && jsh_terminal_view::needs_multiline_paste_confirm(&text)
        {
            let lines = jsh_terminal_view::paste_line_count(&text);
            let mut preview: String = text.chars().take(400).collect();
            if text.chars().count() > 400 {
                preview.push('…');
            }
            terminal::clear_focus(st);
            st.confirm_action = Some(ConfirmAction::PasteMultiline { text });
            st.confirm_open = true;
            ui.set_confirm_title("确认粘贴多行内容".into());
            ui.set_confirm_message(format!("将粘贴 {lines} 行文本到终端：\n\n{preview}").into());
            ui.set_confirm_label("确认粘贴".into());
            ui.set_confirm_third_label("".into());
            ui.set_confirm_third_primary(false);
            ui.set_confirm_danger(false);
            ui.set_confirm_check_label(
                "以后不再提示（静默粘贴多行内容，可在 设置 → 终端 中重新开启）".into(),
            );
            ui.set_confirm_checked(false);
            ui.set_confirm_open(true);
        } else {
            terminal::paste_text_into_active(ui, st, &text);
        }
    }
}

fn handle_ctx_pick(ui: &AppWindow, st: &mut Inner, id: &str) {
    let (kind, rest) = id.split_once(':').unwrap_or((id, ""));
    // 文件列表右键动作：优先处理（部分通过延后重放既有回调实现）。
    if kind.starts_with("file-") || kind.starts_with("tab-") {
        handle_tab_file_ctx(ui, st, kind, rest, id);
        return;
    }
    match kind {
        "conn-connect" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_profile_session(ui, st, cid);
            }
        }
        "conn-edit" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_editor_edit(ui, st, cid);
            }
        }
        "conn-dup" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st.backend.service().duplicate_profile(&c.service_id, None) {
                Ok(p) => {
                    reload_home(ui, st);
                    notify(ui, &st.toast_gen, format!("已复制连接：{}", p.name));
                }
                Err(e) => notify(ui, &st.toast_gen, format!("复制连接失败：{e}")),
            }
        }
        "conn-fav" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st.backend.service().toggle_fav(&c.service_id) {
                Ok(fav) => {
                    reload_home(ui, st);
                    notify(
                        ui,
                        &st.toast_gen,
                        if fav {
                            format!("已收藏「{}」", c.name)
                        } else {
                            format!("已取消收藏「{}」", c.name)
                        },
                    );
                }
                Err(e) => notify(ui, &st.toast_gen, format!("切换收藏失败：{e}")),
            }
        }
        "conn-move" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_group_pick_ctx(ui, st, cid, false);
            }
        }
        "conn-copy-group" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_group_pick_ctx(ui, st, cid, true);
            }
        }
        "conn-delete" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_delete_connection_confirm(ui, st, cid);
            }
        }
        "gp-move" => {
            let Some((cid, group)) = rest.split_once('\u{1f}') else {
                return;
            };
            let Ok(cid) = cid.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st
                .backend
                .service()
                .set_profile_group(&c.service_id, Some(group))
            {
                Ok(_) => {
                    if !st.model.groups.iter().any(|g| g == group) {
                        st.model.groups.push(group.to_string());
                    }
                    let _ = persist_prefs_now(st);
                    reload_home(ui, st);
                    notify(
                        ui,
                        &st.toast_gen,
                        format!("已将「{}」移入分组：{group}", c.name),
                    );
                }
                Err(e) => notify(ui, &st.toast_gen, format!("设置分组失败：{e}")),
            }
        }
        "gp-move-ungroup" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st.backend.service().set_profile_group(&c.service_id, None) {
                Ok(_) => {
                    reload_home(ui, st);
                    notify(ui, &st.toast_gen, format!("已清除「{}」的分组", c.name));
                }
                Err(e) => notify(ui, &st.toast_gen, format!("清除分组失败：{e}")),
            }
        }
        "gp-copy" => {
            let Some((cid, group)) = rest.split_once('\u{1f}') else {
                return;
            };
            let Ok(cid) = cid.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st
                .backend
                .service()
                .duplicate_profile(&c.service_id, Some(group))
            {
                Ok(p) => {
                    reload_home(ui, st);
                    notify(ui, &st.toast_gen, format!("已复制连接：{}", p.name));
                }
                Err(e) => notify(ui, &st.toast_gen, format!("复制连接失败：{e}")),
            }
        }
        "gp-copy-ungroup" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st
                .backend
                .service()
                .duplicate_profile(&c.service_id, Some(""))
            {
                Ok(p) => {
                    reload_home(ui, st);
                    notify(ui, &st.toast_gen, format!("已复制连接：{}", p.name));
                }
                Err(e) => notify(ui, &st.toast_gen, format!("复制连接失败：{e}")),
            }
        }
        "gp-move-custom" | "gp-copy-custom" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            let (mode, title) = if kind == "gp-move-custom" {
                (
                    PromptMode::MoveToGroup {
                        service_id: c.service_id.clone(),
                        profile_name: c.name.clone(),
                    },
                    "移动到分组",
                )
            } else {
                (
                    PromptMode::CopyToGroup {
                        service_id: c.service_id.clone(),
                    },
                    "复制到分组",
                )
            };
            show_prompt(
                ui,
                st,
                mode,
                title,
                "输入分组名（1-40 字符）或已有分组序号。",
                "输入分组名或序号",
                if kind == "gp-move-custom" {
                    "移动"
                } else {
                    "复制"
                },
                "",
            );
        }
        "grp-new" => {
            open_editor_new(ui, st);
            ui.set_ed_group(rest.to_string().into());
        }
        "grp-rename" => {
            let name = rest.to_string();
            show_prompt(
                ui,
                st,
                PromptMode::RenameGroup(name.clone()),
                "重命名分组",
                "该分组下的连接会同步移动到新分组。",
                "输入新的分组名称",
                "重命名",
                &name,
            );
        }
        "grp-delete" => {
            let name = rest.to_string();
            terminal::clear_focus(st);
            st.confirm_action = Some(ConfirmAction::DeleteGroup(name.clone()));
            st.confirm_open = true;
            ui.set_confirm_title("删除分组".into());
            ui.set_confirm_message(
                format!("删除分组「{name}」？该分组下的连接会保留，但会被清除分组标记。").into(),
            );
            ui.set_confirm_label("删除分组".into());
            ui.set_confirm_third_label("".into());
            ui.set_confirm_third_primary(false);
            ui.set_confirm_check_label("".into());
            ui.set_confirm_checked(false);
            ui.set_confirm_open(true);
        }
        "home-new" => open_editor_new(ui, st),
        "home-import" => {
            if let Some(path) = native_pick_file(
                ui,
                st,
                "导入连接（JSON / ~/.ssh/config）",
                &[FileFilter::new("连接配置 (JSON / SSH config)", &["*.json", "config", "*.*"])],
            ) {
                import_profiles_json_file(ui, st, &path);
            }
        }
        "home-refresh" => {
            reload_home(ui, st);
            st.workspaces = st.backend.service().list_workspaces();
            push_home(ui, st);
        }
        "term-copy" => copy_terminal_selection(ui, st),
        "term-toggle-copy-on-select" => {
            st.terminal_mgr.copy_on_select = !st.terminal_mgr.copy_on_select;
            notify(
                ui,
                &st.toast_gen,
                if st.terminal_mgr.copy_on_select {
                    "已开启：终端鼠标选中后自动复制到剪贴板"
                } else {
                    "已关闭：终端选中自动复制（按 Ctrl+C 复制）"
                },
            );
        }
        "term-export-log" => {
            let Some(term) = terminal::active_session_terminal(st) else {
                notify(ui, &st.toast_gen, "当前会话没有可导出的终端内容");
                return;
            };
            let text = term.borrow_mut().export_full_text();
            if text.is_empty() {
                notify(ui, &st.toast_gen, "终端输出为空");
                return;
            }
            let base = st
                .active_index()
                .map(|i| st.sessions[i].name.clone())
                .unwrap_or_else(|| "terminal".into());
            let safe_base: String = base
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let default_name = format!("{safe_base}.log");
            let filters = [
                crate::file_dialog::FileFilter::new("日志文件", &["*.log", "*.txt"]),
                crate::file_dialog::FileFilter::new("全部文件", &["*.*"]),
            ];
            match crate::file_dialog::save_file("导出终端输出", &default_name, &filters) {
                Ok(Some(path)) => match std::fs::write(&path, text.as_bytes()) {
                    Ok(()) => notify(
                        ui,
                        &st.toast_gen,
                        format!("已导出终端输出到：{}", path.display()),
                    ),
                    Err(e) => notify(ui, &st.toast_gen, format!("写入日志文件失败：{e}")),
                },
                Ok(None) => {}
                Err(e) => notify(ui, &st.toast_gen, format!("打开保存对话框失败：{e}")),
            }
        }
        "term-paste" => paste_into_terminal(ui, st),
        "term-select-all" => {
            if let Some(term) = terminal::active_session_terminal(st) {
                term.borrow_mut().select_all();
                terminal::request_focus(st);
                terminal::tick(ui, st);
            }
        }
        "term-clear" => {
            if let Some(term) = terminal::active_session_terminal(st) {
                term.borrow_mut().clear();
                terminal::request_focus(st);
                terminal::tick(ui, st);
            }
        }
        "term-search" => {
            terminal::open_search(ui, st);
            terminal::tick(ui, st);
        }
        "term-reset-zoom" => {
            terminal::reset_active_zoom(ui, st);
        }
        "term-server-modify" => {
            open_server_mod(ui, st);
        }
        _ => {}
    }
}

fn server_mod_action_label(action: &str) -> &'static str {
    match action {
        "remove_current_login" => "去除本次登录",
        "save_login" => "保存本次登录",
        "disable_lastlog" => "注释 pam_lastlog",
        "audit_exclude_self" => "auditd 排除当前账号",
        "restore" => "回滚审计面修改",
        _ => "服务端修改",
    }
}

/// 打开服务端修改对话框：仅 SSH 已就绪会话可用。
fn open_server_mod(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先打开 SSH 会话");
        return;
    };
    let s = &st.sessions[idx];
    if s.protocol != Protocol::Ssh {
        notify(ui, &st.toast_gen, "服务端修改仅支持 SSH 会话");
        return;
    }
    if s.phase != Phase::Ready {
        notify(ui, &st.toast_gen, "SSH 会话尚未就绪，无法查询服务端审计面");
        return;
    }
    let Some(sid) = s.service_sid.clone() else {
        notify(ui, &st.toast_gen, "SSH 会话缺少服务端 id");
        return;
    };
    st.server_mod_open = true;
    st.server_mod_sid = Some(sid);
    st.server_mod_loaded = false;
    st.server_mod_busy = false;
    ui.set_sm_open(true);
    ui.set_sm_busy(false);
    ui.set_sm_result("".into());
    ui.set_sm_error("".into());
    ui.set_sm_login_ip("".into());
    ui.set_sm_login_time("".into());
    ui.set_sm_target("".into());
    request_server_audit(ui, st);
}

/// 查询审计面状态（新 token 丢弃过期结果）。
fn request_server_audit(ui: &AppWindow, st: &mut Inner) {
    let Some(sid) = st.server_mod_sid.clone() else {
        return;
    };
    let token = st.backend.next_token();
    st.server_mod_token = token;
    ui.set_sm_loading(true);
    ui.set_sm_error("".into());
    st.backend.spawn_server_audit_status(token, sid);
}

fn close_server_mod(ui: &AppWindow, st: &mut Inner) {
    st.server_mod_open = false;
    st.server_mod_sid = None;
    st.server_mod_token = 0;
    st.server_mod_busy = false;
    st.server_mod_loaded = false;
    if matches!(
        st.confirm_action.as_ref(),
        Some(ConfirmAction::ServerRemoveLogin)
    ) {
        close_confirm(ui, st);
    }
    ui.set_sm_open(false);
    ui.set_sm_busy(false);
    ui.set_sm_loading(false);
}

/// 实际发起服务端动作（保存本次登录 / 去除本次登录 或兼容旧动作）。
fn server_mod_execute_action(ui: &AppWindow, st: &mut Inner, action: &str) {
    if st.server_mod_busy {
        return;
    }
    let Some(sid) = st.server_mod_sid.clone() else {
        return;
    };
    st.server_mod_busy = true;
    ui.set_sm_busy(true);
    ui.set_sm_result("".into());
    ui.set_sm_error("".into());
    let token = st.backend.next_token();
    st.server_mod_token = token;
    if action == "save_login" {
        st.backend.spawn_server_save_login(token, sid);
    } else {
        st.backend
            .spawn_server_modify(token, sid, action.to_string());
    }
}

/// 对话框动作入口：
/// - 「去除本次登录」弹出二次确认框，确认后执行远端清理；
/// - 「保存」直接把本次登录写入本机日志（mandatory）。
fn server_mod_action(ui: &AppWindow, st: &mut Inner, action: &str) {
    if st.server_mod_busy {
        return;
    }
    match action {
        "save_login" => server_mod_execute_action(ui, st, "save_login"),
        "remove_current_login" => {
            let ip = ui.get_sm_login_ip().to_string();
            let time = ui.get_sm_login_time().to_string();
            let ip_txt = if ip.trim().is_empty() {
                "未知".to_string()
            } else {
                ip
            };
            let time_txt = if time.trim().is_empty() {
                "未知".to_string()
            } else {
                time
            };
            st.confirm_action = Some(ConfirmAction::ServerRemoveLogin);
            st.confirm_open = true;
            ui.set_confirm_title("确认去除本次登录？".into());
            ui.set_confirm_message(
                format!(
                    "将从目标机的 utmp / wtmp / btmp / lastlog / auth.log 中抹除本次登录记录（地址：{ip_txt}，时间：{time_txt}），不影响同账号的其它会话。此操作不可撤销，请确认该目标在授权演练范围内。"
                )
                .into(),
            );
            ui.set_confirm_label("确认去除".into());
            ui.set_confirm_third_label("".into());
            ui.set_confirm_third_primary(false);
            ui.set_confirm_check_label("".into());
            ui.set_confirm_checked(false);
            ui.set_confirm_danger(true);
            ui.set_confirm_open(true);
        }
        _ => {}
    }
}

fn push_server_audit_ui(
    ui: &AppWindow,
    st: &Inner,
    dto: &jsh_app_service::server_mod::SshAuditStatusDto,
) {
    let _ = st;
    ui.set_sm_login_ip(dto.login_ip.clone().into());
    ui.set_sm_login_time(dto.login_time.clone().into());
    ui.set_sm_target(dto.target.clone().into());
}

fn push_vault(ui: &AppWindow, st: &Inner) {
    ui.set_vault_mode(st.vault.mode.clone().into());
    ui.set_vault_initialized(st.vault.initialized);
    ui.set_vault_unlocked(st.vault.unlocked);
    ui.set_vault_busy(st.vault_busy);
}

/// 设置侧栏搜索匹配（与旧版 SettingsDialog NAV 的 name+keywords 过滤一致）。
/// 返回 (可见页面位掩码 0..10, 可见分组位掩码 0..4)。
fn settings_nav_mask(query: &str) -> (i32, i32) {
    const GROUPS: &[(&str, &[(i32, &str, &str)])] = &[
        (
            "外观与交互",
            &[
                (
                    0,
                    "外观与主题",
                    "主题 强调色 背景 界面缩放 界面字号 密度 配色",
                ),
                (1, "快捷键", "键盘 组合键 hotkey 快捷方式 关闭 托盘"),
            ],
        ),
        (
            "终端与图形",
            &[
                (2, "终端设置", "字体 字号 行高 光标 回滚 配色 xterm 粘贴"),
                (
                    3,
                    "图形远程",
                    "分辨率 帧率 rdp vnc 画质 webgl 显示 跟随窗口 fps",
                ),
            ],
        ),
        (
            "AI 与 MCP",
            &[
                (4, "AI 助手", "供应商 模型 端点 key 提示词 访问控制"),
                (
                    5,
                    "MCP 服务",
                    "mcp 工具 客户端 服务端 授权 ip 别名 连接 claude cursor cline vscode 审计",
                ),
            ],
        ),
        (
            "安全与数据",
            &[
                (6, "凭证保险库", "主口令 密码 加密 keyring 凭证"),
                (
                    7,
                    "主机密钥",
                    "known_hosts 导入 主机密钥 指纹 fingerprint ssh 信任",
                ),
                (8, "审计日志", "日志 commands.log transfers.log 记录 留档"),
                (9, "会话清理", "清理 痕迹 wtmp lastlog 登录记录 服务端"),
            ],
        ),
    ];
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return (0x7ff, 0x1f);
    }
    let mut pages = 0i32;
    let mut groups = 0i32;
    for (gi, (gname, children)) in GROUPS.iter().enumerate() {
        let group_match = gname.to_lowercase().contains(&q);
        let mut matched: Vec<i32> = Vec::new();
        for (page, name, keywords) in children.iter() {
            let hay = format!("{name} {keywords}").to_lowercase();
            if hay.contains(&q) {
                matched.push(*page);
            }
        }
        // 子项命中按子项过滤；仅大区名命中且无子项命中时显示整个大区（原版点击大区标题）。
        let visible = if !matched.is_empty() {
            matched
        } else if group_match {
            children.iter().map(|(page, _, _)| *page).collect()
        } else {
            Vec::new()
        };
        for page in &visible {
            pages |= 1 << *page;
        }
        if !visible.is_empty() || group_match {
            groups |= 1 << gi;
        }
    }
    // 关于与更新：无子项，仅分组标题命中时显示。
    if "关于与更新".contains(&q) {
        groups |= 1 << 4;
        pages |= 1 << 10;
    }
    (pages, groups)
}

/// 将搜索匹配结果写入 Slint 可见性属性；无结果时显示空状态提示。
fn apply_settings_search(ui: &AppWindow, query: &str) {
    let (pages, groups) = settings_nav_mask(query);
    ui.set_settings_search_empty(pages == 0);
    ui.set_settings_show_page_0(pages & 1 != 0);
    ui.set_settings_show_page_1(pages & (1 << 1) != 0);
    ui.set_settings_show_page_2(pages & (1 << 2) != 0);
    ui.set_settings_show_page_3(pages & (1 << 3) != 0);
    ui.set_settings_show_page_4(pages & (1 << 4) != 0);
    ui.set_settings_show_page_5(pages & (1 << 5) != 0);
    ui.set_settings_show_page_6(pages & (1 << 6) != 0);
    ui.set_settings_show_page_7(pages & (1 << 7) != 0);
    ui.set_settings_show_page_8(pages & (1 << 8) != 0);
    ui.set_settings_show_page_9(pages & (1 << 9) != 0);
    ui.set_settings_show_page_10(pages & (1 << 10) != 0);
    ui.set_settings_show_group_0(groups & 1 != 0);
    ui.set_settings_show_group_1(groups & (1 << 1) != 0);
    ui.set_settings_show_group_2(groups & (1 << 2) != 0);
    ui.set_settings_show_group_3(groups & (1 << 3) != 0);
    ui.set_settings_show_group_4(groups & (1 << 4) != 0);
}

pub(crate) fn open_settings(ui: &AppWindow, st: &mut Inner, page: i32) {
    if st.picker_open
        || st.command_open
        || st.editor_open
        || st.file_editor_open
        || st.confirm_open
        || st.prompt_open
        || st.vault_mode_is_uninitialized()
    {
        return;
    }
    close_ctx_menu(ui, st);
    st.recording_shortcut = None;
    st.settings_draft = st.settings_saved.clone();
    st.ai_draft = st.ai_saved.clone();
    st.extra_draft = st.extra_saved.clone();
    st.ai_test_busy = false;
    st.ai_test_status.clear();
    st.ai_fetched_models.clear();
    st.term_theme_query.clear();
    st.term_theme_filter = 0;
    reset_extra_ui_transient(st);
    st.bg_filter = 0;
    // 每次打开设置重置侧栏搜索。
    ui.set_settings_search_text("".into());
    apply_settings_search(ui, "");
    st.settings_page = page;
    st.settings_open = true;
    st.scrollback_text = st.settings_draft.term_scrollback.to_string();
    st.vault = backend::vault_snapshot(st.backend.service());
    st.right_panel_input_focused = false;
    terminal::clear_focus(st);
    refresh_mcp_runtime_on_open(st);
    apply_theme(ui, &st.settings_draft);
    push_settings(ui, st);
    push_shortcut_ui(ui, st);
    push_vault(ui, st);
    ui.set_vault_pass("".into());
    push_workspace(ui, st);
    ui.set_settings_open(true);
}

fn close_settings(ui: &AppWindow, st: &mut Inner, save: bool) {
    if save {
        st.settings_saved = st.settings_draft.clone();
        st.ai_saved = st.ai_draft.clone();
        st.extra_saved = st.extra_draft.clone();
    } else {
        st.settings_draft = st.settings_saved.clone();
        st.ai_draft = st.ai_saved.clone();
        st.extra_draft = st.extra_saved.clone();
    }
    st.recording_shortcut = None;
    st.ai_test_busy = false;
    reset_extra_ui_transient(st);
    st.settings_open = false;
    apply_theme(ui, &st.settings_saved);
    let saved = st.settings_saved.clone();
    terminal::apply_settings(st, &saved);
    if st.page == 1
        && !st.editor_open
        && !st.prompt_open
        && !st.confirm_open
        && !st.file_editor_open
    {
        terminal::request_focus(st);
    }
    push_settings(ui, st);
    push_shortcut_ui(ui, st);
    ui.set_settings_open(false);
    push_workspace(ui, st);
    push_home(ui, st);
}

fn preview_settings(ui: &AppWindow, st: &mut Inner) {
    apply_theme(ui, &st.settings_draft);
    let draft = st.settings_draft.clone();
    terminal::apply_settings(st, &draft);
    push_settings(ui, st);
}

// ── preferences persistence ───────────────────────────────────────────────

fn sync_prefs_fields(st: &mut Inner) {
    st.prefs.groups = st.model.groups.clone();
    st.prefs.connections.group_sel =
        GroupSelection::parse(&st.model.group_sel.key()).unwrap_or(GroupSelection::All);
    st.prefs.connections.density = if st.model.list_compact {
        ListDensity::Compact
    } else {
        ListDensity::Comfortable
    };
}

fn persist_prefs_now(st: &mut Inner) -> Option<String> {
    sync_prefs_fields(st);
    match st.backend.save_prefs(&st.prefs) {
        Ok(()) => {
            st.prefs_dirty_since = None;
            st.prefs_save_failed = false;
            st.prefs_save_error.clear();
            None
        }
        Err(e) => {
            // Keep the pending state so a later change / explicit retry / shutdown
            // can save once the cause is fixed; surface the error in settings.
            st.prefs_dirty_since = Some(Instant::now());
            st.prefs_save_failed = true;
            st.prefs_save_error = e.clone();
            Some(e)
        }
    }
}

fn mark_prefs_dirty(st: &mut Inner) {
    if st.prefs_dirty_since.is_none() {
        st.prefs_dirty_since = Some(Instant::now());
    }
    // A new user change is a fresh retry opportunity after a failed save.
    st.prefs_save_failed = false;
}

fn flush_due_prefs(st: &mut Inner) -> Option<String> {
    if st.prefs_save_failed {
        return None;
    }
    if let Some(since) = st.prefs_dirty_since {
        if since.elapsed() >= PREFS_DEBOUNCE {
            return persist_prefs_now(st);
        }
    }
    None
}

fn retry_save_prefs_now(ui: &AppWindow, st: &mut Inner) {
    st.prefs_save_failed = false;
    if let Some(e) = persist_prefs_now(st) {
        push_extra_ui(ui, st);
        notify(ui, &st.toast_gen, format!("重新保存偏好失败：{e}"));
    } else {
        push_extra_ui(ui, st);
        if st.settings_open {
            push_settings(ui, st);
        }
        notify(ui, &st.toast_gen, "原生偏好已重新保存");
    }
}

/// Explicit user-confirmed recovery after backing up the protected file.
fn backup_and_reset_prefs(ui: &AppWindow, st: &mut Inner) {
    match st.backend.backup_and_reset_prefs_explicitly() {
        Ok((backup, defaults)) => {
            st.prefs = defaults;
            st.prefs_dirty_since = None;
            st.prefs_save_failed = false;
            st.prefs_save_error.clear();
            apply_prefs_to_ui(ui, st);
            reload_home(ui, st);
            push_settings(ui, st);
            push_extra_ui(ui, st);
            let msg = match backup {
                Some(path) => format!(
                    "已备份原偏好文件到 {}，并显式重置为默认偏好",
                    path.display()
                ),
                None => "偏好文件不存在，已显式重置为默认偏好".to_string(),
            };
            notify(ui, &st.toast_gen, msg);
        }
        Err(e) => {
            push_extra_ui(ui, st);
            notify(ui, &st.toast_gen, format!("备份并重置偏好失败：{e}"));
        }
    }
}

/// Flush any debounced preference write immediately (tests / shutdown).
pub fn flush_prefs_now(inner: &Rc<RefCell<Inner>>) -> Option<String> {
    let mut st = inner.borrow_mut();
    if st.prefs_dirty_since.is_some() {
        persist_prefs_now(&mut st)
    } else {
        None
    }
}

/// Selftest helper: inject/remove a pane template in the live preference model.
pub fn set_pane_template_for_test(
    inner: &Rc<RefCell<Inner>>,
    key: String,
    template: Option<PaneTemplate>,
) {
    let mut st = inner.borrow_mut();
    match template {
        Some(tpl) => {
            st.prefs.pane_layout.by_profile.insert(key, tpl);
        }
        None => {
            st.prefs.pane_layout.by_profile.remove(&key);
        }
    }
}

/// Selftest helper: reload native preferences from disk (simulates app restart).
pub fn reload_prefs_from_disk_for_test(inner: &Rc<RefCell<Inner>>) {
    let mut st = inner.borrow_mut();
    st.prefs = st.backend.load_prefs();
}

/// 查询当前持久化的设置窗口尺寸（selftest 断言）。
pub(crate) fn settings_dialog_size_for_test(inner: &Rc<RefCell<Inner>>) -> (f32, f32) {
    let st = inner.borrow();
    (st.dialog_w, st.dialog_h)
}

/// 构造样例传输记录并返回分组投影（selftest 断言分组/排序/标签）。
pub(crate) fn transfer_groups_for_test() -> Vec<(i32, String, bool, String, bool)> {
    let mk = |id: u64, proto: &str, state: &str, resumable: bool, updated_at: u64| TransferRecord {
        id,
        session_id: 1,
        protocol: proto.to_string(),
        direction: "download".to_string(),
        name: format!("task-{id}"),
        local: "C:\\tmp\\f".to_string(),
        remote: "/tmp/f".to_string(),
        state: state.to_string(),
        done: 10,
        total: 100,
        offset: 0,
        resumable,
        error: if state == "failed" {
            Some("network down".to_string())
        } else {
            None
        },
        speed: if state == "running" { 1024 } else { 0 },
        eta: if state == "running" { Some(12) } else { None },
        started_at: 1,
        updated_at,
    };
    let records = vec![
        mk(1, "sftp", "completed", true, 10),
        mk(2, "smb", "running", false, 20),
        mk(3, "smb", "paused", false, 30),
        mk(4, "sftp", "failed", true, 40),
    ];
    let (rows, _, _) = build_transfer_rows(&records);
    rows.into_iter()
        .map(|r| {
            (
                r.group,
                r.group_label.to_string(),
                r.show_group,
                r.subtitle.to_string(),
                r.resumable,
            )
        })
        .collect()
}

/// 测试用：强制设置手动调用所选服务器（跳过连接状态校验，仅用于参数校验路径测试）。
pub(crate) fn set_mcp_call_server_for_test(inner: &Rc<RefCell<Inner>>, server: &str) {
    inner.borrow_mut().extra_ui.mcp_call_server = server.to_string();
}

/// 清空 Toast 队列与活动中心（selftest 隔离用）。
pub(crate) fn clear_toast_center_for_test(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    let bus = inner.borrow().toast_gen.clone();
    {
        let mut c = bus.center.borrow_mut();
        c.items.clear();
        c.activities.clear();
    }
    bus.sync_ui(ui);
    let mut st = inner.borrow_mut();
    st.activity_open = false;
    st.toast_action_kind = 0;
    ui.set_activity_open(false);
}

/// 查询当前 Toast 条数（selftest 断言）。
pub(crate) fn toast_count_for_test(inner: &Rc<RefCell<Inner>>) -> usize {
    inner.borrow().toast_gen.toast_count()
}

/// 查询活动中心条数（selftest 断言）。
pub(crate) fn activity_count_for_test(inner: &Rc<RefCell<Inner>>) -> usize {
    inner.borrow().toast_gen.activity_count()
}

/// 推送一条 Toast（selftest 断言堆叠/过期/动作）。
pub(crate) fn push_toast_for_test(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    kind: i32,
    text: &str,
    action_label: &str,
    action_kind: i32,
    ttl_ms: u64,
) {
    let bus = inner.borrow().toast_gen.clone();
    bus.push(
        ui,
        text.to_string(),
        kind,
        action_label.to_string(),
        action_kind,
        ttl_ms,
    );
}

/// 写入一条带会话号的活动记录（selftest / 后续信息类事件用）。
pub(crate) fn push_activity_for_test(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    kind: i32,
    text: &str,
    sid: Option<&str>,
) {
    let bus = inner.borrow().toast_gen.clone();
    bus.push_activity(ui, kind, text.to_string(), sid.map(|s| s.to_string()));
}

// ── toast helper ──────────────────────────────────────────────────────────

fn notify(ui: &AppWindow, toast_gen: &Rc<ToastBus>, text: impl Into<SharedString>) {
    toast_gen.push(ui, text.into().to_string(), 0, String::new(), 0, 3000);
}

/// 带样式/动作/自定义时长的 Toast（kind: 0 信息 / 1 错误；action_kind 由 toast-action 回调消费）。
fn notify_styled(
    ui: &AppWindow,
    toast_gen: &Rc<ToastBus>,
    text: impl Into<SharedString>,
    kind: i32,
    action_label: &str,
    action_kind: i32,
    ttl_ms: u64,
) {
    toast_gen.push(
        ui,
        text.into().to_string(),
        kind,
        action_label.to_string(),
        action_kind,
        ttl_ms,
    );
}

#[cfg(test)]
mod file_shell_line_tests {
    use super::*;

    #[test]
    fn local_windows_cmd_uses_double_quotes_and_rejects_special_chars() {
        assert_eq!(
            build_file_shell_line("file-cd", Protocol::Local, r"C:\Program Files\Joker", true)
                .unwrap(),
            r#"cd /d "C:\Program Files\Joker""#
        );
        assert_eq!(
            build_file_shell_line("file-send-path", Protocol::Local, r"C:\a b\c.txt", true).unwrap(),
            "\"C:\\a b\\c.txt\" "
        );
        for bad in ["C:\\%PATH%", "C:\\a!b", "C:\\a\"b", "C:\\a\nb", ""] {
            assert!(
                build_file_shell_line("file-cd", Protocol::Local, bad, true).is_err(),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn ssh_and_posix_local_keep_single_quote_escaping() {
        assert_eq!(
            build_file_shell_line("file-cd", Protocol::Ssh, "/home/it's dir", true).unwrap(),
            "cd '/home/it'\\''s dir'"
        );
        assert_eq!(
            build_file_shell_line("file-send-path", Protocol::Local, "/tmp/a b", false).unwrap(),
            "'/tmp/a b' "
        );
    }
}
