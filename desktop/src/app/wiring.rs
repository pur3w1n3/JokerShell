// ── wiring ────────────────────────────────────────────────────────────────

macro_rules! on {
    ($ui:ident, $inner:ident, $setter:ident, |$u:ident, $st:ident $(, $arg:ident : $ty:ty)*| $body:block) => {{
        let weak = $ui.as_weak();
        let __inner = $inner.clone();
        $ui.$setter(move |$($arg: $ty),*| {
            let Some(__ui_value) = weak.upgrade() else { return; };
            let $u = &__ui_value;
            let mut __guard = __inner.borrow_mut();
            let _ = &mut __guard;
            let $st = &mut *__guard;
            let _ = &$st;
            $body
        });
    }};
}

fn start_container_action(
    ui: &AppWindow,
    st: &mut Inner,
    index: i32,
    action: jsh_app_service::HostContainerAction,
) {
    let Some(idx) = st.active_index() else {
        return;
    };
    if st.sessions[idx].protocol != Protocol::Ssh || st.sessions[idx].phase != Phase::Ready {
        notify(ui, &st.toast_gen, "仅已连接的 SSH 会话支持容器操作");
        return;
    }
    let Some(sid) = st.sessions[idx].service_sid.clone() else {
        return;
    };
    let Some(container) = st.sessions[idx]
        .host_targets
        .as_ref()
        .and_then(|t| t.containers.get(index.max(0) as usize))
        .cloned()
    else {
        notify(ui, &st.toast_gen, "容器信息已变化，请刷新后重试");
        return;
    };
    match container.action_command(action) {
        Ok(command) => {
            let token = st.backend.next_token();
            let label = action.label().to_string();
            let name = container.name.clone();
            notify(ui, &st.toast_gen, format!("正在{label} {name}…"));
            st.backend
                .spawn_host_container_action(token, sid, label, name, command);
        }
        Err(e) => notify(ui, &st.toast_gen, e),
    }
}

fn apply_prefs_to_ui(ui: &AppWindow, st: &mut Inner) {
    let prefs = st.prefs.clone();
    st.model
        .set_group_sel(&prefs.connections.group_sel.as_storage_value());
    st.model.list_compact = prefs.connections.density == ListDensity::Compact;
    let w = prefs.file_panel_width.clamp(220, 640) as f32;
    ui.set_ws_file_width(w);
    let ds = clamp_dialog_size(prefs.settings_dialog_size, None);
    st.dialog_w = ds.w as f32;
    st.dialog_h = ds.h as f32;
    ui.set_settings_dialog_w(st.dialog_w);
    ui.set_settings_dialog_h(st.dialog_h);
}

/// Load service data, apply native preferences and push the initial UI state.
pub fn wire_ui(ui: &AppWindow, backend: Arc<Backend>) -> Rc<RefCell<Inner>> {
    let prefs_issue = backend.prefs_protection();
    let prefs = backend.load_prefs();
    let app_settings = backend.service().get_settings();
    let settings_saved = backend::settings_from_app(&app_settings);
    let ai_saved = backend::AiFormState::from_ai(&app_settings.ai);
    let extra_saved = backend::ExtraFormState::from_app(&app_settings);
    let agent_forwarding = backend.service().get_agent_forwarding();
    let recording_enabled = backend.service().get_session_recording_enabled();
    let vault = backend::vault_snapshot(backend.service());
    let workspaces = backend.service().list_workspaces();
    let dialog = clamp_dialog_size(prefs.settings_dialog_size, None);

    let mut model_state = ConnectionModel::empty();
    model_state.set_group_sel(&prefs.connections.group_sel.as_storage_value());
    model_state.list_compact = prefs.connections.density == ListDensity::Compact;

    let inner = Rc::new(RefCell::new(Inner {
        backend: backend.clone(),
        toast_gen: Rc::new(ToastBus::new()),
        activity_open: false,
        model: model_state,
        prefs,
        prefs_dirty_since: None,
        prefs_save_failed: false,
        prefs_save_error: String::new(),
        window_state: WindowState::new(backend.data_dir()),
        window_geom: None,
        window_state_dirty_since: None,
        app_settings,
        ai_saved: ai_saved.clone(),
        ai_draft: ai_saved,
        ai_test_busy: false,
        ai_test_status: String::new(),
        ai_probe_token: 0,
        ai_fetched_models: Vec::new(),
        extra_saved: extra_saved.clone(),
        extra_draft: extra_saved,
        extra_ui: ExtraUiState::default(),
        update_result: None,
        update_progress: None,
        update_checking: false,
        update_check_silent: false,
        update_updating: false,
        update_error: String::new(),
        update_modal_open: false,
        update_banner_dismissed: false,
        update_download_token: 0,
        pending_update_install: None,
        update_quit_approved: false,
        smb_ram_busy: false,
        smb_ram_label: String::new(),
        pending_zmodem_notices: Vec::new(),
        tabs_dirty: false,
        auto_json_tree: false,
        last_json_copy: None,
        os_drag_active: false,
        os_drop_pos: None,
        pending_os_drop: Vec::new(),
        os_drop_target_row: -2,
        os_drop_target_dir: String::new(),
        os_drop_hover_row: -2,
        os_drop_hover_since: None,
        os_drop_hover_done_row: -2,
        os_drop_in_panel: false,
        pending_auth_reports: HashMap::new(),
        pending_action_toasts: Vec::new(),
        workspaces,
        vault,
        vault_busy: false,
        vault_token: 0,
        sessions: Vec::new(),
        active_sid: -1,
        next_tab_id: 0,
        next_pane_id: 0,
        page: 0,
        cancelled_pending: Vec::new(),
        orphan_output: HashMap::new(),
        terminal_dirty: false,
        settings_saved: settings_saved.clone(),
        settings_draft: settings_saved.clone(),
        bg_filter: 0,
        term_theme_query: String::new(),
        term_theme_filter: 0,
        terminal_mgr: TerminalManager::new(),
        graphics: crate::graphics::GraphicsManager::new(),
        settings_open: false,
        settings_page: 0,
        scrollback_text: settings_saved.term_scrollback.to_string(),
        dialog_w: dialog.w as f32,
        dialog_h: dialog.h as f32,
        editor_open: false,
        editor_test_token: 0,
        editor_test_sig: String::new(),
        editor_service_id: None,
        editor_original_fav: false,
        editor_original_auth: String::new(),
        editor_extra_keys: Vec::new(),
        editor_jump_hosts: Vec::new(),
        server_mod_open: false,
        server_mod_sid: None,
        server_mod_token: 0,
        server_mod_busy: false,
        server_mod_loaded: false,
        server_mod_last: None,
        editor_agent_ids: Vec::new(),
        editor_agent_loading: false,
        editor_agent_error: String::new(),
        editor_agent_token: 0,
        prompt_open: false,
        prompt_mode: None,
        confirm_open: false,
        confirm_action: None,
        pending_file_ops: HashMap::new(),
        file_editor: None,
        file_editor_open: false,
        transfers: Vec::new(),
        transfers_dirty: false,
        transfers_last_poll: Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now),
        transfers_last_ui: Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now),
        metrics_watched: None,
        right_panel_input_focused: false,
        agent_forwarding,
        recording_enabled,
        recording_status: String::new(),
        recording_status_at: None,
        forwards_dirty: false,
        forwards_last_poll: Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now),
        command_open: false,
        recording_shortcut: None,
        shortcuts_help_open: false,
        ctx_menu: None,
        pending_term_ctx_menu: None,
        pending_ui_action: VecDeque::new(),
        toast_action_kind: 0,
        home_focus_id: -1,
        last_tab_click: None,
        file_panel_focused: false,
        file_clip: None,
        home_search_focused: false,
        file_panel_input_focused: false,
        file_path_input_focused: false,
        suppress_save_connect_for_test: false,
        closed_tabs: VecDeque::new(),
        command_query: String::new(),
        command_selected: 0,
        command_filtered: Vec::new(),
        command_scroll: 0.0,
        command_focus_seq: 0,
        picker_open: false,
        picker_query: String::new(),
        picker_selected: 0,
        picker_filtered: Vec::new(),
        picker_scroll: 0.0,
        picker_focus_seq: 0,
        quit_suppressed_for_test: false,
        quit_requested_for_test: false,
        startup_notice: prefs_issue.map(|e| {
            format!("原生偏好文件读取失败，已保护原文件不被覆盖（{e}）；本次使用默认偏好，修复或移走原文件后可重新保存。")
        }),
        detached_window_id: None,
        container_window: false,
        settings_sync_rev: 0,
    }));

    {
        let mut st = inner.borrow_mut();
        ui.set_settings_dialog_w(st.dialog_w);
        ui.set_settings_dialog_h(st.dialog_h);
        ui.set_ws_file_width(st.prefs.file_panel_width.clamp(220, 640) as f32);
        ui.set_vault_mode(st.vault.mode.clone().into());
        ui.set_vault_initialized(st.vault.initialized);
        ui.set_vault_unlocked(st.vault.unlocked);
        ui.set_vault_busy(false);
        apply_theme(ui, &st.settings_saved);
        reload_home(ui, &mut st);
        push_settings(ui, &st);
        push_workspace(ui, &mut st);
        push_home(ui, &st);
        push_shortcut_ui(ui, &st);
    }

    // ── window controls ───────────────────────────────────────────────────
    on!(ui, inner, on_win_minimize, |ui, _st| {
        ui.window().set_minimized(true);
    });
    on!(ui, inner, on_win_maximize, |ui, st| {
        let next = !ui.get_win_maximized();
        ui.window().set_maximized(next);
        ui.set_win_maximized(next);
        if st.detached_window_id.is_none() {
            st.window_state_dirty_since = Some(Instant::now());
        }
    });
    on!(ui, inner, on_win_close, |ui, st| {
        let _ = handle_window_close_requested(ui, st);
    });
    on!(ui, inner, on_win_drag_start, |ui, _st| {
        use slint::winit_030::WinitWindowAccessor;
        ui.window().with_winit_window(|w| {
            let _ = w.drag_window();
        });
    });
    // ── command palette ───────────────────────────────────────────────────
    on!(ui, inner, on_open_command_palette, |ui, st| {
        open_command_palette(ui, st);
    });
    on!(ui, inner, on_command_close, |ui, st| {
        close_command_palette(ui, st, true);
    });
    on!(
        ui,
        inner,
        on_command_query_edited,
        |ui, st, text: SharedString| {
            command_query_changed(ui, st, text.to_string());
        }
    );
    on!(
        ui,
        inner,
        on_command_selection_moved,
        |ui, st, delta: i32| {
            move_command_selection(ui, st, delta);
        }
    );
    on!(ui, inner, on_command_selection_set, |ui, st, index: i32| {
        set_command_selection(ui, st, index);
    });
    on!(ui, inner, on_command_execute, |ui, st, index: i32| {
        execute_command_at(ui, st, index);
    });
    on!(ui, inner, on_picker_close, |ui, st| {
        close_connection_picker(ui, st, true);
    });
    on!(
        ui,
        inner,
        on_picker_query_edited,
        |ui, st, text: SharedString| {
            connection_picker_query_changed(ui, st, text.to_string());
        }
    );
    on!(
        ui,
        inner,
        on_picker_selection_moved,
        |ui, st, delta: i32| {
            move_picker_selection(ui, st, delta);
        }
    );
    on!(
        ui,
        inner,
        on_picker_selection_set,
        |ui, st, index: i32| {
            set_picker_selection(ui, st, index);
        }
    );
    on!(ui, inner, on_picker_connect, |ui, st, index: i32| {
        connect_picker_at(ui, st, index);
    });

    // ── home ──────────────────────────────────────────────────────────────
    on!(ui, inner, on_search_edited, |ui, st, text: SharedString| {
        st.model.set_search(&text);
        push_home(ui, st);
    });
    on!(ui, inner, on_clear_search, |ui, st| {
        st.model.set_search("");
        ui.set_search_text("".into());
        push_home(ui, st);
    });
    on!(ui, inner, on_group_selected, |ui, st, key: SharedString| {
        st.prefs.mark_scalar_explicit(ScalarField::GroupSel);
        st.model.set_group_sel(&key);
        if let Some(e) = persist_prefs_now(st) {
            notify(ui, &st.toast_gen, e);
        }
        push_home(ui, st);
    });
    on!(ui, inner, on_proto_changed, |ui, st, tab: i32| {
        st.model.set_proto_tab(tab.max(0) as usize);
        push_home(ui, st);
    });
    on!(ui, inner, on_sort_changed, |ui, st, mode: i32| {
        st.model.set_sort_mode(mode);
        push_home(ui, st);
    });
    on!(ui, inner, on_density_changed, |ui, st, compact: bool| {
        st.prefs.mark_scalar_explicit(ScalarField::Density);
        st.model.list_compact = compact;
        if let Some(e) = persist_prefs_now(st) {
            notify(ui, &st.toast_gen, e);
        }
        push_home(ui, st);
    });
    on!(ui, inner, on_toggle_fav, |ui, st, id: i32| {
        let Some(conn) = st.model.find(id).cloned() else {
            return;
        };
        match st.backend.service().toggle_fav(&conn.service_id) {
            Ok(fav) => {
                reload_home(ui, st);
                notify(
                    ui,
                    &st.toast_gen,
                    if fav {
                        format!("已收藏「{}」", conn.name)
                    } else {
                        format!("已取消收藏「{}」", conn.name)
                    },
                );
            }
            Err(e) => {
                notify(ui, &st.toast_gen, format!("切换收藏失败：{e}"));
            }
        }
    });
    on!(ui, inner, on_connect, |ui, st, id: i32| {
        open_profile_session(ui, st, id);
    });
    on!(ui, inner, on_new_connection, |ui, st| {
        open_editor_new(ui, st);
    });
    on!(ui, inner, on_edit_connection, |ui, st, id: i32| {
        open_editor_edit(ui, st, id);
    });
    on!(ui, inner, on_set_connection_group, |ui, st, id: i32| {
        let Some(conn) = st.model.find(id).cloned() else {
            return;
        };
        let names: Vec<String> = st.model.custom_group_names();
        let msg = if names.is_empty() {
            "输入分组名（1-40 字符）；留空则清除该连接的分组标记。".to_string()
        } else {
            format!(
                "选择已有分组（{}），或在下方输入新分组名；留空则清除该连接的分组标记。",
                names.join(" / ")
            )
        };
        show_prompt(
            ui,
            st,
            PromptMode::SetGroup {
                service_id: conn.service_id.clone(),
                profile_name: conn.name.clone(),
            },
            "设置分组",
            &msg,
            "输入分组名（留空清除）",
            "保存",
            conn.group.as_deref().unwrap_or(""),
        );
        // 可选已有分组列表（与现版 PromptDialog choices 对齐）
        let mut choices: Vec<SharedString> =
            names.iter().cloned().map(SharedString::from).collect();
        choices.push("不分组（清除分组）".into());
        ui.set_prompt_choices_label("选择已有分组".into());
        ui.set_prompt_choices(model(choices));
    });
    on!(ui, inner, on_delete_connection, |ui, st, id: i32| {
        let Some(conn) = st.model.find(id).cloned() else {
            return;
        };
        match st.backend.service().delete_profile(&conn.service_id) {
            Ok(()) => {
                reload_home(ui, st);
                notify(ui, &st.toast_gen, format!("已删除连接：{}", conn.name));
            }
            Err(e) => {
                notify(ui, &st.toast_gen, format!("删除连接失败：{e}"));
            }
        }
    });
    on!(ui, inner, on_new_group, |ui, st| {
        show_prompt(
            ui,
            st,
            PromptMode::NewGroup,
            "新建分组",
            "分组名 1-40 字符；若分组已存在，将直接切换到该分组。",
            "例如：生产环境",
            "新建",
            "",
        );
    });
    on!(ui, inner, on_rename_group, |ui, st, name: SharedString| {
        show_prompt(
            ui,
            st,
            PromptMode::RenameGroup(name.to_string()),
            "重命名分组",
            "该分组下的连接会同步移动到新分组。",
            "输入新的分组名称",
            "重命名",
            &name,
        );
    });
    on!(ui, inner, on_delete_group, |ui, st, name: SharedString| {
        terminal::clear_focus(st);
        let name = name.to_string();
        st.confirm_action = Some(ConfirmAction::DeleteGroup(name.clone()));
        st.confirm_open = true;
        ui.set_confirm_third_label("".into());
        ui.set_confirm_title("删除分组".into());
        ui.set_confirm_message(
            format!("删除分组「{name}」？该分组下的连接会保留，但会被清除分组标记。").into(),
        );
        ui.set_confirm_label("删除分组".into());
        ui.set_confirm_open(true);
    });
    on!(ui, inner, on_more_action, |ui, st, action: i32| {
        match action {
            0 => {
                // Export profiles JSON (no credentials) into <data_dir>/export/.
                match st.backend.service().export_profiles() {
                    Ok(json) => {
                        let dir = st.backend.data_dir().join("export");
                        let secs = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let path = dir.join(format!("jokershell-profiles-{secs}.json"));
                        let res =
                            std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, json));
                        match res {
                            Ok(()) => notify(
                                ui,
                                &st.toast_gen,
                                format!("已导出连接（不含凭证）：{}", path.display()),
                            ),
                            Err(e) => notify(ui, &st.toast_gen, format!("导出连接失败：{e}")),
                        }
                    }
                    Err(e) => notify(ui, &st.toast_gen, format!("导出连接失败：{e}")),
                }
            }
            1 => {
                if let Some(path) = native_pick_file(
                    ui,
                    st,
                    "导入连接（JSON / ~/.ssh/config）",
                    &[FileFilter::new("连接配置 (JSON / SSH config)", &["*.json", "config", "*.*"])],
                ) {
                    import_profiles_json_file(ui, st, &path);
                }
            }
            2 => show_prompt(
                ui,
                st,
                PromptMode::SaveWorkspace,
                "保存工作区",
                "保存当前标签布局，之后可从「更多 → 工作区」一键恢复。",
                "例如：开发环境",
                "保存",
                "",
            ),
            3 => {
                if let Some(path) = native_pick_file(
                    ui,
                    st,
                    "导入旧版偏好文件",
                    &[FileFilter::new("旧版偏好 JSON", &["*.json"])],
                ) {
                    if let Err(e) = import_legacy_preferences_into(ui, st, &path) {
                        notify(ui, &st.toast_gen, format!("导入旧版偏好失败：{e}"));
                    }
                }
            }
            _ => {}
        }
    });
    on!(
        ui,
        inner,
        on_load_workspace,
        |ui, st, name: SharedString| {
            let name = name.to_string();
            match st.backend.service().load_workspace(&name) {
                Ok(()) => {
                    st.workspaces = st.backend.service().list_workspaces();
                    push_home(ui, st);
                    notify(
                        ui,
                        &st.toast_gen,
                        format!("已加载工作区：{name}（请重新打开对应连接）"),
                    );
                }
                Err(e) => notify(ui, &st.toast_gen, format!("加载工作区失败：{e}")),
            }
        }
    );
    on!(ui, inner, on_open_local_terminal, |ui, st| {
        open_local_tab(ui, st);
    });
    on!(ui, inner, on_reset_filters, |ui, st| {
        st.model.set_search("");
        st.prefs.mark_scalar_explicit(ScalarField::GroupSel);
        st.model.set_group_sel("all");
        st.model.set_proto_tab(0);
        st.model.set_sort_mode(0);
        ui.set_search_text("".into());
        let _ = persist_prefs_now(st);
        push_home(ui, st);
    });
    on!(ui, inner, on_open_settings, |ui, st| {
        open_settings(ui, st, 0);
    });
    on!(ui, inner, on_goto_workspace, |ui, st| {
        if !st.sessions.is_empty() {
            st.page = 1;
            terminal::request_focus(st);
            push_workspace(ui, st);
            push_home(ui, st);
        }
    });
    on!(ui, inner, on_check_update, |ui, st| {
        st.update_modal_open = true;
        st.update_banner_dismissed = true;
        if st.update_result.is_none() && !st.update_checking {
            start_update_check(ui, st, false);
        } else {
            push_update_ui(ui, st);
        }
    });
    on!(ui, inner, on_update_open, |ui, st| {
        st.update_modal_open = true;
        if st.update_result.is_none() && !st.update_checking {
            start_update_check(ui, st, false);
        } else {
            push_update_ui(ui, st);
        }
    });
    on!(ui, inner, on_update_close, |ui, st| {
        st.update_modal_open = false;
        push_update_ui(ui, st);
    });
    on!(ui, inner, on_update_check, |ui, st| {
        start_update_check(ui, st, false);
    });
    on!(ui, inner, on_update_start, |ui, st| {
        start_update_download(ui, st);
    });
    on!(ui, inner, on_update_open_release, |ui, st| {
        let Some(url) = st
            .update_result
            .as_ref()
            .map(|r| r.release_url.clone())
            .filter(|u| !u.is_empty())
        else {
            notify(ui, &st.toast_gen, "当前没有可打开的 Release 页面");
            return;
        };
        match crate::updater::open_external_url(&url) {
            Ok(()) => notify(ui, &st.toast_gen, "已在系统浏览器打开 GitHub Release"),
            Err(e) => notify(ui, &st.toast_gen, format!("打开 Release 页面失败：{e}")),
        }
    });
    on!(ui, inner, on_update_dismiss_banner, |ui, st| {
        st.update_banner_dismissed = true;
        push_update_ui(ui, st);
    });

    // ── workspace ─────────────────────────────────────────────────────────
    on!(ui, inner, on_tab_selected, |ui, st, id: i32| {
        // 在连接管理页（page == 0）点击任意会话标签（含当前已激活标签），直接返回工作区并切到该标签。
        if st.page == 0 {
            st.last_tab_click = None;
            switch_to_tab(ui, st, id);
            return;
        }
        let now = Instant::now();
        let is_double_click = st.detached_window_id.is_none()
            && st
                .last_tab_click
                .is_some_and(|(t, prev_id)| prev_id == id && now.duration_since(t) <= Duration::from_millis(450));
        if is_double_click {
            st.last_tab_click = None;
            st.page = 0;
            st.right_panel_input_focused = false;
            terminal::clear_focus(st);
            push_home(ui, st);
            push_workspace(ui, st);
            return;
        }
        st.last_tab_click = Some((now, id));
        if st.active_sid != id {
            switch_to_tab(ui, st, id);
        }
    });
    on!(ui, inner, on_tab_closed, |ui, st, id: i32| {
        close_tab(ui, st, id);
    });
    on!(
        ui,
        inner,
        on_tab_drag_ended,
        |ui, st, id: i32, dx: f32, dy: f32| {
            // 优先用系统屏幕指针位置与窗口外框判定是否真正拖出窗口/落入主窗口，
            // 避免在本窗口内轻微纵向抖动就误拆窗；无窗口句柄（headless/非 Windows）回退位移阈值。
            let drop_decision = evaluate_tab_drop_target(ui, st, dy);
            match drop_decision {
                TabDropDecision::MergeToMain => {
                    merge_detached_to_main(ui, st);
                }
                TabDropDecision::Detach => {
                    switch_to_tab(ui, st, id);
                    if !detach_leaf_to_window(ui, st, None) {
                        notify(ui, &st.toast_gen, "当前标签无法分离到独立窗口");
                    }
                }
                TabDropDecision::Reorder => {
                    if dx > 40.0 {
                        move_tab_order(st, id, 1);
                        push_workspace(ui, st);
                    } else if dx < -40.0 {
                        move_tab_order(st, id, -1);
                        push_workspace(ui, st);
                    }
                }
            }
        }
    );
    on!(ui, inner, on_tab_move, |ui, st, id: i32, delta: i32| {
        move_tab_order(st, id, delta);
        push_workspace(ui, st);
    });
    on!(ui, inner, on_tab_detach, |ui, st, id: i32| {
        // 标签拖出标签栏：切到该标签后把当前叶分离为独立窗口（headless 自测不弹真实窗口）。
        switch_to_tab(ui, st, id);
        if !detach_leaf_to_window(ui, st, None) {
            notify(ui, &st.toast_gen, "当前标签无法分离到独立窗口");
        }
    });
    on!(ui, inner, on_new_tab, |ui, st| {
        open_connection_picker(ui, st);
    });
    on!(ui, inner, on_back_home, |ui, st| {
        st.page = 0;
        st.right_panel_input_focused = false;
        terminal::clear_focus(st);
        push_home(ui, st);
        push_workspace(ui, st);
    });
    on!(ui, inner, on_merge_to_main, |ui, st| {
        if st.container_window {
            notify(ui, &st.toast_gen, "容器浮窗不支持合并回主窗口");
            return;
        }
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
                ui.set_confirm_title("放弃未保存的修改并合并窗口".into());
                ui.set_confirm_message(
                    format!("文件「{name}」有未保存的修改，合并回主窗口后将丢失。").into(),
                );
                ui.set_confirm_label("放弃修改并合并".into());
                ui.set_confirm_open(true);
            } else {
                merge_detached_to_main(ui, st);
            }
        }
    });
    // ── split panes (two-pane workspace) ──────────────────────────────────
    on!(ui, inner, on_pane_split, |ui, st, direction: i32| {
        split_active_pane(ui, st, direction);
    });
    on!(ui, inner, on_pane_focus, |ui, st, pane: i32| {
        focus_pane_callback(ui, st, pane);
    });
    on!(ui, inner, on_pane_close, |ui, st, pane: i32| {
        close_pane_callback(ui, st, pane);
    });
    on!(ui, inner, on_pane_ratio_changed, |ui, st, ratio: f32| {
        ratio_changed_callback(ui, st, ratio);
    });
    on!(
        ui,
        inner,
        on_pane_divider_ratio_changed,
        |ui, st, split_id: i32, ratio: f32| {
            divider_ratio_changed(ui, st, split_id, ratio);
        }
    );
    on!(
        ui,
        inner,
        on_pane_leaf_split,
        |ui, st, leaf_id: i32, direction: i32| {
            split_leaf_by_id(ui, st, leaf_id, direction);
        }
    );
    on!(ui, inner, on_pane_leaf_close, |ui, st, leaf_id: i32| {
        close_leaf_by_id(ui, st, leaf_id);
    });
    on!(ui, inner, on_pane_leaf_focus, |ui, st, leaf_id: i32| {
        focus_leaf_callback(ui, st, leaf_id);
    });
    on!(ui, inner, on_pane_leaf_detach, |ui, st, leaf_id: i32| {
        crate::app::detach_leaf_to_window(ui, st, Some(leaf_id));
    });
    on!(ui, inner, on_pane_leaf_new_local, |ui, st, leaf_id: i32| {
        new_local_in_leaf(ui, st, leaf_id);
    });
    on!(
        ui,
        inner,
        on_pane_leaf_move,
        |ui, st, leaf_id: i32, source_id: i32| {
            move_session_into_leaf(ui, st, leaf_id, source_id);
        }
    );
    on!(
        ui,
        inner,
        on_pane_leaf_connect,
        |ui, st, leaf_id: i32, profile_id: i32| {
            connect_profile_in_leaf(ui, st, leaf_id, profile_id);
        }
    );
    on!(ui, inner, on_pane_empty_new_local, |ui, st, pane: i32| {
        if let Some(leaf_id) = leaf_at_slot(st, pane.max(0) as usize) {
            new_local_in_leaf(ui, st, leaf_id);
        }
    });
    on!(
        ui,
        inner,
        on_pane_empty_move,
        |ui, st, pane: i32, source_id: i32| {
            if let Some(leaf_id) = leaf_at_slot(st, pane.max(0) as usize) {
                move_session_into_leaf(ui, st, leaf_id, source_id);
            }
        }
    );
    on!(
        ui,
        inner,
        on_pane_pointer,
        |ui, st, pane: i32, x: f32, y: f32, event: slint::language::PointerEvent| {
            let slot = pane.max(0) as usize;
            if let Some(leaf_id) = leaf_at_slot(st, slot) {
                if set_active_leaf_state(st, leaf_id) {
                    terminal::request_focus(st);
                    push_workspace(ui, st);
                }
            }
            terminal::on_pointer(ui, st, x, y, &event);
        }
    );
    on!(
        ui,
        inner,
        on_pane_motion,
        |ui, st, pane: i32, x: f32, y: f32| {
            let slot = pane.max(0) as usize;
            terminal::on_motion_in_slot(ui, st, slot, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_pane_wheel,
        |ui,
         st,
         pane: i32,
         x: f32,
         y: f32,
         delta: f32,
         modifiers: slint::language::KeyboardModifiers| {
            let slot = pane.max(0) as usize;
            terminal::on_wheel_in_slot(ui, st, slot, x, y, delta, &modifiers);
        }
    );
    on!(
        ui,
        inner,
        on_pane_scroll_to,
        |ui, st, pane: i32, fraction: f32| {
            let slot = pane.max(0) as usize;
            terminal::on_scroll_to_in_slot(ui, st, slot, fraction);
        }
    );
    on!(
        ui,
        inner,
        on_pane_focus_changed,
        |ui, st, pane: i32, focused: bool| {
            let slot = pane.max(0) as usize;
            terminal::on_pane_focus_changed(ui, st, slot, focused);
        }
    );
    on!(
        ui,
        inner,
        on_pane_geometry,
        |ui, st, pane: i32, width: f32, height: f32, x: f32, y: f32| {
            let slot = pane.max(0) as usize;
            terminal::on_pane_geometry(ui, st, slot, width, height, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_pane_search_changed,
        |ui, st, pane: i32, text: SharedString| {
            let slot = pane.max(0) as usize;
            terminal::search_changed_in_slot(ui, st, slot, text.to_string());
        }
    );
    on!(ui, inner, on_pane_search_next, |ui, st, pane: i32| {
        let slot = pane.max(0) as usize;
        terminal::search_next_in_slot(ui, st, slot);
    });
    on!(ui, inner, on_pane_search_prev, |ui, st, pane: i32| {
        let slot = pane.max(0) as usize;
        terminal::search_prev_in_slot(ui, st, slot);
    });
    on!(ui, inner, on_pane_search_close, |ui, st, pane: i32| {
        let slot = pane.max(0) as usize;
        terminal::close_search_in_slot(ui, st, slot);
    });
    on!(
        ui,
        inner,
        on_pane_search_open_request,
        |ui, st, pane: i32| {
            let slot = pane.max(0) as usize;
            terminal::open_search_in_slot(ui, st, slot);
        }
    );
    on!(ui, inner, on_toggle_files, |ui, st| {
        toggle_files_active(ui, st);
    });
    on!(ui, inner, on_toggle_panel, |ui, st, panel: i32| {
        st.right_panel_input_focused = false;
        if let Some(idx) = st.active_index() {
            let allowed = match panel {
                1 => st.sessions[idx].can_monitor(),
                3 => st.sessions[idx].can_forward(),
                2 | 4 | 5 | 6 => true,
                _ => false,
            };
            if allowed {
                st.sessions[idx].right_panel = if st.sessions[idx].right_panel == panel {
                    0
                } else {
                    panel
                };
            }
        }
        let open4 = st
            .active_index()
            .is_some_and(|i| st.sessions[i].right_panel == 4);
        if open4 {
            refresh_transfers(st);
        }
        let open3 = st
            .active_index()
            .is_some_and(|i| st.sessions[i].right_panel == 3);
        if open3 {
            st.forwards_dirty = true;
        }
        let open_targets = st.active_index().is_some_and(|i| {
            matches!(st.sessions[i].right_panel, 5 | 6)
                && st.sessions[i].protocol == Protocol::Ssh
                && st.sessions[i].phase == Phase::Ready
        });
        if open_targets {
            if let Some(idx) = st.active_index() {
                request_host_targets(st, idx, true);
            }
        }
        push_workspace(ui, st);
    });
    on!(ui, inner, on_close_panel, |ui, st| {
        st.right_panel_input_focused = false;
        if let Some(idx) = st.active_index() {
            st.sessions[idx].right_panel = 0;
        }
        push_workspace(ui, st);
    });
    fn commit_file_path(ui: &AppWindow, st: &mut Inner, path: SharedString) {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (proto, tree_view) = (st.sessions[idx].protocol, st.sessions[idx].file_view_tree);
        let raw = path.trim().to_string();
        let root_default = match proto {
            Protocol::Local if cfg!(windows) => "@drives".to_string(),
            _ => "/".to_string(),
        };
        let normalized = if raw.is_empty() {
            root_default.clone()
        } else {
            raw
        };

        // 跨平台目录树跳转：本地会话在树视图下始终保留顶级根（Windows 为 @drives「此电脑」含全部盘符，
        // macOS/Linux 为 `/`），自动展开祖先链并选中目标目录，避免跳转后丢失其它盘符或父级目录。
        if proto == Protocol::Local && tree_view && normalized != root_default {
            let candidate = std::path::PathBuf::from(&normalized);
            if !candidate.exists() {
                notify(ui, &st.toast_gen, format!("路径不存在：{normalized}"));
                push_file_panel(ui, st);
                return;
            }
            let target_dir = if candidate.is_dir() {
                candidate
            } else {
                candidate.parent().map(|p| p.to_path_buf()).unwrap_or(candidate)
            };
            let canonical = std::fs::canonicalize(&target_dir)
                .map(|p| {
                    let s = p.to_string_lossy().to_string();
                    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
                })
                .unwrap_or_else(|_| target_dir.to_string_lossy().to_string());

            // 构造从顶级根到目标目录的祖先链（如 @drives -> C:\ -> C:\PerfLogs 或 / -> /etc -> /etc/nginx）。
            let mut chain: Vec<String> = Vec::new();
            let mut cur = canonical.clone();
            for _ in 0..64 {
                chain.push(cur.clone());
                if cur == root_default {
                    break;
                }
                let p = parent_path(Protocol::Local, &cur);
                if p == cur || p.is_empty() {
                    if cur != root_default {
                        chain.push(root_default.clone());
                    }
                    break;
                }
                cur = p;
            }
            chain.reverse();

            let backend = st.backend.clone();
            {
                let s = &mut st.sessions[idx];
                s.file_path = root_default.clone();
                s.file_error = None;
                for anc in &chain {
                    if let Ok(items) = local_entries(&backend, anc) {
                        s.tree_children.insert(anc.clone(), items);
                        s.tree_expanded.insert(anc.clone());
                    }
                }
                rebuild_tree_files(s);
                let found = s.files.iter().position(|f| {
                    if cfg!(windows) {
                        f.path.eq_ignore_ascii_case(&canonical)
                    } else {
                        f.path == canonical
                    }
                });
                s.tree_selected = found.map(|i| i as i32).unwrap_or(-1);
            }
            push_file_panel(ui, st);
            if st.sessions[idx].tree_selected >= 0 {
                ui.set_ws_file_reveal_index(st.sessions[idx].tree_selected);
                ui.set_ws_file_reveal_tick(ui.get_ws_file_reveal_tick().wrapping_add(1));
            }
            return;
        }

        // 跨平台目录树跳转：远端（SSH/FTP/SMB）在树视图下同样保留根 `/`，自动展开祖先链并按需加载未缓存目录。
        if proto != Protocol::Local && tree_view {
            let clean = if normalized == "/" {
                "/".to_string()
            } else {
                normalized.trim_end_matches('/').to_string()
            };
            let mut chain: Vec<String> = Vec::new();
            let mut cur = clean.clone();
            for _ in 0..64 {
                chain.push(cur.clone());
                if cur == "/" || cur.is_empty() {
                    break;
                }
                let p = parent_path(proto, &cur);
                if p == cur || p.is_empty() {
                    if cur != "/" {
                        chain.push("/".to_string());
                    }
                    break;
                }
                cur = p;
            }
            chain.reverse();

            let backend = st.backend.clone();
            let sid = st.sessions[idx].service_sid.clone();
            {
                let s = &mut st.sessions[idx];
                s.file_path = "/".to_string();
                s.file_error = None;
                for anc in &chain {
                    s.tree_expanded.insert(anc.clone());
                }
                if let Some(sid) = sid {
                    for anc in &chain {
                        if !s.tree_children.contains_key(anc) && !s.tree_loading.contains(anc) {
                            let token = backend.next_token();
                            s.tree_pending.insert(token, anc.clone());
                            s.tree_loading.insert(anc.clone());
                            backend.spawn_list_dir(sid.clone(), anc.clone(), token, proto);
                        }
                    }
                }
                rebuild_tree_files(s);
                let found = s.files.iter().position(|f| f.path == clean);
                s.tree_selected = found.map(|i| i as i32).unwrap_or(-1);
            }
            push_file_panel(ui, st);
            if st.sessions[idx].tree_selected >= 0 {
                ui.set_ws_file_reveal_index(st.sessions[idx].tree_selected);
                ui.set_ws_file_reveal_tick(ui.get_ws_file_reveal_tick().wrapping_add(1));
            }
            return;
        }

        {
            let s = &mut st.sessions[idx];
            s.file_path = normalized.clone();
            s.tree_selected = -1;
            s.files.clear();
            s.file_error = None;
        }
        if ui.get_ws_file_path() != normalized {
            ui.set_ws_file_path(normalized.into());
        }
        load_active_dir(ui, st, None);
    }
    on!(
        ui,
        inner,
        on_file_path_edited,
        |ui, st, path: SharedString| {
            // 兼容旧回调：等价于提交路径草稿。
            commit_file_path(ui, st, path);
        }
    );
    on!(ui, inner, on_file_path_commit, |ui, st, path: SharedString| {
        commit_file_path(ui, st, path);
    });
    on!(ui, inner, on_file_path_cancel, |ui, st| {
        // 草稿由 UI 恢复为当前已加载路径；这里不改目录、不清空展开状态，只刷新过滤提示。
        st.file_path_input_focused = false;
        push_file_panel(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_path_focus_changed,
        |ui, st, focused: bool| {
            let _ = ui;
            st.file_path_input_focused = focused;
        }
    );
    on!(ui, inner, on_file_width_reset, |ui, st| {
        st.prefs.mark_scalar_explicit(ScalarField::FilePanelWidth);
        st.prefs.file_panel_width = 272;
        ui.set_ws_file_width(272.0);
        mark_prefs_dirty(st);
    });
    on!(
        ui,
        inner,
        on_file_filter_edited,
        |ui, st, text: SharedString| {
            if let Some(idx) = st.active_index() {
                st.sessions[idx].file_filter = text.to_string();
                // Filtering re-indexes the flat row list; clear selection so the
                // highlighted row and operation target never point at a stale index.
                st.sessions[idx].tree_selected = -1;
                expand_ancestors_for_filter(&mut st.sessions[idx]);
                rebuild_tree_files(&mut st.sessions[idx]);
            }
            push_file_panel(ui, st);
        }
    );
    on!(ui, inner, on_file_selected, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if index < 0 {
            let old_sel = st.sessions[idx].tree_selected;
            st.sessions[idx].tree_selected = -1;
            if !update_file_selection_in_place(ui, st, old_sel, -1) {
                push_file_panel(ui, st);
            }
            return;
        }
        let Some(item) = st.sessions[idx].files.get(index as usize).cloned() else {
            return;
        };
        if item.is_dir && st.sessions[idx].file_view_tree {
            // 目录树视图：单击目录行即选中并展开/折叠（懒加载子目录）。
            st.sessions[idx].tree_selected = index;
            toggle_tree_expand(ui, st, idx, &item.path);
        } else if item.is_dir {
            load_active_dir(ui, st, Some(item.path));
        } else {
            let old_sel = st.sessions[idx].tree_selected;
            st.sessions[idx].tree_selected = index;
            if !update_file_selection_in_place(ui, st, old_sel, index) {
                push_file_panel(ui, st);
            }
        }
    });
    on!(ui, inner, on_file_view_changed, |ui, st, tree: bool| {
        if let Some(idx) = st.active_index() {
            let current_dir = file_operation_target_dir(&st.sessions[idx]);
            st.sessions[idx].file_view_tree = tree;
            st.sessions[idx].tree_selected = -1;
            if tree {
                // 切回目录树模式：恢复顶级根（本地 Windows 为 @drives，其余为 /），并自动展开到当前目录。
                commit_file_path(ui, st, current_dir.into());
                return;
            } else {
                // 切到平铺列表模式：展示当前焦点目录内容。
                st.sessions[idx].file_path = current_dir.clone();
                if !st.sessions[idx].tree_children.contains_key(&current_dir) {
                    load_dir_for_index(ui, st, idx, Some(current_dir));
                    return;
                }
                expand_ancestors_for_filter(&mut st.sessions[idx]);
                rebuild_tree_files(&mut st.sessions[idx]);
            }
        }
        push_file_panel(ui, st);
    });
    on!(ui, inner, on_file_toggle_hidden, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        {
            let s = &mut st.sessions[idx];
            s.file_show_hidden = !s.file_show_hidden;
            s.tree_selected = -1;
            expand_ancestors_for_filter(s);
            rebuild_tree_files(s);
        }
        push_file_panel(ui, st);
    });
    on!(ui, inner, on_file_toggle_follow_cwd, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (enabled, cwd_now) = {
            let s = &mut st.sessions[idx];
            s.file_follow_cwd = !s.file_follow_cwd;
            (s.file_follow_cwd, s.cwd.clone())
        };
        if enabled && !cwd_now.is_empty() && (cwd_now.starts_with('/') || (cwd_now.len() >= 2 && cwd_now.as_bytes()[1] == b':')) {
            st.sessions[idx].last_synced_cwd = cwd_now.clone();
            commit_file_path(ui, st, cwd_now.into());
        } else {
            push_file_panel(ui, st);
        }
        notify(
            ui,
            &st.toast_gen,
            if enabled {
                "已开启：文件面板将自动跟随终端目录"
            } else {
                "已关闭：文件面板不再自动跟随终端目录"
            },
        );
    });
    on!(ui, inner, on_file_collapse_all, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        {
            let s = &mut st.sessions[idx];
            s.tree_expanded.clear();
            s.tree_selected = -1;
            rebuild_tree_files(s);
        }
        push_file_panel(ui, st);
    });
    on!(ui, inner, on_file_cycle_sort, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        {
            let s = &mut st.sessions[idx];
            s.file_sort_mode = (s.file_sort_mode + 1).rem_euclid(4);
            s.tree_selected = -1;
            expand_ancestors_for_filter(s);
            rebuild_tree_files(s);
        }
        push_file_panel(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_crumb_selected,
        |ui, st, target: SharedString| {
            let Some(idx) = st.active_index() else {
                return;
            };
            let target = target.trim().to_string();
            if target.is_empty() {
                return;
            }
            {
                let s = &mut st.sessions[idx];
                s.file_filter.clear();
                s.tree_selected = -1;
                // 面包屑点击在平铺视图跳转到目标目录（树模式同样切到平铺，符合路径栏语义）。
                s.file_view_tree = false;
            }
            commit_file_path(ui, st, target.into());
        }
    );
    on!(ui, inner, on_file_props, |ui, st| {
        open_file_props(ui, st);
    });
    on!(ui, inner, on_file_props_close, |ui, _st| {
        ui.set_file_props_open(false);
    });
    on!(ui, inner, on_file_props_copy_name, |ui, st| {
        let name = ui.get_file_props_name().to_string();
        if name.is_empty() {
            return;
        }
        match copy_to_clipboard(&name) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制文件名：{name}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制文件名失败：{e}")),
        }
    });
    on!(
        ui,
        inner,
        on_file_props_apply_chmod,
        |ui, st, mode_str: SharedString| {
            let raw = mode_str.trim();
            let parsed = u32::from_str_radix(raw, 8).ok().filter(|&m| m <= 0o7777);
            let Some(mode) = parsed else {
                notify(
                    ui,
                    &st.toast_gen,
                    format!("权限格式无效（请输入 3~4 位八进制，如 0755 或 644）：{raw}"),
                );
                return;
            };
            let path = ui.get_file_props_path().to_string();
            let Some(idx) = st.active_index() else {
                return;
            };
            let (proto, sid) = (st.sessions[idx].protocol, st.sessions[idx].service_sid.clone());
            if proto != Protocol::Ssh {
                notify(ui, &st.toast_gen, "仅 SFTP 会话支持修改 POSIX 权限");
                return;
            }
            let token = st.backend.next_token();
            st.pending_file_ops.insert(
                token,
                PendingFileOp {
                    tab_id: Some(st.sessions[idx].id),
                    refresh_dir: false,
                },
            );
            st.backend.spawn_file_job(
                token,
                FileJob::Chmod {
                    proto,
                    sid,
                    path,
                    mode,
                },
            );
            ui.set_file_props_perms(format!("{:04o}", mode).into());
        }
    );
    on!(ui, inner, on_file_upload_dir, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if !matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
            notify(ui, &st.toast_gen, "目录递归上传仅支持 SFTP / FTP / SMB 会话");
            return;
        }
        let Some(sid) = sid else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法上传目录");
            return;
        };
        let Some(local) = native_pick_folder(ui, st, "上传目录：选择本机源目录") else {
            return;
        };
        spawn_file_job_ui(
            st,
            FileJob::UploadDir {
                proto,
                sid: Some(sid),
                local_path: local.to_string_lossy().to_string(),
                remote_dir: dir,
            },
            Some(tab_id),
            true,
        );
    });
    on!(ui, inner, on_file_drag_out, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if index < 0 {
            return;
        }
        let Some(item) = st.sessions[idx].files.get(index as usize).cloned() else {
            return;
        };
        let proto = st.sessions[idx].protocol;
        if proto != Protocol::Local {
            // 远端文件/目录拖出（SFTP / FTP / SMB）：跨平台统一进入下载选择流程。
            begin_item_download(ui, st, idx, &item);
            return;
        }
        if item.path.is_empty() || item.path == "@drives" || !std::path::Path::new(&item.path).exists() {
            notify(ui, &st.toast_gen, "拖出项目不存在或不可访问");
            return;
        }
        let paths = vec![item.path.clone()];
        let headless = HEADLESS_TEST.with(|h| h.get());
        if headless {
            match jsh_clipboard::write_files(&paths) {
                Ok(n) => notify(
                    ui,
                    &st.toast_gen,
                    format!("已复制 {n} 项文件到系统剪贴板（拖出）"),
                ),
                Err(e) => notify(ui, &st.toast_gen, format!("拖出文件失败：{e}")),
            }
            return;
        }
        // 必须释放 RefCell<Inner> 借用后再进入 Win32 OLE DoDragDrop 嵌套消息循环，
        // 否则拖出期间 20ms UI 定时器与窗口事件重入会导致 RefCell 借用冲突或界面卡死。
        // macOS / Linux 尚无原生跨进程拖出句柄时自动回退到系统文件剪贴板（NSPasteboard / text/uri-list）。
        let weak_ui = ui.as_weak();
        let toast_gen = st.toast_gen.clone();
        slint::Timer::single_shot(Duration::from_millis(0), move || {
            let msg = match jsh_clipboard::start_file_drag(&paths) {
                Ok(true) => "已拖出复制 1 个项目到文件管理器".to_string(),
                Ok(false) => "已取消拖出项目".to_string(),
                Err(drag_err) => match jsh_clipboard::write_files(&paths) {
                    Ok(n) => format!(
                        "系统拖出回退剪贴板（{drag_err}）：已复制 {n} 项，可按 {} 粘贴",
                        if cfg!(target_os = "macos") { "Cmd+V" } else { "Ctrl+V" }
                    ),
                    Err(e) => format!("拖出项目失败：{drag_err} / {e}"),
                },
            };
            if let Some(ui) = weak_ui.upgrade() {
                notify(&ui, &toast_gen, msg);
            }
        });
    });
    on!(ui, inner, on_file_compress_upload, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if proto != Protocol::Ssh {
            notify(
                ui,
                &st.toast_gen,
                "压缩上传仅支持 SFTP（FTP 远端无法保证解包能力）",
            );
            return;
        }
        let Some(sid) = sid else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法压缩上传");
            return;
        };
        let Some(local) = native_pick_folder(ui, st, "压缩上传：选择要打包上传的本机目录")
        else {
            return;
        };
        spawn_file_job_ui(
            st,
            FileJob::UploadCompressed {
                proto,
                sid: Some(sid),
                local_path: local.to_string_lossy().to_string(),
                remote_dir: dir,
            },
            Some(tab_id),
            true,
        );
    });
    on!(ui, inner, on_file_compress_download, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
            notify(ui, &st.toast_gen, "请先选择要压缩下载的文件或目录");
            return;
        };
        let (tab_id, proto, sid) = {
            let s = &st.sessions[idx];
            (s.id, s.protocol, s.service_sid.clone())
        };
        if proto != Protocol::Ssh {
            notify(
                ui,
                &st.toast_gen,
                "压缩下载仅支持 SFTP（FTP 不支持压缩传输：远端无法解压）",
            );
            return;
        }
        let Some(sid) = sid else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法压缩下载");
            return;
        };
        let Some(dir) = native_pick_folder(ui, st, "压缩下载：选择本地解压目录")
        else {
            return;
        };
        spawn_file_job_ui(
            st,
            FileJob::DownloadCompressed {
                proto,
                sid: Some(sid),
                remote_path: item.path,
                local_dir: dir.to_string_lossy().to_string(),
            },
            Some(tab_id),
            false,
        );
    });
    on!(ui, inner, on_file_props_copy_path, |ui, st| {
        let path = ui.get_file_props_path().to_string();
        if path.is_empty() {
            return;
        }
        match copy_to_clipboard(&path) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制路径：{path}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制路径失败：{e}")),
        }
    });
    on!(ui, inner, on_file_refresh, |ui, st| {
        load_active_dir(ui, st, None);
    });
    on!(ui, inner, on_file_width_changed, |ui, st, width: f32| {
        let _ = ui;
        let w = (width.round() as i64).clamp(220, 640) as u32;
        if w != st.prefs.file_panel_width {
            st.prefs.mark_scalar_explicit(ScalarField::FilePanelWidth);
            st.prefs.file_panel_width = w;
            mark_prefs_dirty(st);
        }
    });
    on!(ui, inner, on_file_up, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let proto = st.sessions[idx].protocol;
        let cur = file_operation_target_dir(&st.sessions[idx]);
        let parent = parent_path(proto, &cur);
        if parent == cur {
            notify(ui, &st.toast_gen, "已在根目录");
            return;
        }
        commit_file_path(ui, st, parent.into());
    });
    on!(ui, inner, on_file_new_folder, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
            notify(ui, &st.toast_gen, "请先进入一个本地目录");
            return;
        }
        let message = format!("在 {dir} 中创建文件夹");
        show_prompt(
            ui,
            st,
            PromptMode::FileMkdir {
                tab_id,
                proto,
                sid,
                dir,
            },
            "新建文件夹",
            &message,
            "文件夹名称",
            "创建",
            "",
        );
    });
    on!(ui, inner, on_file_new_file, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
            notify(ui, &st.toast_gen, "请先进入一个本地目录");
            return;
        }
        let message = format!("在 {dir} 中新建空文件");
        show_prompt(
            ui,
            st,
            PromptMode::FileNew {
                tab_id,
                proto,
                sid,
                dir,
            },
            "新建文件",
            &message,
            "文件名（例如 notes.txt）",
            "创建",
            "",
        );
    });
    on!(ui, inner, on_file_rename, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
            notify(ui, &st.toast_gen, "请先选择要重命名的文件或文件夹");
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                parent_path(s.protocol, &item.path),
            )
        };
        let message = format!("将「{}」重命名为：", item.name);
        show_prompt(
            ui,
            st,
            PromptMode::FileRename {
                tab_id,
                proto,
                sid,
                from: item.path.clone(),
                dir,
                old_name: item.name.clone(),
            },
            "重命名",
            &message,
            "新名称",
            "重命名",
            &item.name,
        );
    });
    on!(ui, inner, on_file_delete, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
            notify(ui, &st.toast_gen, "请先选择要删除的文件或文件夹");
            return;
        };
        let (tab_id, proto, sid) = {
            let s = &st.sessions[idx];
            (s.id, s.protocol, s.service_sid.clone())
        };
        terminal::clear_focus(st);
        st.confirm_action = Some(ConfirmAction::DeleteFile {
            tab_id,
            proto,
            sid,
            path: item.path.clone(),
            is_dir: item.is_dir,
        });
        st.confirm_open = true;
        ui.set_confirm_third_label("".into());
        ui.set_confirm_title(
            if item.is_dir {
                "删除文件夹"
            } else {
                "删除文件"
            }
            .into(),
        );
        let message = if item.is_dir {
            format!(
                "确定删除文件夹「{}」？文件夹及其中的全部内容将被递归删除，且无法恢复。",
                item.name
            )
        } else {
            format!("确定删除文件「{}」？此操作无法恢复。", item.name)
        };
        ui.set_confirm_message(message.into());
        ui.set_confirm_label("删除".into());
        ui.set_confirm_open(true);
    });
    on!(ui, inner, on_file_upload, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
            notify(ui, &st.toast_gen, "请先进入目标目录");
            return;
        }
        let title = if proto == Protocol::Local {
            "本地复制（上传）：选择源文件"
        } else {
            "上传文件：选择本机源文件"
        };
        let Some(path) = native_pick_file(ui, st, title, &[FileFilter::new("所有文件", &["*.*"])])
        else {
            return;
        };
        if !path.is_file() {
            notify(
                ui,
                &st.toast_gen,
                format!("所选源文件不存在或不可读取：{}", path.display()),
            );
            return;
        }
        spawn_file_job_ui(
            st,
            FileJob::Upload {
                proto,
                sid,
                remote_dir: dir,
                local_path: path.to_string_lossy().to_string(),
            },
            Some(tab_id),
            true,
        );
    });
    on!(ui, inner, on_file_download, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
            notify(ui, &st.toast_gen, "请先选择要下载/复制的文件");
            return;
        };
        begin_item_download(ui, st, idx, &item);
    });
    on!(ui, inner, on_file_copy_path, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let path = {
            let s = &st.sessions[idx];
            selected_file(s)
                .map(|f| f.path.clone())
                .unwrap_or_else(|| s.file_path.clone())
        };
        match copy_to_clipboard(&path) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制路径：{path}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制路径失败（{path}）：{e}")),
        }
    });
    on!(ui, inner, on_file_sudo, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let proto = st.sessions[idx].protocol;
        if proto != Protocol::Ssh {
            notify(ui, &st.toast_gen, "仅 SSH 会话支持 SUDO 提权");
            return;
        }
        let Some(sid) = st.sessions[idx].service_sid.clone() else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法启用 SUDO 提权");
            return;
        };
        if matches!(st.sessions[idx].sudo_state, 1 | 2) {
            st.sessions[idx].sudo_state = 3;
            match st.backend.service().probe_sftp(&sid) {
                Ok(()) => notify(ui, &st.toast_gen, "正在探测 SUDO 状态…"),
                Err(e) => notify(ui, &st.toast_gen, format!("探测 SUDO 状态失败：{e}")),
            }
            push_workspace(ui, st);
            return;
        }
        // 直接继承当前 SSH 会话的账号密码或私钥（NOPASSWD / 会话凭证密码），无需额外弹窗输入。
        st.sessions[idx].sudo_state = 3;
        push_workspace(ui, st);
        match st.backend.service().enable_sudo(&sid, None) {
            Ok(()) => notify(ui, &st.toast_gen, "正在使用当前会话凭证启用 SUDO 提权…"),
            Err(e) => {
                st.sessions[idx].sudo_state = 0;
                push_workspace(ui, st);
                notify(ui, &st.toast_gen, format!("启用 SUDO 提权失败：{e}"));
            }
        }
    });
    on!(ui, inner, on_file_smb_ram, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].protocol != Protocol::Smb {
            notify(ui, &st.toast_gen, "仅 SMB 会话支持受限管理员设置");
            return;
        }
        if st.smb_ram_busy {
            return;
        }
        let Some(sid) = st.sessions[idx].service_sid.clone() else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法查询受限管理员状态");
            return;
        };
        st.smb_ram_busy = true;
        st.smb_ram_label = "查询中".into();
        push_workspace(ui, st);
        st.backend.spawn_smb_ram_status(sid);
    });
    on!(ui, inner, on_file_activated, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if index < 0 {
            return;
        }
        let Some(item) = st.sessions[idx].files.get(index as usize).cloned() else {
            return;
        };
        if item.is_dir {
            load_dir_for_index(ui, st, idx, Some(item.path));
        } else {
            open_file_editor_for_item(ui, st, idx, item);
        }
    });
    on!(
        ui,
        inner,
        on_transfer_action,
        |ui, st, action: i32, task_id: i32| {
            let _ = ui;
            if task_id < 0 {
                return;
            }
            let action = match action {
                0 => TransferAction::Pause,
                1 => TransferAction::Resume,
                2 => TransferAction::Cancel,
                3 => TransferAction::Retry,
                _ => return,
            };
            let token = st.backend.next_token();
            st.backend.spawn_file_job(
                token,
                FileJob::TransferAction {
                    action,
                    task_id: task_id as u64,
                },
            );
        }
    );
    on!(ui, inner, on_transfer_clear, |ui, st| {
        let _ = ui;
        let token = st.backend.next_token();
        st.backend.spawn_file_job(token, FileJob::ClearTransfers);
    });
    on!(ui, inner, on_transfer_refresh, |ui, st| {
        refresh_transfers_ui(ui, st);
    });
    on!(
        ui,
        inner,
        on_transfer_copy_error,
        |ui, st, error: SharedString| {
            let text = error.to_string();
            if text.is_empty() {
                return;
            }
            match copy_to_clipboard(&text) {
                Ok(()) => notify(ui, &st.toast_gen, "已复制错误信息"),
                Err(e) => notify(ui, &st.toast_gen, format!("复制错误信息失败：{e}")),
            }
        }
    );
    on!(ui, inner, on_metrics_copy_host, |ui, st| {
        let host = ui.get_ws_metrics().host.to_string();
        if host.is_empty() || host == "—" {
            notify(ui, &st.toast_gen, "当前没有可复制的数据来源主机名");
            return;
        }
        match copy_to_clipboard(&host) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制主机名：{host}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制主机名失败：{e}")),
        }
    });
    // ── 右侧面板：AI 助手 / 端口转发 / Agent 转发 / 输入焦点 ────────────
    on!(
        ui,
        inner,
        on_panel_input_focused,
        |ui, st, focused: bool| {
            let _ = ui;
            st.right_panel_input_focused = focused;
        }
    );
    on!(
        ui,
        inner,
        on_ai_input_edited,
        |ui, st, text: SharedString| {
            let Some(idx) = st.active_index() else {
                return;
            };
            let s = &mut st.sessions[idx];
            s.ai.input = text.to_string();
            let can_send = ai_can_send(&s.ai);
            ui.set_ws_ai_can_send(can_send);
        }
    );
    on!(ui, inner, on_ai_attach_image, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].ai.in_flight {
            notify(ui, &st.toast_gen, "AI 正在处理中，请先停止后再附加图片");
            return;
        }
        if st.sessions[idx].ai.images.len() >= 4 {
            notify(ui, &st.toast_gen, "单次最多附加 4 张图片");
            return;
        }
        let picked = match file_dialog::pick_files(
            "选择图片附件（可多选）",
            &[FileFilter::new(
                "图片",
                &["png", "jpg", "jpeg", "webp", "gif"],
            )],
        ) {
            Ok(paths) => paths,
            Err(e) => {
                notify(ui, &st.toast_gen, format!("打开文件对话框失败：{e}"));
                return;
            }
        };
        if picked.is_empty() {
            return;
        }
        let mut changed = false;
        let mut messages: Vec<String> = Vec::new();
        for path in picked {
            let Some(session) = st.sessions.get_mut(idx) else {
                break;
            };
            if session.ai.images.len() >= 4 {
                messages.push("单次最多附加 4 张图片".into());
                break;
            }
            match ai_read_image_file(&path) {
                Ok(img) => {
                    if let Err(e) = append_ai_attachment(session, &img.mime, img.base64, &img.name)
                    {
                        messages.push(e);
                    } else {
                        changed = true;
                    }
                }
                Err(e) => {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("image");
                    if e == "超过 4MB 限制" {
                        messages.push(format!("图片 {name} 超过 4MB 限制，已跳过"));
                    } else {
                        messages.push(format!("附加图片失败：{e}"));
                    }
                }
            }
        }
        if changed {
            push_workspace(ui, st);
        }
        if let Some(last) = messages.last() {
            notify(ui, &st.toast_gen, last.clone());
        }
    });
    on!(ui, inner, on_ai_paste_image, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].ai.in_flight {
            notify(ui, &st.toast_gen, "AI 正在处理中，请先停止后再粘贴图片");
            return;
        }
        if st.sessions[idx].ai.images.len() >= 4 {
            notify(ui, &st.toast_gen, "单次最多附加 4 张图片");
            return;
        }
        match read_clipboard_image_base64() {
            Ok(Some(b64)) => {
                let session = &mut st.sessions[idx];
                match append_ai_attachment(session, "image/png", b64, "截图.png") {
                    Ok(()) => {
                        push_workspace(ui, st);
                        notify(ui, &st.toast_gen, "已从剪贴板粘贴截图");
                    }
                    Err(e) => notify(ui, &st.toast_gen, e),
                }
            }
            Ok(None) => notify(ui, &st.toast_gen, "剪贴板中没有图片"),
            Err(e) => notify(ui, &st.toast_gen, format!("读取剪贴板图片失败：{e}")),
        }
    });
    on!(ui, inner, on_ai_remove_image, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let s = &mut st.sessions[idx];
        let i = index.max(0) as usize;
        if i < s.ai.images.len() {
            s.ai.images.remove(i);
            push_workspace(ui, st);
        }
    });
    on!(ui, inner, on_ai_send, |ui, st| {
        let text = ui.get_ws_ai_input().to_string();
        ai_send_text(ui, st, &text);
    });
    on!(ui, inner, on_ai_quick_prompt, |ui, st, index: i32| {
        const QUICK_PROMPTS: [&str; 4] = [
            "读取当前终端输出并分析报错原因",
            "检查系统负载、内存和磁盘占用",
            "列出当前会话和已保存连接",
            "帮我生成安全清理日志的命令",
        ];
        let Some(text) = QUICK_PROMPTS.get(index.max(0) as usize) else {
            return;
        };
        let text = text.to_string();
        if let Some(idx) = st.active_index() {
            st.sessions[idx].ai.input = text.clone();
        }
        ai_send_text(ui, st, &text);
    });
    on!(ui, inner, on_ai_stop, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let sid = st.sessions[idx].service_sid.clone();
        match st.backend.service().ai_cancel(sid.as_deref()) {
            Ok(count) => {
                let had = {
                    let s = &mut st.sessions[idx];
                    let had = s.ai.in_flight || s.ai.streaming_request.is_some();
                    s.ai.in_flight = false;
                    s.ai.streaming_request = None;
                    // 停止时立即把等待/确认中的工具卡片置为已取消，解除发送按钮阻塞。
                    for it in s.ai.items.iter_mut() {
                        if it.kind == AiItemKind::Tool
                            && matches!(it.status.as_str(), "pending-confirm" | "confirming")
                        {
                            it.status = "cancelled".into();
                        }
                    }
                    s.ai.min_request_id = s.ai.max_request_id.saturating_add(1);
                    s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                    if had && count == 0 {
                        let mut item = AiItem::new(AiItemKind::Error);
                        item.text = "已停止（服务端无在途请求，UI 状态已复位）".into();
                        s.ai.items.push(item);
                        s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                    }
                    had
                };
                push_workspace(ui, st);
                let msg = if count > 0 {
                    "已请求停止当前 AI 请求".to_string()
                } else if had {
                    "已停止本轮 AI（UI 状态已复位）".to_string()
                } else {
                    "当前没有进行中的 AI 请求".to_string()
                };
                notify(ui, &st.toast_gen, msg);
            }
            Err(e) => notify(ui, &st.toast_gen, format!("取消 AI 请求失败：{e}")),
        }
    });
    on!(ui, inner, on_ai_clear, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].ai.in_flight {
            notify(ui, &st.toast_gen, "AI 正在处理中，请先停止后再清空");
            return;
        }
        {
            let s = &mut st.sessions[idx];
            s.ai.items.clear();
            s.ai.streaming_request = None;
            s.ai.min_request_id = s.ai.max_request_id.saturating_add(1);
            s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
        }
        push_workspace(ui, st);
    });
    on!(ui, inner, on_ai_thinking_toggle, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if index >= 0 {
            if let Some(item) = st.sessions[idx].ai.items.get_mut(index as usize) {
                if item.kind == AiItemKind::Thinking {
                    item.expanded = !item.expanded;
                }
            }
        }
        push_workspace(ui, st);
    });

    on!(ui, inner, on_ai_result_toggle, |ui, st, index: i32| {
        let Some(sidx) = st.active_index() else {
            return;
        };
        if index < 0 {
            return;
        }
        {
            let s = &mut st.sessions[sidx];
            if let Some(item) = s.ai.items.get_mut(index as usize) {
                if item.kind == AiItemKind::Tool {
                    item.result_expanded = !item.result_expanded;
                }
            }
        }
        push_workspace(ui, st);
    });
    on!(
        ui,
        inner,
        on_ai_confirm_tool,
        |ui, st, request_id: i32, call_id: SharedString, allow: bool| {
            if request_id < 0 {
                return;
            }
            let rid = request_id as u64;
            let cid = call_id.to_string();
            let Some(idx) = st.active_index() else {
                return;
            };
            let Some(item) = st.sessions[idx].ai.items.iter_mut().find(|i| {
                i.kind == AiItemKind::Tool && i.request_id == rid && i.call_id == cid
            }) else {
                return;
            };
            // 防重复点击/重复回调：仅允许 pending-confirm 状态发起确认。
            if item.status != "pending-confirm" {
                return;
            }
            item.status = "confirming".into();
            st.sessions[idx].ai.scroll_tick = st.sessions[idx].ai.scroll_tick.wrapping_add(1);
            push_workspace(ui, st);
            st.backend.spawn_ai_confirm(rid, cid, allow);
        }
    );
    on!(ui, inner, on_forward_pick_kind, |ui, st, kind: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let k = kind.clamp(0, 2);
        {
            let s = &mut st.sessions[idx];
            s.forward_kind = k;
            if k == 2 {
                s.forward_target.clear();
                if s.forward_listen.trim().is_empty() {
                    s.forward_listen = "0.0.0.0:1080".into();
                }
            } else if s.forward_listen.trim().is_empty() {
                s.forward_listen = "127.0.0.1:8080".into();
            }
        }
        push_forwards_ui(ui, st);
    });
    on!(
        ui,
        inner,
        on_forward_listen_edited,
        |ui, st, text: SharedString| {
            let _ = ui;
            if let Some(idx) = st.active_index() {
                st.sessions[idx].forward_listen = text.to_string();
            }
        }
    );
    on!(
        ui,
        inner,
        on_forward_target_edited,
        |ui, st, text: SharedString| {
            let _ = ui;
            if let Some(idx) = st.active_index() {
                st.sessions[idx].forward_target = text.to_string();
            }
        }
    );
    on!(ui, inner, on_forward_add, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (proto, ready, sid, kind, listen, target) = {
            let s = &st.sessions[idx];
            (
                s.protocol,
                s.phase == Phase::Ready && s.service_sid.is_some(),
                s.service_sid.clone(),
                s.forward_kind,
                s.forward_listen.clone(),
                s.forward_target.clone(),
            )
        };
        if proto != Protocol::Ssh || !ready {
            notify(ui, &st.toast_gen, "仅 SSH 已就绪会话支持端口转发");
            return;
        }
        let Some(sid) = sid else {
            notify(ui, &st.toast_gen, "仅 SSH 已就绪会话支持端口转发");
            return;
        };
        let (listen, target) = match validate_forward_form(kind, &listen, &target) {
            Ok(v) => v,
            Err(e) => {
                notify(ui, &st.toast_gen, format!("端口转发参数无效：{e}"));
                return;
            }
        };
        match st
            .backend
            .service()
            .add_forward(&sid, kind, &listen, &target)
        {
            Ok(()) => {
                {
                    let s = &mut st.sessions[idx];
                    s.forward_listen.clear();
                    s.forward_target.clear();
                }
                st.forwards_dirty = true;
                push_workspace(ui, st);
                notify(ui, &st.toast_gen, "已提交端口转发规则，等待服务确认…");
            }
            Err(e) => notify(ui, &st.toast_gen, format!("添加端口转发失败：{e}")),
        }
    });
    on!(ui, inner, on_forward_remove, |ui, st, id: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].protocol != Protocol::Ssh {
            notify(ui, &st.toast_gen, "仅 SSH 会话支持端口转发");
            return;
        }
        let Some(sid) = st.sessions[idx].service_sid.clone() else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法移除转发");
            return;
        };
        if id < 0 {
            return;
        }
        match st.backend.service().remove_forward(&sid, id as u64) {
            Ok(()) => {
                st.forwards_dirty = true;
                push_workspace(ui, st);
                notify(
                    ui,
                    &st.toast_gen,
                    format!("已请求停止端口转发 [{id}]，等待服务确认…"),
                );
            }
            Err(e) => notify(ui, &st.toast_gen, format!("移除端口转发失败：{e}")),
        }
    });
    on!(ui, inner, on_toggle_agent_forwarding, |ui, st| {
        let next = !st.agent_forwarding;
        match st.backend.service().set_agent_forwarding(next) {
            Ok(()) => {
                st.agent_forwarding = next;
                push_workspace(ui, st);
                let msg = if next {
                    "SSH Agent 转发已开启（对新建连接生效）"
                } else {
                    "SSH Agent 转发已关闭（对新建连接生效）"
                };
                notify(ui, &st.toast_gen, msg);
            }
            Err(e) => notify(ui, &st.toast_gen, format!("切换 SSH Agent 转发失败：{e}")),
        }
    });
    on!(ui, inner, on_refresh_host_targets, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].protocol != Protocol::Ssh || st.sessions[idx].phase != Phase::Ready {
            notify(
                ui,
                &st.toast_gen,
                "仅已连接的 SSH 会话支持自动发现容器与隐藏 Shell",
            );
            return;
        }
        if request_host_targets(st, idx, true) {
            push_workspace(ui, st);
        }
    });
    on!(ui, inner, on_container_activated, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(container) = st.sessions[idx]
            .host_targets
            .as_ref()
            .and_then(|t| t.containers.get(index.max(0) as usize))
            .cloned()
        else {
            return;
        };
        match container.enter_command() {
            Ok(command) => {
                let title = format!("{} [{}]", container.name, container.kind.tag());
                let name = container.name.clone();
                if open_container_window(ui, st, title, command, container.clone()) {
                    notify(
                        ui,
                        &st.toast_gen,
                        format!("已在新窗口打开容器终端：{name}"),
                    );
                }
            }
            Err(e) => notify(ui, &st.toast_gen, e),
        }
    });
    on!(ui, inner, on_container_query_edited, |ui, st, text: SharedString| {
        let Some(idx) = st.active_index() else {
            return;
        };
        st.sessions[idx].container_query = text.to_string();
        push_host_targets_ui(ui, st);
    });
    on!(ui, inner, on_container_start, |ui, st, index: i32| {
        start_container_action(ui, st, index, jsh_app_service::HostContainerAction::Start);
    });
    on!(ui, inner, on_container_stop, |ui, st, index: i32| {
        start_container_action(ui, st, index, jsh_app_service::HostContainerAction::Stop);
    });
    on!(ui, inner, on_container_restart, |ui, st, index: i32| {
        start_container_action(ui, st, index, jsh_app_service::HostContainerAction::Restart);
    });
    on!(ui, inner, on_hidden_shell_activated, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(shell) = st.sessions[idx]
            .host_targets
            .as_ref()
            .and_then(|t| t.shells.get(index.max(0) as usize))
            .cloned()
        else {
            return;
        };
        match shell.attach_command() {
            Ok(command) => {
                let title = format!("{} [{}]", shell.name, shell.mux.label());
                let name = shell.name.clone();
                let mux = shell.mux.label();
                if open_target_session(ui, st, title, command) {
                    notify(
                        ui,
                        &st.toast_gen,
                        format!("正在新标签页中附加 {mux} 会话：{name}"),
                    );
                }
            }
            Err(e) => notify(ui, &st.toast_gen, e),
        }
    });
    on!(ui, inner, on_ws_toggle_recording, |ui, st| {
        toggle_session_recording(ui, st);
    });
    on!(
        ui,
        inner,
        on_ws_pick_term_theme,
        |ui, st, id: SharedString| {
            let id = id.to_string();
            if id != AUTO_TERM_THEME_ID && !TERM_THEMES.iter().any(|t| t.id == id) {
                return;
            }
            let mut draft = st.settings_draft.clone();
            draft.term_theme = id.clone();
            let latest = st.backend.service().get_settings();
            let updated = backend::apply_settings_to_app(&latest, &draft);
            match st.backend.service().save_settings(updated.clone()) {
                Ok(()) => {
                    st.app_settings = updated;
                    st.settings_saved.term_theme = id.clone();
                    st.settings_draft.term_theme = id;
                    publish_settings_broadcast(st);
                    let saved = st.settings_saved.clone();
                    apply_theme(ui, &saved);
                    terminal::apply_settings(st, &saved);
                    if let Some(err) = persist_prefs_now(st) {
                        notify(ui, &st.toast_gen, format!("保存终端配色失败：{err}"));
                    }
                    push_workspace(ui, st);
                    if st.settings_open {
                        push_settings(ui, st);
                    }
                    let light = get_background(&st.settings_saved.background).light;
                    notify(
                        ui,
                        &st.toast_gen,
                        format!(
                            "终端配色已切换：{}",
                            resolve_term_theme(&st.settings_saved.term_theme, light).name
                        ),
                    );
                }
                Err(e) => notify(ui, &st.toast_gen, format!("保存终端配色失败：{e}")),
            }
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_edited,
        |ui, st, text: SharedString| {
            let text = text.to_string();
            if let Some(ed) = st.file_editor.as_mut() {
                if ed.loading || ed.binary {
                    return;
                }
                if ed.content == text {
                    return;
                }
                ed.content = text.clone();
                ed.render_content = render_editor_content(&ed.content);
                ed.highlight_content = render_code_numbered(&ed.content);
                if ed.find_open {
                    refresh_editor_find(ed);
                }
                let dirty = ed.content != ed.saved_content;
                let lines = line_count(&ed.content);
                // `fe-content` is two-way bound to the editor dialog's `content`
                // which is two-way bound to the TextInput; do not write it back
                // from the edited callback (that can reset caret/selection and
                // drop characters while typing).
                ui.set_fe_dirty(dirty);
                ui.set_fe_gutter(gutter_for(&ed.content).into());
                ui.set_fe_lines(lines as i32);
                ui.set_fe_find_result(ed.find_result.clone().into());
                let size_label = format!("{} · {} 行", format_size(ed.size), lines);
                ui.set_fe_size_label(size_label.into());
            }
        }
    );
    on!(ui, inner, on_file_editor_save, |ui, st| {
        request_save_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_close, |ui, st| {
        request_close_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_view_mode, |ui, st, mode: i32| {
        if let Some(ed) = st.file_editor.as_mut() {
            if ed.kind == "text" || ed.kind == "svg" {
                ed.view_mode = mode.clamp(0, 2);
                if ed.kind == "text" {
                    // Refresh preview/highlight projections from current content.
                    ed.render_content = if ed.lang == "md" {
                        render_markdown_preview(&ed.content)
                    } else if ed.csv_preview {
                        render_csv_table(&ed.content, if ed.lang == "tsv" { '\t' } else { ',' })
                    } else {
                        render_editor_content(&ed.content)
                    };
                    ed.highlight_content = render_code_numbered(&ed.content);
                    if ed.lang == "svg" {
                        ed.preview_image = svg_preview_image(&ed.content);
                        ed.svg_preview = ed.preview_image.is_some();
                    }
                    if ed.find_open {
                        refresh_editor_find(ed);
                    }
                }
            }
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_beautify, |ui, st| {
        let mut result: Result<(String, String), String> = Err("没有可编辑的文件".into());
        if let Some(ed) = st.file_editor.as_mut() {
            if ed.kind != "text" || !ed.editable {
                result = Err("当前文件不可编辑（只读/二进制）".into());
            } else {
                let lang = ed.lang.clone();
                match beautify_code(&ed.content, &lang) {
                    Ok(formatted) => {
                        ed.content = formatted;
                        ed.render_content = if lang == "md" {
                            render_markdown_preview(&ed.content)
                        } else if ed.csv_preview {
                            render_csv_table(
                                &ed.content,
                                if lang == "tsv" { '\t' } else { ',' },
                            )
                        } else {
                            render_editor_content(&ed.content)
                        };
                        ed.highlight_content = render_code_numbered(&ed.content);
                        if lang == "svg" {
                            ed.preview_image = svg_preview_image(&ed.content);
                            ed.svg_preview = ed.preview_image.is_some();
                        }
                        if ed.find_open {
                            refresh_editor_find(ed);
                        }
                        result = Ok((
                            format!("已按 {} 美化格式", editor_lang_label(&lang)),
                            editor_lang_label(&lang).to_string(),
                        ));
                    }
                    Err(e) => result = Err(format!("格式化失败：{e}")),
                }
            }
        }
        match result {
            Ok((msg, _)) => notify(ui, &st.toast_gen, msg),
            Err(e) => notify(ui, &st.toast_gen, e),
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_compress, |ui, st| {
        let mut result: Result<(), String> = Err("当前文件不可编辑".into());
        if let Some(ed) = st.file_editor.as_mut() {
            if ed.kind != "text" || !ed.editable {
                result = Err("当前文件不可编辑（只读/二进制）".into());
            } else {
                match parse_json_lenient(&ed.content) {
                    Some(v) => match serde_json::to_string(&v) {
                        Ok(compact) => {
                            ed.content = compact;
                            ed.render_content = render_editor_content(&ed.content);
                            ed.highlight_content = render_code_numbered(&ed.content);
                            if ed.find_open {
                                refresh_editor_find(ed);
                            }
                            result = Ok(());
                        }
                        Err(e) => result = Err(format!("JSON 压缩失败：{e}")),
                    },
                    None => result = Err("当前文件不是有效的 JSON/JSONC，无法压缩".into()),
                }
            }
        }
        if let Err(e) = result {
            notify(ui, &st.toast_gen, e);
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_toggle_find, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.find_open = !ed.find_open;
            if !ed.find_open {
                ed.find_result.clear();
            } else {
                refresh_editor_find(ed);
            }
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_find_changed,
        |ui, st, text: SharedString| {
            if let Some(ed) = st.file_editor.as_mut() {
                ed.find_text = text.to_string();
                ed.find_index = 0;
                refresh_editor_find(ed);
            }
            push_file_editor(ui, st);
        }
    );
    on!(ui, inner, on_file_editor_find_next, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            if !ed.find_matches.is_empty() {
                ed.find_index = (ed.find_index + 1) % ed.find_matches.len();
            }
            refresh_editor_find(ed);
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_find_prev, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            if !ed.find_matches.is_empty() {
                ed.find_index = (ed.find_index + ed.find_matches.len() - 1) % ed.find_matches.len();
            }
            refresh_editor_find(ed);
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_archive_enter,
        |ui, st, path: SharedString| {
            let path = path.to_string();
            let mut open_nested = false;
            let mut changed = false;
            if let Some(ed) = st.file_editor.as_mut() {
                if ed.kind == "archive" {
                    let norm = path.trim_matches('/').to_string();
                    if let Some(entry) = ed
                        .archive_entries
                        .iter()
                        .find(|e| e.path.trim_matches('/') == norm)
                        .cloned()
                    {
                        if entry.is_dir {
                            ed.archive_dir = norm;
                            ed.error = None;
                            changed = true;
                        } else {
                            ed.archive_dir.clear();
                            ed.nested_path.push(entry.path);
                            open_nested = true;
                        }
                    } else if !norm.is_empty() {
                        // 合成的虚拟目录节点（压缩包无显式目录项但存在该前缀下的子条目）。
                        let sub_prefix = format!("{norm}/");
                        if ed
                            .archive_entries
                            .iter()
                            .any(|e| e.path.trim_matches('/').starts_with(&sub_prefix))
                        {
                            ed.archive_dir = norm;
                            ed.error = None;
                            changed = true;
                        }
                    }
                }
            }
            if open_nested {
                reinspect_file_editor(ui, st);
            } else if changed {
                push_file_editor(ui, st);
            }
        }
    );
    on!(ui, inner, on_file_editor_copy_all, |ui, st| {
        let text = ui.get_fe_content().to_string();
        if text.is_empty() {
            notify(ui, &st.toast_gen, "没有可复制的文件内容");
            return;
        }
        match copy_to_clipboard(&text) {
            Ok(()) => notify(ui, &st.toast_gen, "已复制文件全文"),
            Err(e) => notify(ui, &st.toast_gen, format!("复制文件全文失败：{e}")),
        }
    });
    on!(ui, inner, on_file_editor_copy_path, |ui, st| {
        let path = ui.get_fe_title().to_string();
        if path.is_empty() {
            return;
        }
        match copy_to_clipboard(&path) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制文件地址：{path}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制文件地址失败：{e}")),
        }
    });
    on!(ui, inner, on_file_editor_archive_up, |ui, st| {
        let mut reopen = false;
        if let Some(ed) = st.file_editor.as_mut() {
            if !ed.archive_dir.is_empty() {
                let trimmed = ed.archive_dir.trim_matches('/');
                ed.archive_dir = match trimmed.rfind('/') {
                    Some(pos) => trimmed[..pos].to_string(),
                    None => String::new(),
                };
                ed.error = None;
                push_file_editor(ui, st);
            } else if !ed.nested_path.is_empty() {
                ed.nested_path.pop();
                ed.archive_dir.clear();
                ed.error = None;
                reopen = true;
            }
        }
        if reopen {
            reinspect_file_editor(ui, st);
        }
    });
    on!(ui, inner, on_file_editor_json_toggle, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.json_tree = !ed.json_tree;
            if ed.json_tree && ed.json_expanded.is_empty() {
                if let Some(v) = parse_json_lenient(&ed.content) {
                    json_collect_default_expanded(&v, "$", 0, &mut ed.json_expanded);
                }
            }
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_json_expand_all, |ui, st| {
        let mut paths = HashSet::new();
        if let Some(ed) = st.file_editor.as_ref() {
            if let Some(v) = parse_json_lenient(&ed.content) {
                json_collect_paths(&v, "$", &mut paths);
            }
        }
        if let Some(ed) = st.file_editor.as_mut() {
            ed.json_expanded = paths;
            ed.json_tree = true;
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_json_collapse_all, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.json_expanded.clear();
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_json_row_toggle,
        |ui, st, path: SharedString| {
            let path = path.to_string();
            if let Some(ed) = st.file_editor.as_mut() {
                if !ed.json_expanded.remove(&path) {
                    ed.json_expanded.insert(path);
                }
            }
            push_file_editor(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_json_query_edited,
        |ui, st, text: SharedString| {
            if let Some(ed) = st.file_editor.as_mut() {
                ed.json_query = text.to_string();
            }
            push_file_editor(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_json_copy_value,
        |ui, st, path: SharedString| {
            let path = path.to_string();
            let text = st
                .file_editor
                .as_ref()
                .and_then(|ed| parse_json_lenient(&ed.content))
                .and_then(|v| {
                    json_value_at(&v, &path).map(|x| match x {
                        serde_json::Value::String(t) => t.clone(),
                        other => other.to_string(),
                    })
                });
            match text {
                Some(t) => {
                    st.last_json_copy = Some(t.clone());
                    match copy_to_clipboard(&t) {
                        Ok(()) => notify(ui, &st.toast_gen, format!("已复制 JSON 值：{t}")),
                        Err(e) => notify(ui, &st.toast_gen, format!("复制 JSON 值失败：{e}")),
                    }
                }
                None => notify(ui, &st.toast_gen, "该节点没有可复制的值"),
            }
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_json_copy_node,
        |ui, st, path: SharedString| {
            let path = path.to_string();
            let text = st
                .file_editor
                .as_ref()
                .and_then(|ed| parse_json_lenient(&ed.content))
                .and_then(|v| json_value_at(&v, &path).cloned())
                .and_then(|v| serde_json::to_string_pretty(&v).ok());
            match text {
                Some(t) => {
                    st.last_json_copy = Some(t.clone());
                    match copy_to_clipboard(&t) {
                        Ok(()) => notify(ui, &st.toast_gen, "已复制 JSON 节点"),
                        Err(e) => notify(ui, &st.toast_gen, format!("复制 JSON 节点失败：{e}")),
                    }
                }
                None => notify(ui, &st.toast_gen, "该节点没有可复制的内容"),
            }
        }
    );
    on!(ui, inner, on_file_editor_image_zoom_in, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_zoom = (ed.image_zoom * 1.25).clamp(0.1, 16.0);
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_image_zoom_out, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_zoom = (ed.image_zoom / 1.25).clamp(0.1, 16.0);
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_image_wheel,
        |ui, st, delta: f32| {
            if let Some(ed) = st.file_editor.as_mut() {
                let factor = if delta > 0.0 { 1.0 / 1.15 } else { 1.15 };
                ed.image_zoom = (ed.image_zoom * factor).clamp(0.1, 16.0);
            }
            push_file_editor(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_image_pan_by,
        |ui, st, dx: f32, dy: f32| {
            if let Some(ed) = st.file_editor.as_mut() {
                ed.image_pan.0 = (ed.image_pan.0 + dx).clamp(-4000.0, 4000.0);
                ed.image_pan.1 = (ed.image_pan.1 + dy).clamp(-4000.0, 4000.0);
            }
            push_file_editor(ui, st);
        }
    );
    on!(ui, inner, on_file_editor_image_reset, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_zoom = 1.0;
            ed.image_rotation = 0;
            ed.image_one_to_one = false;
            ed.image_bg = 0;
            ed.image_pan = (0.0, 0.0);
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_image_rotate, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_rotation = (ed.image_rotation + 90) % 360;
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_image_cycle_bg, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_bg = (ed.image_bg + 1) % 3;
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_image_one_to_one, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_one_to_one = !ed.image_one_to_one;
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_archive_query_edited,
        |ui, st, text: SharedString| {
            if let Some(ed) = st.file_editor.as_mut() {
                ed.archive_query = text.to_string();
            }
            push_file_editor(ui, st);
        }
    );

    on!(ui, inner, on_open_workspace_settings, |ui, st| {
        open_settings(ui, st, 0);
    });
    on!(ui, inner, on_open_ai_settings, |ui, st| {
        open_settings(ui, st, 4);
    });

    // ── real terminal view / search ───────────────────────────────────────
    on!(
        ui,
        inner,
        on_term_pointer,
        |ui, st, x: f32, y: f32, event: slint::language::PointerEvent| {
            terminal::on_pointer(ui, st, x, y, &event);
        }
    );
    on!(ui, inner, on_term_motion, |ui, st, x: f32, y: f32| {
        terminal::on_motion(ui, st, x, y);
    });
    on!(
        ui,
        inner,
        on_term_wheel,
        |ui, st, x: f32, y: f32, delta: f32, modifiers: slint::language::KeyboardModifiers| {
            terminal::on_wheel(ui, st, x, y, delta, &modifiers);
        }
    );
    on!(ui, inner, on_term_scroll_to, |ui, st, fraction: f32| {
        terminal::on_scroll_to(ui, st, fraction);
    });
    on!(ui, inner, on_term_focus_changed, |ui, st, focused: bool| {
        terminal::on_focus_changed(ui, st, focused);
    });
    on!(
        ui,
        inner,
        on_term_geometry,
        |ui, st, width: f32, height: f32, x: f32, y: f32| {
            terminal::on_geometry(ui, st, width, height, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_term_search_changed,
        |ui, st, text: SharedString| {
            terminal::search_changed(ui, st, text.to_string());
        }
    );
    on!(ui, inner, on_term_search_next, |ui, st| {
        terminal::search_next(ui, st);
    });
    on!(ui, inner, on_term_search_prev, |ui, st| {
        terminal::search_prev(ui, st);
    });
    on!(ui, inner, on_term_search_close, |ui, st| {
        terminal::close_search(ui, st);
    });
    on!(ui, inner, on_term_search_open_request, |ui, st| {
        terminal::open_search(ui, st);
    });

    // ── native graphics surface callbacks ────────────────────────────────
    on!(
        ui,
        inner,
        on_gfx_pointer,
        |ui, st, x: f32, y: f32, kind: i32, button: i32| {
            let _ = ui;
            crate::graphics::on_pointer(st, x, y, kind, button);
        }
    );
    on!(ui, inner, on_gfx_motion, |ui, st, x: f32, y: f32| {
        let _ = ui;
        crate::graphics::on_motion(st, x, y);
    });
    on!(
        ui,
        inner,
        on_gfx_wheel,
        |ui, st, x: f32, y: f32, delta_y: f32| {
            let _ = ui;
            crate::graphics::on_wheel(st, x, y, delta_y);
        }
    );
    on!(ui, inner, on_gfx_pointer_leave, |ui, st| {
        st.file_panel_focused = false;
        let _ = ui;
        crate::graphics::on_pointer_leave(st);
    });
    on!(
        ui,
        inner,
        on_gfx_key,
        |ui,
         st,
         text: SharedString,
         ctrl: bool,
         shift: bool,
         alt: bool,
         meta: bool,
         pressed: bool,
         repeat: bool| {
            let _ = ui;
            crate::graphics::on_key(st, &text, ctrl, shift, alt, meta, pressed, repeat);
        }
    );
    on!(ui, inner, on_gfx_focus_changed, |ui, st, focused: bool| {
        let _ = ui;
        crate::graphics::on_focus_changed(st, focused);
    });
    on!(
        ui,
        inner,
        on_gfx_geometry,
        |ui, st, width: f32, height: f32, x: f32, y: f32| {
            crate::graphics::on_geometry(ui, st, width, height, x, y);
        }
    );
    on!(ui, inner, on_gfx_sync_clipboard, |ui, st| {
        let msg = crate::graphics::sync_local_clipboard(ui, st);
        notify(ui, &st.toast_gen, msg);
    });
    {
        let ui_w = ui.as_weak();
        let inner_c = inner.clone();
        ui.on_gfx_drag_out_files(move || {
            let Some(ui) = ui_w.upgrade() else {
                return;
            };
            // 点击「拖出文件」按钮时直接将已接收的远端文件写入本机剪贴板（并登记防回声），
            // 不再在单击释放后触发 SHDoDragDrop 导致文件立即落回本窗口引发 RDP 粘贴死循环。
            let mut st = inner_c.borrow_mut();
            let msg = crate::graphics::copy_remote_files_to_clipboard(&ui, &mut st);
            notify(&ui, &st.toast_gen, msg);
        });
    }

    // ── settings ──────────────────────────────────────────────────────────
    on!(ui, inner, on_settings_close, |ui, st| {
        close_settings(ui, st, false);
    });
    on!(ui, inner, on_settings_cancel, |ui, st| {
        close_settings(ui, st, false);
    });
    fn commit_settings(ui: &AppWindow, st: &mut Inner, close_after: bool) {
        if st.extra_ui.mcp_editor.is_some() {
            if let Err(e) = commit_mcp_editor(st) {
                st.extra_ui.mcp_editor_error = e.clone();
                push_extra_ui(ui, st);
                notify(ui, &st.toast_gen, format!("保存设置失败：{e}"));
                return;
            }
        }
        // Re-read the latest AppSettings so non-UI fields changed by other
        // service paths are preserved while UI fields are overlaid.
        let latest = st.backend.service().get_settings();
        let updated = backend::apply_settings_to_app(&latest, &st.settings_draft);
        let vault_locked = st.vault.mode == "vault" && !st.vault.unlocked;
        let key_input_empty = st.ai_draft.key_input.trim().is_empty();
        let key_unchanged = key_input_empty && !st.ai_draft.key_clear;
        let prev_ai_has_key = st.ai_saved.has_key || st.ai_draft.has_key;
        let prev_ai_snapshot = st.app_settings.ai.clone();
        let mut updated = match backend::apply_ai_form_to_app(&updated, &st.ai_draft) {
            Ok(u) => u,
            Err(e) => {
                notify(ui, &st.toast_gen, format!("保存设置失败：{e}"));
                return;
            }
        };
        if vault_locked && key_unchanged {
            // 锁定期间未改动 Key：保留先前已保存的密钥/占位，避免把空值保存成清除密钥。
            backend::preserve_ai_secret_keys(&mut updated.ai, &latest.ai);
            backend::preserve_ai_secret_keys(&mut updated.ai, &prev_ai_snapshot);
        }
        let updated = match backend::apply_extra_form_to_app(
            &updated,
            &st.extra_draft,
            st.backend.data_dir(),
        ) {
            Ok(u) => u,
            Err(e) => {
                set_extra_validation_error(st, &e);
                push_extra_ui(ui, st);
                notify(ui, &st.toast_gen, format!("保存设置失败：{e}"));
                return;
            }
        };
        match st.backend.service().save_settings(updated.clone()) {
            Ok(()) => {
                st.app_settings = updated.clone();
                let mut new_ai_saved = backend::AiFormState::from_ai(&updated.ai);
                if vault_locked && key_unchanged && prev_ai_has_key && !new_ai_saved.has_key {
                    new_ai_saved.has_key = true;
                }
                st.ai_saved = new_ai_saved;
                st.ai_draft = st.ai_saved.clone();
                st.extra_saved = backend::ExtraFormState::from_app(&updated);
                st.extra_draft = st.extra_saved.clone();
                st.ai_test_busy = false;
                st.ai_test_status.clear();
                st.extra_ui.mcp_error.clear();
                st.extra_ui.http_error.clear();
                st.extra_ui.gfx_error.clear();
                // 保存后服务端会差量断开已移除/禁用的 MCP 服务器；同步刷新状态。
                let live_ids: HashSet<String> = updated
                    .mcp_servers
                    .iter()
                    .map(|s| s.id.clone())
                    .collect();
                st.extra_ui.mcp_status.retain(|id, _| live_ids.contains(id));
                st.extra_ui.mcp_tools.retain(|id, _| live_ids.contains(id));
                st.extra_ui.mcp_tools_expanded.retain(|id| live_ids.contains(id));
                st.backend.spawn_mcp_status();
                if close_after {
                    close_settings(ui, st, true);
                } else {
                    st.settings_saved = st.settings_draft.clone();
                    apply_theme(ui, &st.settings_saved);
                    let saved = st.settings_saved.clone();
                    terminal::apply_settings(st, &saved);
                    push_settings(ui, st);
                    push_workspace(ui, st);
                    push_home(ui, st);
                }
                publish_settings_broadcast(st);
                let tg = st.toast_gen.clone();
                notify(ui, &tg, if close_after { "设置已保存" } else { "设置已应用" });
            }
            Err(e) => {
                // 锁定期间的清空/改写密钥等操作由服务端拒绝，错误直接提示且不改动 UI 状态。
                notify(ui, &st.toast_gen, format!("保存设置失败：{e}"));
            }
        }
    }
    on!(ui, inner, on_settings_save, |ui, st| {
        commit_settings(ui, st, true);
    });
    on!(ui, inner, on_settings_apply, |ui, st| {
        commit_settings(ui, st, false);
    });
    on!(ui, inner, on_settings_resized, |ui, st, w: f32, h: f32| {
        let clamped = clamp_dialog_size(
            DialogSize {
                w: w as f64,
                h: h as f64,
            },
            None,
        );
        st.dialog_w = clamped.w as f32;
        st.dialog_h = clamped.h as f32;
        st.prefs.mark_scalar_explicit(ScalarField::SettingsDialogSize);
        st.prefs.settings_dialog_size = clamped;
        if let Some(e) = persist_prefs_now(st) {
            notify(ui, &st.toast_gen, format!("保存设置窗口尺寸失败：{e}"));
        }
    });
    on!(ui, inner, on_settings_page_selected, |ui, st, page: i32| {
        st.settings_page = page.clamp(0, 10);
        ui.set_settings_page(st.settings_page);
    });
    on!(
        ui,
        inner,
        on_settings_search_edited,
        |ui, _st, text: SharedString| {
            ui.set_settings_search_text(text.clone());
            apply_settings_search(ui, text.as_str());
        }
    );
    on!(ui, inner, on_settings_search_cleared, |ui, _st| {
        ui.set_settings_search_text("".into());
        apply_settings_search(ui, "");
    });
    on!(ui, inner, on_settings_pick_combo, |ui, st, index: i32| {
        if let Some(combo) = QUICK_COMBOS.get(index.max(0) as usize) {
            st.settings_draft.background = combo.bg.to_string();
            st.settings_draft.accent = combo.accent.to_string();
            st.settings_draft.term_theme = combo.term.to_string();
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    });
    on!(
        ui,
        inner,
        on_settings_pick_bg,
        |ui, st, id: SharedString| {
            let new_bg = get_background(&id);
            let old_light = get_background(&st.settings_draft.background).light;
            st.settings_draft.background = new_bg.id.to_string();
            if new_bg.light != old_light {
                st.settings_draft.accent = new_bg.accent.to_string();
                if st.settings_draft.term_theme != AUTO_TERM_THEME_ID {
                    st.settings_draft.term_theme =
                        suggested_term_theme(new_bg.id, new_bg.light).to_string();
                }
            }
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_pick_accent,
        |ui, st, id: SharedString| {
            let light = get_background(&st.settings_draft.background).light;
            let acc = get_accent(&id);
            if acc.light == light {
                st.settings_draft.accent = acc.id.to_string();
            }
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_bg_filter,
        |ui, st, filter: i32| {
            st.bg_filter = filter.clamp(0, 2);
            push_settings(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_pick_term,
        |ui, st, id: SharedString| {
            let id = id.to_string();
            if id == AUTO_TERM_THEME_ID || TERM_THEMES.iter().any(|t| t.id == id) {
                st.settings_draft.term_theme = id;
                preview_settings(ui, st);
                push_workspace(ui, st);
            }
        }
    );
    on!(
        ui,
        inner,
        on_term_query_edited,
        |ui, st, text: SharedString| {
            st.term_theme_query = text.to_string();
            push_settings(ui, st);
        }
    );
    on!(ui, inner, on_term_filter_picked, |ui, st, filter: i32| {
        st.term_theme_filter = filter.clamp(0, 2);
        push_settings(ui, st);
    });
    on!(ui, inner, on_settings_set_ui_scale, |ui, st, value: i32| {
        st.settings_draft.ui_scale = clamp_ui_scale(value.max(0) as u32);
        preview_settings(ui, st);
        push_workspace(ui, st);
    });
    on!(ui, inner, on_settings_set_ui_font, |ui, st, value: i32| {
        st.settings_draft.ui_font = clamp_ui_font(value.max(0) as u32);
        preview_settings(ui, st);
        push_workspace(ui, st);
    });
    on!(
        ui,
        inner,
        on_settings_set_density,
        |ui, st, compact: bool| {
            st.settings_draft.compact = compact;
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_window_opacity,
        |ui, st, value: i32| {
            st.settings_draft.window_opacity = clamp_window_opacity(value.max(0) as u32);
            preview_settings(ui, st);
        }
    );
    on!(ui, inner, on_settings_reset_defaults, |ui, st| {
        let def = Settings::default();
        let term_font = std::mem::take(&mut st.settings_draft.term_font);
        let term_font_size = st.settings_draft.term_font_size;
        let term_line_height = st.settings_draft.term_line_height;
        let term_cursor = st.settings_draft.term_cursor.clone();
        let term_scrollback = st.settings_draft.term_scrollback;
        let confirm_multiline = st.settings_draft.confirm_multiline_paste;
        st.settings_draft = Settings {
            term_font,
            term_font_size,
            term_line_height,
            term_cursor,
            term_scrollback,
            confirm_multiline_paste: confirm_multiline,
            ..def
        };
        preview_settings(ui, st);
        push_workspace(ui, st);
    });
    on!(
        ui,
        inner,
        on_settings_step_font_size,
        |ui, st, delta: i32| {
            let next = st.settings_draft.term_font_size as i32 + delta;
            st.settings_draft.term_font_size = clamp_term_font_size(next.max(0) as u32);
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_step_line_height,
        |ui, st, delta: i32| {
            let next = st.settings_draft.term_line_height as i32 + delta;
            st.settings_draft.term_line_height = clamp_term_line_height(next.max(0) as u32);
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_term_cursor,
        |ui, st, cursor: SharedString| {
            let c = cursor.to_string();
            if matches!(c.as_str(), "block" | "bar" | "underline") {
                st.settings_draft.term_cursor = c;
                preview_settings(ui, st);
                push_workspace(ui, st);
            }
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_term_scrollback,
        |ui, st, text: SharedString| {
            st.scrollback_text = text.to_string();
            if let Ok(value) = st.scrollback_text.trim().parse::<u32>() {
                st.settings_draft.term_scrollback = clamp_scrollback(value);
                let draft = st.settings_draft.clone();
                terminal::apply_settings(st, &draft);
                terminal::tick(ui, st);
            }
            ui.set_draft(build_draft(st));
            ui.set_settings_dirty(st.is_dirty());
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_term_font,
        |ui, st, text: SharedString| {
            st.settings_draft.term_font = text.to_string();
            if st.settings_draft.term_font.is_empty() {
                ui.set_settings_font_text("".into());
            }
            apply_theme(ui, &st.settings_draft);
            let draft = st.settings_draft.clone();
            terminal::apply_settings(st, &draft);
            ui.set_draft(build_draft(st));
            ui.set_settings_dirty(st.is_dirty());
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_multiline,
        |ui, st, checked: bool| {
            st.settings_draft.confirm_multiline_paste = checked;
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );

    // ── AI 助手设置表单（真实 AppSettings.ai） ───────────────────────────
    on!(
        ui,
        inner,
        on_ai_field_edited,
        |ui, st, field: SharedString, value: SharedString| {
            let v = value.to_string();
            match field.as_str() {
                "base_url" => st.ai_draft.base_url = v,
                "model" => st.ai_draft.model = v,
                "key" => {
                    st.ai_draft.key_input = v;
                    if !st.ai_draft.key_input.is_empty() {
                        st.ai_draft.key_clear = false;
                    }
                }
                "max_tokens" => st.ai_draft.max_tokens = v,
                "system_prompt" => st.ai_draft.system_prompt = v,
                "allowed_hosts" => st.ai_draft.allowed_hosts = v,
                "mcp_tool_names" => st.ai_draft.mcp_tool_names = v,
                "max_rounds" => st.ai_draft.max_rounds = v,
                "max_calls" => st.ai_draft.max_calls = v,
                _ => {}
            }
            push_ai_settings_ui(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_ai_pick,
        |ui, st, kind: SharedString, value: SharedString| {
            let v = value.to_string();
            match kind.as_str() {
                "provider" => {
                    let p = match v.as_str() {
                        "Anthropic" => "Anthropic",
                        "Ollama" => "Ollama",
                        "Echo" => "Echo",
                        _ => "OpenAI",
                    };
                    if st.ai_draft.provider != p {
                        st.ai_draft.provider = p.to_string();
                        st.ai_fetched_models.clear();
                        let (bu, model, max_tokens) = provider_defaults(p);
                        st.ai_draft.base_url = bu.to_string();
                        st.ai_draft.model = model.to_string();
                        st.ai_draft.max_tokens = max_tokens.to_string();
                        if p != "OpenAI" && p != "Anthropic" {
                            st.ai_draft.key_input.clear();
                            st.ai_draft.key_clear = false;
                        }
                    }
                }
                "preset" => {
                    st.ai_draft.prompt_preset = match v.as_str() {
                        "ops" | "security" | "script" | "windows" | "concise" | "" => v,
                        _ => "ops".to_string(),
                    };
                }
                "thinking" => {
                    st.ai_draft.thinking = match v.as_str() {
                        "off" | "low" | "medium" | "high" => v,
                        _ => "off".to_string(),
                    };
                }
                "model" if !v.trim().is_empty() => {
                    st.ai_draft.model = v.trim().to_string();
                }
                _ => {}
            }
            push_ai_settings_ui(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_ai_toggle,
        |ui, st, field: SharedString, value: bool| {
            match field.as_str() {
                "enabled" => st.ai_draft.enabled = value,
                "action_read_terminal" => st.ai_draft.allow_read_terminal = value,
                "action_write_terminal" => st.ai_draft.allow_write_terminal = value,
                "action_list_sessions" => st.ai_draft.allow_list_sessions = value,
                "action_list_profiles" => st.ai_draft.allow_list_profiles = value,
                "action_file_list" => st.ai_draft.allow_file_list = value,
                "action_file_read" => st.ai_draft.allow_file_read = value,
                "require_confirm_write" => st.ai_draft.require_confirm_write = value,
                "auto_tools" => st.ai_draft.auto_tools_enabled = value,
                _ => {}
            }
            push_ai_settings_ui(ui, st);
        }
    );
    on!(ui, inner, on_ai_clear_key, |ui, st| {
        if !st.ai_draft.key_input.is_empty() {
            st.ai_draft.key_input.clear();
            st.ai_draft.key_clear = false;
        } else {
            st.ai_draft.key_clear = !st.ai_draft.key_clear;
        }
        push_ai_settings_ui(ui, st);
    });
    on!(ui, inner, on_ai_test, |ui, st| {
        if st.ai_test_busy {
            return;
        }
        let latest = st.backend.service().get_settings();
        let base = backend::apply_settings_to_app(&latest, &st.settings_draft);
        let settings = match backend::apply_ai_form_to_app(&base, &st.ai_draft) {
            Ok(s) => s,
            Err(e) => {
                st.ai_test_status = format!("配置无效：{e}");
                push_ai_settings_ui(ui, st);
                return;
            }
        };
        st.ai_test_busy = true;
        st.ai_test_status = "测试中…".into();
        let token = st.backend.next_token();
        st.ai_probe_token = token;
        st.backend
            .spawn_ai_probe(token, backend::AiProbeKind::Test, settings);
        push_ai_settings_ui(ui, st);
    });
    on!(ui, inner, on_ai_fetch_models, |ui, st| {
        if st.ai_test_busy {
            return;
        }
        let latest = st.backend.service().get_settings();
        let base = backend::apply_settings_to_app(&latest, &st.settings_draft);
        let settings = match backend::apply_ai_form_to_app(&base, &st.ai_draft) {
            Ok(s) => s,
            Err(e) => {
                st.ai_test_status = format!("配置无效：{e}");
                push_ai_settings_ui(ui, st);
                return;
            }
        };
        st.ai_test_busy = true;
        st.ai_test_status = "获取模型列表…".into();
        st.ai_fetched_models.clear();
        let token = st.backend.next_token();
        st.ai_probe_token = token;
        st.backend
            .spawn_ai_probe(token, backend::AiProbeKind::Models, settings);
        push_ai_settings_ui(ui, st);
    });
    on!(
        ui,
        inner,
        on_settings_extra_edit,
        |ui, st, field: SharedString, value: SharedString| {
            settings_extra_edit(ui, st, field.as_str(), value.as_str());
        }
    );
    on!(
        ui,
        inner,
        on_settings_extra_action,
        |ui, st, action: SharedString, arg: SharedString| {
            settings_extra_action(ui, st, action.as_str(), arg.as_str());
        }
    );

    // ── vault ─────────────────────────────────────────────────────────────
    on!(
        ui,
        inner,
        on_home_search_focus_changed,
        |_ui, st, focused: bool| {
            st.home_search_focused = focused;
        }
    );
    on!(
        ui,
        inner,
        on_file_input_focus_changed,
        |_ui, st, focused: bool| {
            st.file_panel_input_focused = focused;
        }
    );
    on!(ui, inner, on_shortcut_record, |ui, st, id: SharedString| {
        toggle_shortcut_recording(ui, st, id.as_str());
    });
    on!(ui, inner, on_shortcut_reset, |ui, st| {
        reset_custom_shortcuts(ui, st);
    });
    on!(ui, inner, on_shortcut_help_close, |ui, st| {
        close_shortcut_help(ui, st, false);
    });
    on!(ui, inner, on_toast_action, |ui, st| {
        let kind = st.toast_gen.take_action(ui, None);
        st.toast_action_kind = 0;
        if kind >= TOAST_ACTION_UNDO_CLOSE_BASE {
            undo_closed_tab_for(ui, st, kind - TOAST_ACTION_UNDO_CLOSE_BASE);
        } else if kind == TOAST_ACTION_UNDO_CLOSE {
            undo_closed_tab(ui, st);
        }
        let open_dir_range = crate::graphics::TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE
            ..(crate::graphics::TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE
                + crate::graphics::GFX_OPEN_DIR_ACTION_SLOTS);
        if open_dir_range.contains(&kind) {
            let msg = crate::graphics::open_received_files_dir_action(ui, st, kind);
            notify(ui, &st.toast_gen, msg);
        }
    });
    on!(ui, inner, on_toast_dismiss, |ui, st| {
        st.toast_gen.remove(ui, None);
        st.toast_action_kind = 0;
    });
    on!(ui, inner, on_toast_item_action, |ui, st, id: i32| {
        let kind = st.toast_gen.take_action(ui, Some(id.max(0) as u64));
        if kind >= TOAST_ACTION_UNDO_CLOSE_BASE {
            undo_closed_tab_for(ui, st, kind - TOAST_ACTION_UNDO_CLOSE_BASE);
        } else if kind == TOAST_ACTION_UNDO_CLOSE {
            undo_closed_tab(ui, st);
        }
        let open_dir_range = crate::graphics::TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE
            ..(crate::graphics::TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE
                + crate::graphics::GFX_OPEN_DIR_ACTION_SLOTS);
        if open_dir_range.contains(&kind) {
            let msg = crate::graphics::open_received_files_dir_action(ui, st, kind);
            notify(ui, &st.toast_gen, msg);
        }
    });
    on!(ui, inner, on_toast_item_dismiss, |ui, st, id: i32| {
        st.toast_gen.remove(ui, Some(id.max(0) as u64));
    });
    on!(ui, inner, on_activity_toggle, |ui, st| {
        st.activity_open = !st.activity_open;
        ui.set_activity_open(st.activity_open);
    });
    on!(ui, inner, on_activity_close, |ui, st| {
        st.activity_open = false;
        ui.set_activity_open(false);
    });
    on!(ui, inner, on_activity_clear, |ui, st| {
        st.toast_gen.clear_activities(ui);
    });
    on!(ui, inner, on_activity_copy_all, |ui, st| {
        let text = st.toast_gen.activities_text();
        if text.is_empty() {
            return;
        }
        match copy_to_clipboard(&text) {
            Ok(()) => notify(ui, &st.toast_gen, "已复制全部活动记录"),
            Err(e) => notify(ui, &st.toast_gen, format!("复制活动记录失败：{e}")),
        }
    });
    on!(ui, inner, on_activity_copy_item, |ui, st, id: i32| {
        if let Some(text) = st.toast_gen.activity_text_by_id(id.max(0) as u64) {
            match copy_to_clipboard(&text) {
                Ok(()) => notify(ui, &st.toast_gen, "已复制该条活动记录"),
                Err(e) => notify(ui, &st.toast_gen, format!("复制活动记录失败：{e}")),
            }
        }
    });
    on!(
        ui,
        inner,
        on_home_card_context,
        |ui, st, id: i32, x: f32, y: f32| {
            open_home_card_ctx(ui, st, id, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_home_group_context,
        |ui, st, name: SharedString, x: f32, y: f32| {
            open_home_group_ctx(ui, st, name.as_str(), x, y);
        }
    );
    on!(
        ui,
        inner,
        on_home_blank_context,
        |ui, st, x: f32, y: f32| {
            open_home_blank_ctx(ui, st, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_workspace_tab_context,
        |ui, st, id: i32, x: f32, y: f32| {
            open_tab_ctx(ui, st, id, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_workspace_file_context,
        |ui, st, index: i32, x: f32, y: f32| {
            open_file_ctx(ui, st, index, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_workspace_file_blank_context,
        |ui, st, x: f32, y: f32| {
            open_file_blank_ctx(ui, st, x, y);
        }
    );
    on!(ui, inner, on_workspace_selection_copy, |ui, st| {
        copy_terminal_selection(ui, st);
    });
    on!(ui, inner, on_workspace_selection_clear, |ui, st| {
        clear_terminal_selection(ui, st);
    });
    on!(ui, inner, on_workspace_file_panel_focused, |_ui, st| {
        st.file_panel_focused = true;
    });
    on!(ui, inner, on_session_duplicate, |ui, st| {
        duplicate_active_session(ui, st);
    });
    on!(ui, inner, on_session_copy_ip, |ui, st| {
        if let Some(idx) = st.active_index() {
            let ip = st.sessions[idx].host.clone();
            match copy_to_clipboard(&ip) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制 IP 地址：{ip}")),
                Err(e) => notify(ui, &st.toast_gen, format!("复制 IP 地址失败：{e}")),
            }
        }
    });
    on!(ui, inner, on_session_reconnect, |ui, st| {
        reconnect_active_session(ui, st);
    });
    on!(ui, inner, on_sm_close, |ui, st| {
        close_server_mod(ui, st);
    });
    on!(ui, inner, on_sm_refresh, |ui, st| {
        if st.server_mod_open && !st.server_mod_busy {
            request_server_audit(ui, st);
        }
    });
    on!(ui, inner, on_sm_action, |ui, st, action: SharedString| {
        if st.server_mod_open {
            server_mod_action(ui, st, &action);
        }
    });
    on!(ui, inner, on_ws_session_dismiss_error, |ui, st| {
        if let Some(idx) = st.active_index() {
            st.sessions[idx].error_dismissed = true;
        }
        push_workspace(ui, st);
    });
    on!(ui, inner, on_ws_session_edit_connection, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let service_id = st.sessions[idx].service_profile_id.clone();
        if let Some(conn_id) = st
            .model
            .connections
            .iter()
            .find(|c| c.service_id == service_id)
            .map(|c| c.id)
        {
            open_editor_edit(ui, st, conn_id);
        } else {
            notify(ui, &st.toast_gen, "当前会话缺少连接配置，无法编辑");
        }
    });
    on!(ui, inner, on_ctx_close, |ui, st| {
        close_ctx_menu(ui, st);
    });
    on!(
        ui,
        inner,
        on_ctx_pick,
        |ui, st, id: SharedString, index: i32| {
            ctx_pick(ui, st, id.to_string(), index);
        }
    );
    on!(ui, inner, on_ctx_hover, |ui, st, index: i32| {
        ctx_hover(ui, st, index);
    });
    on!(ui, inner, on_vault_init, |ui, st| {
        if st.vault_busy {
            return;
        }
        let pass = ui.get_vault_pass().to_string();
        if pass.chars().count() < 8 {
            notify(ui, &st.toast_gen, "主口令至少需要 8 个字符");
            return;
        }
        st.vault_busy = true;
        ui.set_vault_busy(true);
        let token = st.backend.next_token();
        st.vault_token = token;
        st.backend.spawn_vault_op(token, VaultOp::Initialize, pass);
    });
    on!(ui, inner, on_vault_unlock, |ui, st| {
        if st.vault_busy {
            return;
        }
        let pass = ui.get_vault_pass().to_string();
        if pass.is_empty() {
            notify(ui, &st.toast_gen, "请输入主口令");
            return;
        }
        st.vault_busy = true;
        ui.set_vault_busy(true);
        let token = st.backend.next_token();
        st.vault_token = token;
        st.backend.spawn_vault_op(token, VaultOp::Unlock, pass);
    });
    on!(ui, inner, on_vault_lock, |ui, st| {
        if st.vault_busy {
            return;
        }
        st.vault_busy = true;
        ui.set_vault_busy(true);
        let token = st.backend.next_token();
        st.vault_token = token;
        st.backend
            .spawn_vault_op(token, VaultOp::Lock, String::new());
    });
    on!(ui, inner, on_vault_reset, |ui, st, delete_profiles: bool| {
        if st.vault_busy {
            return;
        }
        st.vault_busy = true;
        ui.set_vault_busy(true);
        let token = st.backend.next_token();
        st.vault_token = token;
        st.backend.spawn_vault_op(
            token,
            VaultOp::Reset { delete_profiles },
            String::new(),
        );
    });
    // 首次启动强制设置主口令：校验规则与原版 VaultSetupDialog 一致
    on!(ui, inner, on_vault_setup_submit, |ui, st| {
        if st.vault_busy {
            return;
        }
        let pass = ui.get_vault_setup_pass().to_string();
        let confirm = ui.get_vault_setup_confirm().to_string();
        let ack = ui.get_vault_setup_ack();
        let invalid = if pass.chars().count() < 8 {
            Some("主口令至少需要 8 个字符")
        } else if pass != confirm {
            Some("两次输入的主口令不一致")
        } else if !ack {
            Some("请先确认已了解主口令丢失无法恢复")
        } else {
            None
        };
        if let Some(msg) = invalid {
            ui.set_vault_setup_error(msg.into());
            notify(ui, &st.toast_gen, msg);
            return;
        }
        ui.set_vault_setup_error("".into());
        st.vault_busy = true;
        ui.set_vault_busy(true);
        let token = st.backend.next_token();
        st.vault_token = token;
        st.backend.spawn_vault_op(token, VaultOp::Initialize, pass);
    });

    // ── connection editor ─────────────────────────────────────────────────
    on!(ui, inner, on_editor_close, |ui, st| {
        close_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_editor_pick_protocol,
        |ui, st, proto: SharedString| {
            invalidate_editor_test(ui, st);
            if let Some(p) = Protocol::from_form(&proto) {
                ui.set_ed_protocol(p.as_str().into());
                ui.set_ed_port(
                    p.default_port()
                        .map(|v| v.to_string())
                        .unwrap_or_default()
                        .into(),
                );
                if p == Protocol::Local && ui.get_ed_host().trim().is_empty() {
                    ui.set_ed_host("127.0.0.1".into());
                }
                if p == Protocol::Serial {
                    refresh_editor_serial_ports(ui, st);
                } else {
                    ui.set_ed_serial_ports(model(Vec::<SharedString>::new()));
                }
                // 切换协议：重置认证方式（SSH 默认自动，其余默认密码）并清空已填密码。
                ui.set_ed_auth(
                    if p == Protocol::Ssh {
                        "auto"
                    } else {
                        "password"
                    }
                    .into(),
                );
                ui.set_ed_password("".into());
                if p != Protocol::Ssh {
                    ui.set_ed_proxy_kind("".into());
                    ui.set_ed_auth_note("".into());
                }
                ui.set_ed_error("".into());
            }
        }
    );
    on!(
        ui,
        inner,
        on_editor_pick_auth,
        |ui, st, auth: SharedString| {
            invalidate_editor_test(ui, st);
            let p = editor_protocol(ui);
            let a = auth.to_string();
            let normalized = match a.as_str() {
                "auto" if p == Protocol::Ssh => "auto",
                "publickey" if p == Protocol::Ssh => "publickey",
                "agent" if p == Protocol::Ssh => "agent",
                "nthash" if matches!(p, Protocol::Rdp | Protocol::Smb) => "nthash",
                _ => "password",
            };
            ui.set_ed_auth(normalized.into());
            ui.set_ed_error("".into());
            if normalized == "agent" && p == Protocol::Ssh && !st.editor_agent_loading {
                request_editor_agent_identities(ui, st);
            }
        }
    );
    on!(
        ui,
        inner,
        on_editor_save,
        |ui,
         st,
         _name: SharedString,
         _protocol: SharedString,
         _host: SharedString,
         _port: SharedString,
         _user: SharedString,
         _auth: SharedString,
         _group: SharedString,
         _fav: bool| {
            perform_editor_save(ui, st);
        }
    );
    on!(ui, inner, on_editor_test_connection, |ui, st| {
        if st.editor_test_token != 0 {
            return;
        }
        match build_editor_test_input(ui, st) {
            Ok(input) => {
                if editor_protocol(ui) == Protocol::Ssh {
                    let otp = ui.get_ed_otp_text().trim().to_string();
                    if !otp.is_empty() {
                        let _ = st.backend.service().set_ssh_otp(&otp);
                    }
                }
                let token = st.backend.next_token();
                st.editor_test_token = token;
                st.editor_test_sig = editor_test_signature(ui, st);
                ui.set_ed_error("".into());
                ui.set_ed_test_busy(true);
                ui.set_ed_test_status("正在测试连接…".into());
                ui.set_ed_test_logs("".into());
                st.backend.spawn_connection_test(token, input);
            }
            Err(msg) => {
                st.editor_test_token = 0;
                st.editor_test_sig.clear();
                ui.set_ed_test_busy(false);
                ui.set_ed_test_status(format!("✗ {msg}").into());
                ui.set_ed_test_logs("".into());
            }
        }
    });
    {
        let weak = ui.as_weak();
        let inner_fc = inner.clone();
        ui.on_editor_field_changed(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // May be invoked synchronously while a Rust callback already holds
            // the Inner borrow (e.g. protocol switch); rely on explicit reset
            // there and only clear stale results from UI-driven edits.
            if let Ok(mut st) = inner_fc.try_borrow_mut() {
                if !st.editor_open {
                    return;
                }
                if st.editor_test_token != 0
                    || !st.editor_test_sig.is_empty()
                    || ui.get_ed_test_busy()
                    || !ui.get_ed_test_status().is_empty()
                    || !ui.get_ed_test_logs().is_empty()
                {
                    invalidate_editor_test(&ui, &mut st);
                }
                if !ui.get_ed_error().is_empty() {
                    ui.set_ed_error("".into());
                }
            }
        });
    }

    on!(ui, inner, on_editor_pick_key_file, |ui, st, index: i32| {
        let Some(path) = native_pick_file(
            ui,
            st,
            "选择私钥文件",
            &[FileFilter::new("私钥 / 所有文件", &["*.*"])],
        ) else {
            return;
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                notify(ui, &st.toast_gen, format!("读取私钥文件失败：{e}"));
                return;
            }
        };
        if !text.contains("PRIVATE KEY-----") {
            notify(ui, &st.toast_gen, "所选文件不是 PEM / OpenSSH 私钥");
            return;
        }
        if index < 0 {
            ui.set_ed_key_text(text.into());
        } else if let Some(k) = st.editor_extra_keys.get_mut(index as usize) {
            k.content = text;
            push_editor_extra_keys_ui(ui, st);
        }
        notify(ui, &st.toast_gen, "已载入私钥文件");
    });
    on!(ui, inner, on_editor_pick_cert_file, |ui, st| {
        let Some(path) = native_pick_file(
            ui,
            st,
            "选择 OpenSSH 用户证书",
            &[FileFilter::new("证书 / 所有文件", &["*.*"])],
        ) else {
            return;
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                ui.set_ed_key_certificate(text.into());
                notify(ui, &st.toast_gen, "已载入证书文件");
            }
            Err(e) => notify(ui, &st.toast_gen, format!("读取证书文件失败：{e}")),
        }
    });
    on!(
        ui,
        inner,
        on_editor_pick_extra_cert_file,
        |ui, st, index: i32| {
            let Some(path) = native_pick_file(
                ui,
                st,
                "选择 OpenSSH 用户证书",
                &[FileFilter::new("证书 / 所有文件", &["*.*"])],
            ) else {
                return;
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    if let Some(k) = st.editor_extra_keys.get_mut(index.max(0) as usize) {
                        k.certificate = text;
                        push_editor_extra_keys_ui(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已为私钥 #{} 载入证书文件", index + 2),
                        );
                    }
                }
                Err(e) => notify(ui, &st.toast_gen, format!("读取证书文件失败：{e}")),
            }
        }
    );
    on!(
        ui,
        inner,
        on_editor_jump_move,
        |ui, st, index: i32, delta: i32| {
            let n = st.editor_jump_hosts.len();
            let from = index.max(0) as usize;
            if from >= n || delta == 0 {
                return;
            }
            let to = (from as i32 + delta).clamp(0, n as i32 - 1) as usize;
            if to != from {
                st.editor_jump_hosts.swap(from, to);
                push_editor_jump_hosts_ui(ui, st);
            }
        }
    );
    on!(ui, inner, on_editor_refresh_serial_ports, |ui, st| {
        refresh_editor_serial_ports(ui, st);
    });
    on!(
        ui,
        inner,
        on_editor_pick_serial_port,
        |ui, _st, port: SharedString| {
            ui.set_ed_host(port);
        }
    );
    on!(ui, inner, on_editor_key_add, |ui, st| {
        st.editor_extra_keys.push(ExtraKeyDraft::default());
        push_editor_extra_keys_ui(ui, st);
    });
    on!(ui, inner, on_editor_key_remove, |ui, st, index: i32| {
        if index >= 0 && (index as usize) < st.editor_extra_keys.len() {
            st.editor_extra_keys.remove(index as usize);
            push_editor_extra_keys_ui(ui, st);
        }
    });
    on!(
        ui,
        inner,
        on_editor_key_edit,
        |ui,
         st,
         index: i32,
         content: SharedString,
         passphrase: SharedString,
         certificate: SharedString| {
            if index >= 0 {
                if let Some(k) = st.editor_extra_keys.get_mut(index as usize) {
                    k.content = content.to_string();
                    k.passphrase = passphrase.to_string();
                    k.certificate = certificate.to_string();
                    push_editor_extra_keys_ui(ui, st);
                }
            }
        }
    );
    on!(ui, inner, on_editor_jump_add, |ui, st| {
        st.editor_jump_hosts.push(JumpHostDraft {
            auth: "password".into(),
            port: "22".into(),
            ..JumpHostDraft::default()
        });
        push_editor_jump_hosts_ui(ui, st);
    });
    on!(ui, inner, on_editor_jump_remove, |ui, st, index: i32| {
        if index >= 0 && (index as usize) < st.editor_jump_hosts.len() {
            st.editor_jump_hosts.remove(index as usize);
            push_editor_jump_hosts_ui(ui, st);
        }
    });
    on!(
        ui,
        inner,
        on_editor_jump_edit,
        |ui,
         st,
         index: i32,
         profile_ref: SharedString,
         host: SharedString,
         port: SharedString,
         username: SharedString,
         auth: SharedString,
         secret: SharedString| {
            if index >= 0 {
                if let Some(j) = st.editor_jump_hosts.get_mut(index as usize) {
                    j.profile_ref = profile_ref.to_string();
                    j.host = host.to_string();
                    j.port = port.to_string();
                    j.username = username.to_string();
                    j.auth = auth.to_string();
                    j.secret = secret.to_string();
                    push_editor_jump_hosts_ui(ui, st);
                }
            }
        }
    );

    on!(ui, inner, on_editor_agent_select_all, |ui, st| {
        let all = st
            .editor_agent_ids
            .iter()
            .map(|i| i.fingerprint.clone())
            .collect::<Vec<_>>()
            .join(",");
        ui.set_ed_agent_fingerprints(all.into());
        push_editor_agent_ui(ui, st);
    });
    on!(ui, inner, on_editor_agent_select_none, |ui, st| {
        ui.set_ed_agent_fingerprints("".into());
        push_editor_agent_ui(ui, st);
    });
    on!(
        ui,
        inner,
        on_editor_agent_toggle,
        |ui, st, fingerprint: SharedString, selected: bool| {
            let fp = fingerprint.to_string();
            let mut list: Vec<String> = ui
                .get_ed_agent_fingerprints()
                .split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
            if selected {
                if !list.iter().any(|x| x == &fp) {
                    list.push(fp);
                }
            } else {
                list.retain(|x| x != &fp);
            }
            ui.set_ed_agent_fingerprints(list.join(",").into());
            push_editor_agent_ui(ui, st);
        }
    );
    on!(ui, inner, on_editor_login_cleanup_request, |ui, st| {
        let _ = st;
        ui.set_ed_confirm_login_cleanup(true);
    });
    on!(ui, inner, on_editor_login_cleanup_cancel, |ui, st| {
        let _ = st;
        ui.set_ed_confirm_login_cleanup(false);
    });
    on!(ui, inner, on_editor_login_cleanup_confirm, |ui, st| {
        let _ = st;
        ui.set_ed_login_cleanup(true);
        ui.set_ed_confirm_login_cleanup(false);
    });

    // ── prompt / confirm ──────────────────────────────────────────────────
    on!(ui, inner, on_prompt_close, |ui, st| {
        close_prompt(ui, st);
    });
    on!(ui, inner, on_prompt_confirm, |ui, st, raw: SharedString| {
        let Some(mode) = st.prompt_mode.take() else {
            close_prompt(ui, st);
            return;
        };
        match mode {
            PromptMode::NewGroup => match st.model.add_group(&raw) {
                Ok(result) => {
                    let name = raw.trim().to_string();
                    st.model.select_group(&format!("g:{name}"));
                    let err = persist_prefs_now(st);
                    close_prompt(ui, st);
                    push_home(ui, st);
                    match result {
                        crate::model::GroupAdd::Created => {
                            notify(ui, &st.toast_gen, format!("已新建分组：{name}"))
                        }
                        crate::model::GroupAdd::Exists => {
                            notify(ui, &st.toast_gen, format!("分组「{name}」已存在，已切换"))
                        }
                    }
                    if let Some(e) = err {
                        notify(ui, &st.toast_gen, e);
                    }
                }
                Err(e) => {
                    ui.set_prompt_error(e.into());
                    st.prompt_mode = Some(PromptMode::NewGroup);
                }
            },
            PromptMode::RenameGroup(old) => {
                let old_name = old.clone();
                match st.model.rename_group(&old, &raw) {
                    Ok(()) => {
                        let new_name = raw.trim().to_string();
                        let affected: Vec<String> = st
                            .model
                            .connections
                            .iter()
                            .filter(|c| c.group.as_deref() == Some(new_name.as_str()))
                            .map(|c| c.service_id.clone())
                            .collect();
                        let mut sync_err: Option<String> = None;
                        for sid in &affected {
                            if let Err(e) = st
                                .backend
                                .service()
                                .set_profile_group(sid, Some(new_name.as_str()))
                            {
                                sync_err = Some(e);
                                break;
                            }
                        }
                        if let Some(e) = sync_err {
                            let _ = st.model.rename_group(&new_name, &old_name);
                            ui.set_prompt_error(format!("同步分组到共享服务失败：{e}").into());
                            st.prompt_mode = Some(PromptMode::RenameGroup(old_name));
                            return;
                        }
                        let _ = persist_prefs_now(st);
                        close_prompt(ui, st);
                        reload_home(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已重命名分组：{old_name} → {new_name}"),
                        );
                    }
                    Err(e) => {
                        ui.set_prompt_error(e.into());
                        st.prompt_mode = Some(PromptMode::RenameGroup(old_name));
                    }
                }
            }
            PromptMode::SetGroup {
                service_id,
                profile_name,
            } => {
                let raw_trim = raw.trim();
                let group = if raw_trim.is_empty() || raw_trim == "不分组（清除分组）" {
                    None
                } else if let Ok(n) = raw_trim.parse::<usize>() {
                    // 数字输入按已有自定义分组序号解析（1 开始）；越界保持弹框并提示。
                    let names = st.model.custom_group_names();
                    if n >= 1 && n <= names.len() {
                        Some(names[n - 1].clone())
                    } else {
                        ui.set_prompt_error("分组序号无效".into());
                        st.prompt_mode = Some(PromptMode::SetGroup {
                            service_id,
                            profile_name,
                        });
                        return;
                    }
                } else {
                    match validate_group_name(raw_trim) {
                        Ok(n) => Some(n),
                        Err(e) => {
                            ui.set_prompt_error(e.into());
                            st.prompt_mode = Some(PromptMode::SetGroup {
                                service_id,
                                profile_name,
                            });
                            return;
                        }
                    }
                };
                match st
                    .backend
                    .service()
                    .set_profile_group(&service_id, group.as_deref())
                {
                    Ok(_) => {
                        let msg = match &group {
                            Some(g) => {
                                if !st.model.groups.iter().any(|x| x == g) {
                                    st.model.groups.push(g.clone());
                                }
                                format!("已将「{profile_name}」移入分组：{g}")
                            }
                            None => format!("已清除「{profile_name}」的分组"),
                        };
                        let _ = persist_prefs_now(st);
                        close_prompt(ui, st);
                        reload_home(ui, st);
                        notify(ui, &st.toast_gen, msg);
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("设置分组失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::SetGroup {
                            service_id,
                            profile_name,
                        });
                    }
                }
            }
            PromptMode::MoveToGroup {
                service_id,
                profile_name,
            } => {
                let trimmed = raw.trim();
                let group = if let Ok(n) = trimmed.parse::<usize>() {
                    let names = st.model.custom_group_names();
                    if n >= 1 && n <= names.len() {
                        names[n - 1].clone()
                    } else {
                        ui.set_prompt_error("分组序号无效".into());
                        st.prompt_mode = Some(PromptMode::MoveToGroup {
                            service_id,
                            profile_name,
                        });
                        return;
                    }
                } else {
                    match validate_group_name(trimmed) {
                        Ok(n) if !n.is_empty() => n,
                        Ok(_) => {
                            ui.set_prompt_error("分组名不能为空".into());
                            st.prompt_mode = Some(PromptMode::MoveToGroup {
                                service_id,
                                profile_name,
                            });
                            return;
                        }
                        Err(e) => {
                            ui.set_prompt_error(e.into());
                            st.prompt_mode = Some(PromptMode::MoveToGroup {
                                service_id,
                                profile_name,
                            });
                            return;
                        }
                    }
                };
                match st
                    .backend
                    .service()
                    .set_profile_group(&service_id, Some(&group))
                {
                    Ok(_) => {
                        if !st.model.groups.iter().any(|g| g == &group) {
                            st.model.groups.push(group.clone());
                        }
                        let _ = persist_prefs_now(st);
                        close_prompt(ui, st);
                        reload_home(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已将「{profile_name}」移入分组：{group}"),
                        );
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("设置分组失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::MoveToGroup {
                            service_id,
                            profile_name,
                        });
                    }
                }
            }
            PromptMode::CopyToGroup { service_id } => {
                let trimmed = raw.trim();
                let group = if let Ok(n) = trimmed.parse::<usize>() {
                    let names = st.model.custom_group_names();
                    if n >= 1 && n <= names.len() {
                        names[n - 1].clone()
                    } else {
                        ui.set_prompt_error("分组序号无效".into());
                        st.prompt_mode = Some(PromptMode::CopyToGroup { service_id });
                        return;
                    }
                } else {
                    match validate_group_name(trimmed) {
                        Ok(n) if !n.is_empty() => n,
                        Ok(_) => {
                            ui.set_prompt_error("分组名不能为空".into());
                            st.prompt_mode = Some(PromptMode::CopyToGroup { service_id });
                            return;
                        }
                        Err(e) => {
                            ui.set_prompt_error(e.into());
                            st.prompt_mode = Some(PromptMode::CopyToGroup { service_id });
                            return;
                        }
                    }
                };
                match st
                    .backend
                    .service()
                    .duplicate_profile(&service_id, Some(group.as_str()))
                {
                    Ok(p) => {
                        if !st.model.groups.iter().any(|g| g == &group) {
                            st.model.groups.push(group.clone());
                        }
                        let _ = persist_prefs_now(st);
                        close_prompt(ui, st);
                        reload_home(ui, st);
                        notify(ui, &st.toast_gen, format!("已复制连接：{}", p.name));
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("复制连接失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::CopyToGroup { service_id });
                    }
                }
            }
            PromptMode::SaveWorkspace => {
                let name = raw.trim().to_string();
                if name.is_empty() {
                    ui.set_prompt_error("工作区名称不能为空".into());
                    st.prompt_mode = Some(PromptMode::SaveWorkspace);
                    return;
                }
                match st.backend.service().save_workspace(&name) {
                    Ok(()) => {
                        st.workspaces = st.backend.service().list_workspaces();
                        close_prompt(ui, st);
                        push_home(ui, st);
                        notify(ui, &st.toast_gen, format!("已保存工作区：{name}"));
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("保存工作区失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::SaveWorkspace);
                    }
                }
            }
            PromptMode::LoadWorkspace => {
                let name = raw.trim().to_string();
                if name.is_empty() {
                    ui.set_prompt_error("工作区名称不能为空".into());
                    st.prompt_mode = Some(PromptMode::LoadWorkspace);
                    return;
                }
                match st.backend.service().load_workspace(&name) {
                    Ok(()) => {
                        st.workspaces = st.backend.service().list_workspaces();
                        close_prompt(ui, st);
                        push_home(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已加载工作区：{name}（请重新打开对应连接）"),
                        );
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("加载工作区失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::LoadWorkspace);
                    }
                }
            }
            PromptMode::FileMkdir {
                tab_id,
                proto,
                sid,
                dir,
            } => {
                let name = match validate_entry_name(&raw, "文件夹名称") {
                    Ok(n) => n,
                    Err(e) => {
                        ui.set_prompt_error(e.into());
                        st.prompt_mode = Some(PromptMode::FileMkdir {
                            tab_id,
                            proto,
                            sid,
                            dir,
                        });
                        return;
                    }
                };
                let path = join_service_entry(proto, &dir, &name);
                close_prompt(ui, st);
                spawn_file_job_ui(st, FileJob::Mkdir { proto, sid, path }, Some(tab_id), true);
            }
            PromptMode::FileNew {
                tab_id,
                proto,
                sid,
                dir,
            } => {
                let name = match validate_entry_name(&raw, "文件名") {
                    Ok(n) => n,
                    Err(e) => {
                        ui.set_prompt_error(e.into());
                        st.prompt_mode = Some(PromptMode::FileNew {
                            tab_id,
                            proto,
                            sid,
                            dir,
                        });
                        return;
                    }
                };
                let path = join_service_entry(proto, &dir, &name);
                close_prompt(ui, st);
                spawn_file_job_ui(
                    st,
                    FileJob::WriteFile {
                        proto,
                        sid,
                        path,
                        content: String::new(),
                    },
                    Some(tab_id),
                    true,
                );
            }
            PromptMode::FileRename {
                tab_id,
                proto,
                sid,
                from,
                dir,
                old_name,
            } => {
                let new_name = match validate_entry_name(&raw, "新名称") {
                    Ok(n) => n,
                    Err(e) => {
                        ui.set_prompt_error(e.into());
                        st.prompt_mode = Some(PromptMode::FileRename {
                            tab_id,
                            proto,
                            sid,
                            from,
                            dir,
                            old_name,
                        });
                        return;
                    }
                };
                if new_name == old_name {
                    ui.set_prompt_error("名称未变化".into());
                    st.prompt_mode = Some(PromptMode::FileRename {
                        tab_id,
                        proto,
                        sid,
                        from,
                        dir,
                        old_name,
                    });
                    return;
                }
                let to = join_service_entry(proto, &dir, &new_name);
                close_prompt(ui, st);
                spawn_file_job_ui(
                    st,
                    FileJob::Rename {
                        proto,
                        sid,
                        from,
                        to,
                    },
                    Some(tab_id),
                    true,
                );
            }
            PromptMode::McpRevealToken => {
                let pass = raw.to_string();
                ui.set_prompt_value("".into());
                match st.backend.service().mcp_http_reveal_token(Some(&pass)) {
                    Ok(tok) => {
                        close_prompt(ui, st);
                        st.extra_ui.http_visible_token = Some(tok);
                        st.extra_ui.http_error.clear();
                        push_extra_ui(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            "主口令校验通过，已显示历史 MCP Auth Token（仅本次显示，不写入日志）",
                        );
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("校验或读取失败：{e}").into());
                        ui.set_prompt_value("".into());
                        ui.set_prompt_password(true);
                        st.prompt_mode = Some(PromptMode::McpRevealToken);
                    }
                }
            }
        }
    });
    on!(ui, inner, on_confirm_close, |ui, st| {
        close_confirm(ui, st);
    });
    on!(
        ui,
        inner,
        on_confirm_check_changed,
        |ui, _st, checked: bool| {
            ui.set_confirm_checked(checked);
        }
    );
    on!(ui, inner, on_confirm_third, |ui, st| {
        let action = st.confirm_action.take();
        let checked = ui.get_confirm_checked();
        st.confirm_open = false;
        ui.set_confirm_open(false);
        ui.set_confirm_third_label("".into());
        ui.set_confirm_third_primary(false);
        ui.set_confirm_check_label("".into());
        ui.set_confirm_checked(false);
        ui.set_confirm_danger(true);
        match action {
            Some(ConfirmAction::CloseWindow) => {
                if checked {
                    save_close_action(ui, st, CloseAction::Tray);
                }
                let _ = hide_window_to_tray(ui, st);
            }
            Some(ConfirmAction::FtpDownloadResume {
                tab_id,
                proto,
                sid,
                remote_path,
                local_path,
            }) => {
                spawn_file_job_ui(
                    st,
                    FileJob::Download {
                        proto,
                        sid,
                        remote_path,
                        local_path,
                        resume: Some(true),
                    },
                    Some(tab_id),
                    true,
                );
            }
            Some(ConfirmAction::ImportProfiles { text }) => {
                run_import_profiles(ui, st, text, "merge");
            }
            Some(ConfirmAction::QuitDiscardFileEdit) => {
                cancel_pending_update_install(ui, st);
            }
            _ => {}
        }
    });
    on!(ui, inner, on_confirm_accept, |ui, st| {
        let action = st.confirm_action.take();
        let checked = ui.get_confirm_checked();
        st.confirm_open = false;
        ui.set_confirm_open(false);
        ui.set_confirm_third_label("".into());
        ui.set_confirm_third_primary(false);
        ui.set_confirm_check_label("".into());
        ui.set_confirm_checked(false);
        ui.set_confirm_danger(true);
        match action {
            Some(ConfirmAction::ServerRemoveLogin) => {
                server_mod_execute_action(ui, st, "remove_current_login");
            }
            Some(ConfirmAction::DeleteGroup(name)) => {
                let affected: Vec<String> = st
                    .model
                    .connections
                    .iter()
                    .filter(|c| c.group.as_deref() == Some(name.as_str()))
                    .map(|c| c.service_id.clone())
                    .collect();
                let mut sync_err: Option<String> = None;
                for sid in &affected {
                    if let Err(e) = st.backend.service().set_profile_group(sid, None) {
                        sync_err = Some(e);
                        break;
                    }
                }
                st.model.delete_group(&name);
                let perr = persist_prefs_now(st);
                reload_home(ui, st);
                let mut msg = format!("已删除分组：{name}");
                if let Some(e) = sync_err {
                    msg.push_str(&format!("（部分连接分组同步失败：{e}）"));
                }
                notify(ui, &st.toast_gen, msg);
                if let Some(e) = perr {
                    notify(ui, &st.toast_gen, e);
                }
                restore_focus_if_workspace(st);
            }
            Some(ConfirmAction::SmbEnableRam { sid }) => {
                st.smb_ram_busy = true;
                st.smb_ram_label = "写入中".into();
                push_workspace(ui, st);
                st.backend.spawn_smb_ram_enable(sid);
            }
            Some(ConfirmAction::McpCallTool { server, tool, args }) => {
                let token = st.backend.next_token();
                st.extra_ui.mcp_call_token = token;
                st.extra_ui.mcp_calling = true;
                st.extra_ui.mcp_call_result.clear();
                st.backend
                    .spawn_mcp_call_tool(token, server, tool, args, true);
                push_extra_ui(ui, st);
            }
            Some(ConfirmAction::DeleteFile {
                tab_id,
                proto,
                sid,
                path,
                is_dir,
            }) => {
                // Reuse st.toast_gen before spawn helper borrows st mutably.
                spawn_file_job_ui(
                    st,
                    FileJob::Remove {
                        proto,
                        sid,
                        path,
                        is_dir,
                    },
                    Some(tab_id),
                    true,
                );
                restore_focus_if_workspace(st);
            }
            Some(ConfirmAction::DiscardFileEdit) => {
                close_file_editor(ui, st);
            }
            Some(ConfirmAction::CloseTabDiscardFileEdit { tab_id }) => {
                close_tab_now(ui, st, tab_id);
            }
            Some(ConfirmAction::QuitDiscardFileEdit) => {
                if st.pending_update_install.is_some() {
                    // 已确认放弃未保存修改并退出更新：启动安装程序，成功事件后直接退出。
                    st.update_quit_approved = true;
                    spawn_pending_update_install(ui, st);
                } else {
                    perform_quit(ui, st);
                }
            }
            Some(ConfirmAction::DetachedWindowDiscard { window_id }) => {
                if st.container_window {
                    close_detached_window(ui, st, window_id);
                } else if !merge_detached_to_main(ui, st) {
                    close_detached_window(ui, st, window_id);
                }
            }
            Some(ConfirmAction::FtpDownloadResume {
                tab_id,
                proto,
                sid,
                remote_path,
                local_path,
            }) => {
                spawn_file_job_ui(
                    st,
                    FileJob::Download {
                        proto,
                        sid,
                        remote_path,
                        local_path,
                        resume: Some(false),
                    },
                    Some(tab_id),
                    true,
                );
            }
            Some(ConfirmAction::PasteMultiline { text }) => {
                if checked {
                    st.settings_saved.confirm_multiline_paste = false;
                    st.settings_draft.confirm_multiline_paste = false;
                    let _ = persist_toggled_visual_settings(st);
                    push_settings(ui, st);
                }
                terminal::paste_text_into_active(ui, st, &text);
            }
            Some(ConfirmAction::DeleteConnection { service_id, name }) => {
                match st.backend.service().delete_profile(&service_id) {
                    Ok(()) => {
                        reload_home(ui, st);
                        notify(ui, &st.toast_gen, format!("已删除连接：{name}"));
                    }
                    Err(e) => {
                        notify(ui, &st.toast_gen, format!("删除连接失败：{e}"));
                    }
                }
                restore_focus_if_workspace(st);
            }
            Some(ConfirmAction::CloseWindow) => {
                if checked {
                    save_close_action(ui, st, CloseAction::Quit);
                }
                request_quit(ui, st);
            }
            Some(ConfirmAction::ImportProfiles { text }) => {
                run_import_profiles(ui, st, text, "replace");
            }
            Some(ConfirmAction::BackupResetPrefs) => {
                backup_and_reset_prefs(ui, st);
            }
            None => {
                restore_focus_if_workspace(st);
                terminal::tick(ui, st);
            }
        }
    });

    // Unified physical keyboard / IME / focus / drag-drop bridge. Slint's winit
    // backend stores only one `window_event_filter` per window, so all of these
    // must go through the same registration (separate registrations overwrite
    // each other, which broke ordinary-launch terminal input and shortcuts).
    {
        let inner_active = inner.clone();
        let inner_host = inner.clone();
        let inner_drop = inner.clone();
        let inner_geom = inner.clone();
        let weak_host = ui.as_weak();
        let weak_geom = ui.as_weak();
        crate::input::install_unified_window_events(
            ui.window(),
            move || {
                inner_active
                    .try_borrow()
                    .ok()
                    .and_then(|st| terminal::active_binding(&st))
            },
            move |event| {
                if let Some(ui) = weak_host.upgrade() {
                    if let Ok(mut st) = inner_host.try_borrow_mut() {
                        match event {
                            jsh_terminal_view::HostInputEvent::Focus(true) => {
                                crate::graphics::on_window_focus(&mut st);
                            }
                            jsh_terminal_view::HostInputEvent::Focus(false) => {
                                crate::graphics::on_window_blur(&mut st);
                            }
                            _ => {}
                        }
                        if terminal::handle_host_input(&ui, &mut st, event) {
                            return jsh_terminal_view::InputDisposition::Consumed;
                        }
                    }
                }
                jsh_terminal_view::InputDisposition::Continue
            },
            move |ev| {
                if let Ok(mut st) = inner_drop.try_borrow_mut() {
                    on_window_drop_event(&mut st, ev);
                }
            },
            move |ev| {
                if let Some(ui) = weak_geom.upgrade() {
                    if let Ok(mut st) = inner_geom.try_borrow_mut() {
                        on_window_geometry_event(&ui, &mut st, ev);
                    }
                }
            },
        );
    }

    inner
}

// ── startup views / CLI helpers ───────────────────────────────────────────

/// Apply a named view before the event loop starts (CLI `--view`).
/// Returns false when the view name is unknown (home is used).
pub fn apply_view(ui: &AppWindow, inner: &Rc<RefCell<Inner>>, view: &str) -> bool {
    let mut st = inner.borrow_mut();
    match view {
        "home" => true,
        "workspace" | "workspace-monitor" | "workspace-ai" | "workspace-transfers" => {
            let Some(local_id) = st
                .model
                .connections
                .iter()
                .find(|c| c.protocol == Protocol::Local)
                .map(|c| c.id)
            else {
                return false;
            };
            if !open_profile_session(ui, &mut st, local_id) {
                return false;
            }
            let panel = match view {
                "workspace-monitor" => 1,
                "workspace-ai" => 2,
                "workspace-transfers" => 4,
                _ => 0,
            };
            if panel > 0 {
                if let Some(idx) = st.active_index() {
                    st.sessions[idx].right_panel = panel;
                }
                if view == "workspace-transfers" {
                    seed_preview_transfers(&st);
                    refresh_transfers(&mut st);
                }
                push_workspace(ui, &mut st);
            }
            true
        }
        "workspace-local" => {
            open_local_tab(ui, &mut st);
            true
        }
        "workspace-tabs" => {
            for _ in 0..6 {
                open_local_tab(ui, &mut st);
            }
            true
        }
        "workspace-term-picker" => {
            open_local_tab(ui, &mut st);
            ui.set_ws_term_picker_open(true);
            true
        }
        "workspace-split-horizontal" | "workspace-split-vertical" | "workspace-split" => {
            open_local_tab(ui, &mut st);
            let dir = if view == "workspace-split-vertical" {
                1
            } else {
                0
            };
            split_active_pane(ui, &mut st, dir);
            new_local_in_secondary_pane(ui, &mut st);
            ui.set_toast_visible(false);
            ui.set_toast_text("".into());
            true
        }
        "workspace-split-empty" => {
            open_local_tab(ui, &mut st);
            split_active_pane(ui, &mut st, 0);
            ui.set_toast_visible(false);
            ui.set_toast_text("".into());
            true
        }
        "workspace-split-tree" | "workspace-split-tree4" => {
            open_local_tab(ui, &mut st);
            let Some(tab_idx) = st.active_index() else {
                return false;
            };
            ensure_primary_pane_tree(&mut st, tab_idx);
            let Some(leaf_a) = st.sessions[tab_idx].panes.as_ref().map(|p| p.active_leaf) else {
                return false;
            };
            if !split_leaf_by_id(ui, &mut st, leaf_a, 0) {
                return false;
            }
            let Some(leaves) = st.sessions[tab_idx]
                .panes
                .as_ref()
                .map(|p| p.root.ordered_leaves())
            else {
                return false;
            };
            let Some(leaf_b) = leaves.get(1).map(|(id, _)| *id) else {
                return false;
            };
            new_local_in_leaf(ui, &mut st, leaf_b);
            let Some(tab_idx) = st.active_index() else {
                return false;
            };
            if !split_leaf_by_id(ui, &mut st, leaf_b, 1) {
                return false;
            }
            let Some(leaves) = st.sessions[tab_idx]
                .panes
                .as_ref()
                .map(|p| p.root.ordered_leaves())
            else {
                return false;
            };
            let Some(leaf_c) = leaves.iter().map(|(id, _)| *id).next_back() else {
                return false;
            };
            new_local_in_leaf(ui, &mut st, leaf_c);
            if view == "workspace-split-tree4" {
                let Some(tab_idx) = st.active_index() else {
                    return false;
                };
                if !split_leaf_by_id(ui, &mut st, leaf_b, 0) {
                    return false;
                }
                let Some(leaves) = st.sessions[tab_idx]
                    .panes
                    .as_ref()
                    .map(|p| p.root.ordered_leaves())
                else {
                    return false;
                };
                let Some(leaf_d) = leaves
                    .iter()
                    .find(|(id, sid)| {
                        *id != leaf_a && *id != leaf_b && *id != leaf_c && sid.is_none()
                    })
                    .map(|(id, _)| *id)
                else {
                    return false;
                };
                new_local_in_leaf(ui, &mut st, leaf_d);
            }
            ui.set_toast_visible(false);
            ui.set_toast_text("".into());
            true
        }
        "command-palette" => {
            open_local_tab(ui, &mut st);
            open_command_palette(ui, &mut st);
            ui.set_toast_visible(false);
            ui.set_toast_text("".into());
            true
        }
        "connection-picker" => {
            open_connection_picker(ui, &mut st);
            ui.set_toast_visible(false);
            ui.set_toast_text("".into());
            true
        }
        "workspace-ssh" | "workspace-rdp" => {
            let want = if view == "workspace-rdp" {
                Protocol::Rdp
            } else {
                Protocol::Ssh
            };
            let Some(id) = st
                .model
                .connections
                .iter()
                .find(|c| c.protocol == want)
                .map(|c| c.id)
            else {
                return false;
            };
            open_profile_session(ui, &mut st, id)
        }
        "workspace-forward" => {
            let Some(id) = st
                .model
                .connections
                .iter()
                .find(|c| c.protocol == Protocol::Ssh)
                .map(|c| c.id)
            else {
                return false;
            };
            if !open_profile_session(ui, &mut st, id) {
                return false;
            }
            if let Some(idx) = st.active_index() {
                st.sessions[idx].right_panel = 3;
            }
            push_workspace(ui, &mut st);
            true
        }
        "settings-appearance" => {
            open_settings(ui, &mut st, 0);
            true
        }
        "settings-shortcuts" => {
            open_settings(ui, &mut st, 1);
            true
        }
        "settings-terminal" => {
            open_settings(ui, &mut st, 2);
            true
        }
        "settings-graphics" => {
            open_settings(ui, &mut st, 3);
            true
        }
        "settings-ai" => {
            open_settings(ui, &mut st, 4);
            true
        }
        "settings-mcp" => {
            open_settings(ui, &mut st, 5);
            true
        }
        "settings-mcp-editor" => {
            open_settings(ui, &mut st, 5);
            settings_extra_action(ui, &mut st, "mcp:new", "");
            true
        }
        "settings-ai-models" => {
            open_settings(ui, &mut st, 4);
            st.ai_fetched_models = vec![
                "gpt-4o-mini".to_string(),
                "gpt-4.1".to_string(),
                "gpt-4.1-mini".to_string(),
            ];
            push_ai_settings_ui(ui, &st);
            true
        }
        "update-modal" => {
            st.update_result = Some(crate::updater::UpdateCheckResult {
                current_version: "0.0.4".into(),
                latest_version: "0.0.5".into(),
                has_update: true,
                release_notes: "## 更新内容\n- 原生桌面体验优化\n- 修复若干问题\n- 新增在线更新与多格式预览".into(),
                published_at: "2026-12-22T00:00:00Z".into(),
                release_url: "https://github.com/pur3w1n3/JokerShell/releases".into(),
                asset_name: Some("JokerShell-windows-x86_64-setup.exe".into()),
                asset_url: Some("https://github.com/pur3w1n3/JokerShell/releases/download/v0.0.5/JokerShell-windows-x86_64-setup.exe".into()),
                asset_size: 14_680_064,
                checksums_url: Some("https://github.com/pur3w1n3/JokerShell/releases/download/v0.0.5/SHA256SUMS.txt".into()),
                install_mode: "installed".into(),
                can_auto_update: true,
                repo: "pur3w1n3/JokerShell".into(),
            });
            st.update_modal_open = true;
            st.update_error.clear();
            st.update_progress = None;
            push_update_ui(ui, &st);
            true
        }
        "activity-center" => {
            notify_styled(
                ui,
                &st.toast_gen,
                "已复制文件路径：C:/data/project/README.md",
                0,
                "",
                0,
                60_000,
            );
            notify_styled(
                ui,
                &st.toast_gen,
                "连接失败：目标主机不可达（示例提示）",
                1,
                "",
                0,
                60_000,
            );
            notify_styled(
                ui,
                &st.toast_gen,
                "已断开 SSH 会话 prod-web-01",
                0,
                "撤销",
                1,
                60_000,
            );
            st.activity_open = true;
            ui.set_activity_open(true);
            true
        }
        "settings-vault" => {
            open_settings(ui, &mut st, 6);
            true
        }
        "settings-known-hosts" => {
            open_settings(ui, &mut st, 7);
            true
        }
        "settings-audit" => {
            open_settings(ui, &mut st, 8);
            true
        }
        "settings-cleanup" => {
            open_settings(ui, &mut st, 9);
            true
        }
        "settings-about" => {
            open_settings(ui, &mut st, 10);
            true
        }
        "shortcuts-help" => {
            open_local_tab(ui, &mut st);
            open_shortcut_help(ui, &mut st);
            true
        }
        "home-session" => {
            open_local_tab(ui, &mut st);
            st.page = 0;
            terminal::clear_focus(&mut st);
            push_home(ui, &st);
            push_workspace(ui, &mut st);
            true
        }
        "home-context" => {
            if let Some(cid) = st.model.connections.first().map(|c| c.id) {
                open_home_card_ctx(ui, &mut st, cid, 520.0, 250.0);
            }
            true
        }
        "workspace-tab-context" => {
            let tid = open_local_tab(ui, &mut st);
            open_tab_ctx(ui, &mut st, tid, 150.0, 70.0);
            true
        }
        "editor" => {
            open_editor_new(ui, &mut st);
            true
        }
        "editor-file" | "editor-json-tree" | "editor-csv-table" | "editor-markdown" => {
            let (file_name, content, auto_json) = match view {
                "editor-json-tree" => (
                    "preview-tree.json",
                    "{\n  \"name\": \"jokershell\",\n  \"version\": \"0.0.4\",\n  \"features\": [\"terminal\", \"files\", \"rdp\"],\n  \"nested\": { \"ok\": true, \"count\": 3 }\n}\n",
                    true,
                ),
                "editor-csv-table" => (
                    "preview-table.csv",
                    "name,protocol,status,size\nprod-web-01,SSH,ready,128\nwin-dc01,RDP,ready,4096\nnas-01,SMB,idle,512\nbackup-01,SFTP,paused,2048\n",
                    false,
                ),
                "editor-markdown" => (
                    "preview-readme.md",
                    "# JokerShell\n\n## 原生桌面\n\n- Rust + Slint\n- 真实共享服务\n\n> 富预览渲染\n\n```rust\nfn main() {}\n```\n\n---\n\n[项目主页](https://github.com/pur3w1n3/JokerShell)\n",
                    false,
                ),
                _ => (
                    "preview-notes.txt",
                    "# JokerShell 文件编辑器\n第一行：真实读取本地文件（read_local_file）\n第二行：编辑后通过 write_local_file 保存\n\nfn main() {\n    println!(\"hello from native editor\");\n}\n",
                    false,
                ),
            };
            let sample = st.backend.data_dir().join(file_name);
            if !sample.is_file() {
                let _ = std::fs::write(&sample, content);
            }
            let Some(local_id) = st
                .model
                .connections
                .iter()
                .find(|c| c.protocol == Protocol::Local)
                .map(|c| c.id)
            else {
                return false;
            };
            if !open_profile_session(ui, &mut st, local_id) {
                return false;
            }
            let tab_id = st.sessions.last().map(|s| s.id);
            st.auto_json_tree = auto_json;
            open_file_editor_path(
                ui,
                &mut st,
                tab_id,
                Protocol::Local,
                None,
                sample.to_string_lossy().to_string(),
                file_name.into(),
            );
            true
        }
        _ => false,
    }
}

/// Pump backend events until startup connections settle (or `timeout_ms`).
/// Used by `--screenshot` for workspace views (runs before the event loop).
pub fn wait_for_view_ready(ui: &AppWindow, inner: &Rc<RefCell<Inner>>, timeout_ms: u64) -> bool {
    let start = Instant::now();
    let mut settled_at: Option<Instant> = None;
    loop {
        process_backend_events(ui, inner);
        let (connecting, loading, any_session, has_output, active_ready) = {
            let st = inner.borrow();
            let connecting = st.sessions.iter().any(|s| s.phase == Phase::Connecting);
            let loading = st.sessions.iter().any(|s| s.files_loading);
            let any_session = !st.sessions.is_empty();
            let ready_count = st
                .sessions
                .iter()
                .filter(|s| s.phase == Phase::Ready)
                .count();
            let has_output = ready_count > 0
                && st
                    .sessions
                    .iter()
                    .filter(|s| s.phase == Phase::Ready)
                    .all(|s| !s.output.is_empty());
            let leaves_ready = st
                .visible_leaf_bindings()
                .into_iter()
                .filter_map(|(_, idx)| idx)
                .all(|i| st.sessions[i].phase == Phase::Ready);
            let active_ready = leaves_ready;
            (connecting, loading, any_session, has_output, active_ready)
        };
        let idle = !connecting && !loading && (!any_session || (active_ready && has_output));
        if idle {
            let t = *settled_at.get_or_insert_with(Instant::now);
            if t.elapsed() >= Duration::from_millis(260) {
                process_backend_events(ui, inner);
                return true;
            }
        } else {
            settled_at = None;
        }
        if start.elapsed() >= Duration::from_millis(timeout_ms) {
            process_backend_events(ui, inner);
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Apply a persisted background preset by id (plus its recommended accent and
/// terminal theme when the light/dark surface family changes). Used by `--theme`.
fn apply_theme_preset_into(ui: &AppWindow, st: &mut Inner, bg_id: &str) -> bool {
    if !BACKGROUNDS.iter().any(|b| b.id == bg_id) {
        return false;
    }
    let new_bg = get_background(bg_id);
    let old_light = get_background(&st.settings_saved.background).light;
    st.settings_saved.background = bg_id.to_string();
    if new_bg.light != old_light {
        st.settings_saved.accent = new_bg.accent.to_string();
        st.settings_saved.term_theme = suggested_term_theme(bg_id, new_bg.light).to_string();
    }
    st.settings_draft = st.settings_saved.clone();
    apply_theme(ui, &st.settings_saved);
    let saved = st.settings_saved.clone();
    terminal::apply_settings(st, &saved);
    push_settings(ui, st);
    push_home(ui, st);
    push_workspace(ui, st);
    true
}

/// Apply a persisted background preset by id (plus its recommended accent and
/// terminal theme when the light/dark surface family changes). Used by `--theme`.
pub fn apply_theme_preset(ui: &AppWindow, inner: &Rc<RefCell<Inner>>, bg_id: &str) -> bool {
    let mut guard = inner.borrow_mut();
    let st = &mut *guard;
    apply_theme_preset_into(ui, st, bg_id)
}

fn import_legacy_preferences_into(
    ui: &AppWindow,
    st: &mut Inner,
    path: &std::path::Path,
) -> Result<Vec<String>, String> {
    let report = st.backend.import_legacy_preferences(path)?;
    let lines = backend::describe_migration_report(&report);
    for l in &lines {
        println!("{l}");
    }
    st.prefs = st.backend.load_prefs();
    apply_prefs_to_ui(ui, st);
    reload_home(ui, st);
    push_settings(ui, st);
    let summary = format!(
        "旧端偏好已导入：接受 {} 项 / 缺失 {} 项 / 丢弃 {} 项（详见控制台输出）",
        report.import.imported_keys.len(),
        report.import.missing_keys.len(),
        report.import.discarded.len()
    );
    notify(ui, &st.toast_gen.clone(), summary);
    Ok(lines)
}

/// Import a legacy WebView preferences export (`--import-preferences` or tests):
/// merges into `native-preferences.json` via `jsh-prefs::migrate_file_with_options`,
/// reloads native prefs and reports accepted / missing / discarded items.
pub fn import_legacy_preferences(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    path: &std::path::Path,
) -> Result<Vec<String>, String> {
    let mut guard = inner.borrow_mut();
    import_legacy_preferences_into(ui, &mut guard, path)
}

pub fn set_startup_notice(inner: &Rc<RefCell<Inner>>, text: String) {
    let mut st = inner.borrow_mut();
    st.startup_notice = Some(match st.startup_notice.take() {
        Some(existing) if !existing.is_empty() && !existing.contains(&text) => {
            format!("{text}；{existing}")
        }
        _ => text,
    });
}

/// Selftest helper: intercept the quit command so the test process keeps running.
/// 自测辅助：外部直接改服务后刷新首页模型。
pub fn refresh_home_for_test(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    let mut st = inner.borrow_mut();
    reload_home(ui, &mut st);
    push_home(ui, &st);
}

/// 自测辅助：关闭/恢复「新建保存后立即连接」（其余自动化用例单独测 CRUD）。
pub fn set_save_connect_for_test(inner: &Rc<RefCell<Inner>>, enabled: bool) {
    inner.borrow_mut().suppress_save_connect_for_test = !enabled;
}

pub fn set_quit_suppressed_for_test(inner: &Rc<RefCell<Inner>>, suppressed: bool) {
    let mut st = inner.borrow_mut();
    st.quit_suppressed_for_test = suppressed;
    if !suppressed {
        st.quit_requested_for_test = false;
    }
}

pub fn take_quit_request_for_test(inner: &Rc<RefCell<Inner>>) -> bool {
    let mut st = inner.borrow_mut();
    let requested = st.quit_requested_for_test;
    st.quit_requested_for_test = false;
    requested
}

/// Shared backend handle (used by selftest helpers / future terminal module).
pub fn backend_handle(inner: &Rc<RefCell<Inner>>) -> Arc<Backend> {
    inner.borrow().backend.clone()
}

// ── terminal integration helpers (selftest / diagnostics) ─────────────────

pub fn terminal_debug(
    inner: &Rc<RefCell<Inner>>,
    tab_id: i32,
) -> Option<terminal::TerminalDebugInfo> {
    let st = inner.borrow();
    terminal::debug_info(&st, tab_id)
}

/// 自检：在终端完整缓冲中查找包含指定文本的行。
pub fn terminal_buffer_lines_containing(
    inner: &Rc<RefCell<Inner>>,
    tab_id: i32,
    needle: &str,
) -> Vec<String> {
    inner
        .borrow()
        .sessions
        .iter()
        .find(|s| s.id == tab_id)
        .and_then(|s| s.terminal.clone())
        .map(|t| t.borrow_mut().buffer_lines_containing(needle))
        .unwrap_or_default()
}

pub fn terminal_attached_tabs(inner: &Rc<RefCell<Inner>>) -> Vec<(i32, bool)> {
    terminal::attached_tabs(&inner.borrow())
}

pub fn terminal_session_count(inner: &Rc<RefCell<Inner>>) -> usize {
    terminal::terminal_session_count(&inner.borrow())
}

pub fn terminal_type_text(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    text: &str,
    enter: bool,
) -> usize {
    let mut st = inner.borrow_mut();
    terminal::test_type_text(ui, &mut st, text, enter)
}

/// 自检：全选终端内容或清除选区（触发选区摘要刷新）。
pub fn terminal_select_all_for_test(inner: &Rc<RefCell<Inner>>, tab_id: i32, select: bool) -> bool {
    let mut st = inner.borrow_mut();
    let Some(term) = st
        .sessions
        .iter()
        .find(|s| s.id == tab_id)
        .and_then(|s| s.terminal.clone())
    else {
        return false;
    };
    {
        let mut t = term.borrow_mut();
        if select {
            t.select_all();
        } else {
            t.clear_selection();
        }
    }
    st.terminal_mgr.dirty = true;
    true
}

pub fn terminal_feed_for_test(inner: &Rc<RefCell<Inner>>, tab_id: i32, bytes: &[u8]) -> bool {
    let mut st = inner.borrow_mut();
    terminal::feed_for_test(&mut st, tab_id, bytes)
}

/// Snapshot of one leaf in the active tab's recursive pane tree.
#[derive(Clone, Debug)]
pub struct PaneLeafSnapshot {
    pub leaf_id: i32,
    pub session_id: Option<i32>,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Snapshot of one split divider in the active tab's recursive pane tree.
#[derive(Clone, Debug)]
pub struct PaneDividerSnapshot {
    pub split_id: i32,
    /// 0 = horizontal split (left/right), 1 = vertical split (top/bottom).
    pub direction: i32,
    pub ratio: f32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Snapshot of the active tab's pane tree (selftest / diagnostics).
pub fn pane_tree_snapshot(inner: &Rc<RefCell<Inner>>) -> Option<PaneTreeSnapshot> {
    let st = inner.borrow();
    let idx = st.active_index()?;
    let panes = st.sessions[idx].panes.as_ref()?;
    let (leaves, dividers) = panes.root.layout();
    Some(PaneTreeSnapshot {
        leaves: leaves
            .into_iter()
            .map(|l| PaneLeafSnapshot {
                leaf_id: l.leaf_id,
                session_id: l.session_id,
                x: l.rect.x,
                y: l.rect.y,
                w: l.rect.w,
                h: l.rect.h,
            })
            .collect(),
        dividers: dividers
            .into_iter()
            .map(|d| PaneDividerSnapshot {
                split_id: d.split_id,
                direction: d.direction,
                ratio: d.ratio,
                x: d.x,
                y: d.y,
                w: d.w,
                h: d.h,
            })
            .collect(),
        active_leaf: panes.active_leaf,
        template: panes.root.to_template(),
    })
}

/// Snapshot of the active tab's recursive pane tree.
pub struct PaneTreeSnapshot {
    pub leaves: Vec<PaneLeafSnapshot>,
    pub dividers: Vec<PaneDividerSnapshot>,
    pub active_leaf: i32,
    pub template: PaneTemplate,
}

// ── graphics integration helpers (selftest / --gfx-test-frame preview) ─────

/// Add a real tab backed by a synthetic RDP/VNC graphics session (no remote
/// server). The session subscribes through the real AppService GfxHub, so
/// `Event::FrameUpdated` published on the service bus is encoded into JGF1,
/// queued in `GfxInbox`, composed by `FrameSurface` and presented as a Slint
/// `Image` exactly like a real remote session.
pub(crate) fn add_graphics_test_session(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    service_sid: &str,
    protocol: Protocol,
    name: &str,
) -> i32 {
    let mut st = inner.borrow_mut();
    st.next_tab_id += 1;
    let tab_id = st.next_tab_id;
    let s = Session {
        id: tab_id,
        service_sid: Some(service_sid.to_string()),
        service_profile_id: String::new(),
        pending_token: None,
        reconnect_attempts: 0,
        reconnect_due: None,
        reconnect_token: 0,
        error_dismissed: false,
        has_output: false,
        waiting_input: false,
        zmodem: terminal::ZmodemDetector::default(),
        colorizer: crate::colorize::SmartColorizer::default(),
        pane_secondary: false,
        panes: None,
        pane_template_checked: false,
        detached_window: None,
        name: name.to_string(),
        protocol,
        host: "10.0.0.5".into(),
        port: protocol.default_port(),
        username: "admin".into(),
        auth: AuthMethod::Password,
        domain: None,
        os: OsKind::guess(protocol),
        phase: Phase::Ready,
        error: None,
        files_open: false,
        right_panel: 0,
        file_path: "/".into(),
        file_filter: String::new(),
        file_show_hidden: true,
        file_follow_cwd: true,
        last_synced_cwd: String::new(),
        file_sort_mode: 0,
        file_view_tree: true,
        tree_selected: -1,
        tree_children: HashMap::new(),
        tree_expanded: HashSet::new(),
        tree_loading: HashSet::new(),
        tree_errors: HashMap::new(),
        tree_depths: HashMap::new(),
        tree_pending: HashMap::new(),
        cwd: "~".into(),
        output: Vec::new(),
        terminal: None,
        files: Vec::new(),
        files_loading: false,
        file_error: None,
        dir_request_token: 0,
        sudo_enabled: false,
        sudo_state: 0,
        auth_report: String::new(),
        smb_wmi: false,
        metrics: None,
        metrics_error: None,
        ai: AiChatState::default(),
        forwards: Vec::new(),
        forwards_loaded: false,
        forward_kind: 2,
        forward_listen: "0.0.0.0:1080".into(),
        forward_target: String::new(),
        host_targets: None,
        host_targets_loading: false,
        host_targets_error: None,
        host_targets_token: 0,
        host_targets_last: None,
        container_query: String::new(),
        custom_title: None,
    };
    st.sessions.push(s);
    st.active_sid = tab_id;
    st.page = 1;
    let idx = st.sessions.len() - 1;
    crate::graphics::on_session_ready(&mut st, idx);
    terminal::request_focus(&mut st);
    push_workspace(ui, &mut st);
    tab_id
}

/// Explicit preview hook used by `--gfx-test-frame` screenshot mode only.
pub fn inject_graphics_preview(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> i32 {
    add_graphics_test_session(ui, inner, "990001", Protocol::Rdp, "win-dc01（合成测试帧）")
}

/// Selftest helper: snapshot graphics state (surface size, image props, input state).
pub fn graphics_debug_info(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
) -> crate::graphics::GfxDebugInfo {
    let st = inner.borrow();
    crate::graphics::debug_info(ui, &st)
}

/// UI-thread snapshot of session state: (tab id, phase code, service sid, has_output).
pub fn session_status(inner: &Rc<RefCell<Inner>>) -> Vec<(i32, i32, Option<String>, bool)> {
    let st = inner.borrow();
    st.sessions
        .iter()
        .map(|s| {
            (
                s.id,
                s.phase.code(),
                s.service_sid.clone(),
                !s.output.is_empty(),
            )
        })
        .collect()
}

/// Latest AppSettings mirrored by the controller (includes non-UI fields).
pub fn current_app_settings(inner: &Rc<RefCell<Inner>>) -> AppSettings {
    inner.borrow().app_settings.clone()
}

/// Active metrics-watch session id (selftest assertions).
pub(crate) fn metrics_watch_for_test(inner: &Rc<RefCell<Inner>>) -> Option<String> {
    inner.borrow().metrics_watched.clone()
}

/// Show the queued startup notice (if any) once the UI is running.
pub fn show_startup_notice(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    let (text, tg) = {
        let mut st = inner.borrow_mut();
        (st.startup_notice.take(), st.toast_gen.clone())
    };
    if let Some(t) = text {
        notify(ui, &tg, t);
    }
}

/// Save the current window contents as a PNG (used by `--screenshot`).
pub fn save_snapshot(ui: &AppWindow, path: &str) -> Result<(), String> {
    let img = ui
        .window()
        .take_snapshot()
        .map_err(|e| format!("take_snapshot failed: {e}"))?;
    let file = std::fs::File::create(path).map_err(|e| format!("create {path}: {e}"))?;
    let mut encoder = png::Encoder::new(file, img.width(), img.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .map_err(|e| format!("png header: {e}"))?
        .write_image_data(img.as_bytes())
        .map_err(|e| format!("png data: {e}"))?;
    Ok(())
}

