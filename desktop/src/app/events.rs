// ── async / event handling ────────────────────────────────────────────────

/// 带「撤销」动作的 Toast：设置 Inner.toast_action_kind，由 toast-action 回调执行。
fn notify_action(
    ui: &AppWindow,
    st: &mut Inner,
    text: impl Into<SharedString>,
    action_label: &str,
    action_kind: i32,
    ttl_ms: u64,
) {
    st.toast_action_kind = action_kind;
    let gen = st.toast_gen.clone();
    notify_styled(ui, &gen, text, 0, action_label, action_kind, ttl_ms);
}

fn session_index_by_sid(st: &Inner, sid: &str) -> Option<usize> {
    st.sessions
        .iter()
        .position(|s| s.service_sid.as_deref() == Some(sid))
}

fn session_index_by_token(st: &Inner, token: u64) -> Option<usize> {
    st.sessions
        .iter()
        .position(|s| s.pending_token == Some(token) && s.phase == Phase::Connecting)
}

fn sid_owned_by_detached(sid: &str) -> bool {
    DETACHED_WINDOWS.with(|reg| {
        reg.borrow().iter().filter(|e| !e.closing).any(|e| {
            e.inner.try_borrow().ok().is_some_and(|st| {
                st.sessions
                    .iter()
                    .any(|s| s.service_sid.as_deref() == Some(sid))
            })
        })
    })
}

fn closed_tabs_contain_sid(st: &Inner, sid: &str) -> bool {
    st.closed_tabs.iter().any(|tab| {
        tab.primary.service_sid.as_deref() == Some(sid)
            || tab
                .secondary
                .iter()
                .any(|s| s.service_sid.as_deref() == Some(sid))
    })
}

/// Keep feeding output of tabs inside the 8s undo window so a restored tab has
/// every byte (instead of losing output into the unbound orphan cache).
fn feed_closed_tab_output(st: &mut Inner, sid: &str, bytes: &[u8]) -> bool {
    for tab in st.closed_tabs.iter_mut() {
        let sess = if tab.primary.service_sid.as_deref() == Some(sid) {
            Some(&mut tab.primary)
        } else {
            tab.secondary
                .iter_mut()
                .find(|s| s.service_sid.as_deref() == Some(sid))
        };
        if let Some(sess) = sess {
            append_output(&mut sess.output, bytes);
            let display = sess.colorizer.feed(bytes);
            if let Some(term) = &sess.terminal {
                term.borrow_mut().feed(&display);
            }
            sess.has_output = true;
            return true;
        }
    }
    false
}

/// Initialize the file panel contents once a session becomes ready.
fn init_session_files(st: &mut Inner, idx: usize) {
    let backend = st.backend.clone();
    let protocol = st.sessions[idx].protocol;
    let sid = st.sessions[idx].service_sid.clone();
    {
        let s = &mut st.sessions[idx];
        s.tree_children.clear();
        s.tree_expanded.clear();
        s.tree_loading.clear();
        s.tree_errors.clear();
        s.tree_depths.clear();
        s.tree_pending.clear();
    }
    match protocol {
        Protocol::Local => {
            let path = st.sessions[idx].file_path.clone();
            let (items, err) = match local_entries(&backend, &path) {
                Ok(items) => (items, None),
                Err(e) => (Vec::new(), Some(e)),
            };
            let s = &mut st.sessions[idx];
            s.files_loading = false;
            s.file_error = err;
            s.tree_selected = -1;
            s.dir_request_token = 0;
            s.tree_children.insert(path, items);
            rebuild_tree_files(s);
        }
        Protocol::Ssh | Protocol::Ftp | Protocol::Smb => {
            let path = {
                let s = &mut st.sessions[idx];
                s.files_loading = true;
                s.file_error = None;
                s.tree_selected = -1;
                if s.file_path.is_empty() {
                    s.file_path = "/".into();
                }
                s.file_path.clone()
            };
            match sid {
                Some(sid) => {
                    let token = st.backend.next_token();
                    st.sessions[idx].dir_request_token = token;
                    st.backend.spawn_list_dir(sid, path, token, protocol);
                }
                None => {
                    let s = &mut st.sessions[idx];
                    s.files_loading = false;
                    s.file_error = Some("会话尚未就绪，无法列出目录".into());
                }
            }
        }
        _ => {}
    }
}

/// Kick off (or force-refresh) auto-discovery of containers / hidden shells for
/// the given SSH session. Returns true when a request was actually launched.
fn request_host_targets(st: &mut Inner, idx: usize, force: bool) -> bool {
    let Some(s) = st.sessions.get(idx) else {
        return false;
    };
    if s.protocol != Protocol::Ssh || s.phase != Phase::Ready {
        return false;
    }
    let Some(sid) = s.service_sid.clone() else {
        return false;
    };
    if !force && s.host_targets_loading {
        return false;
    }
    if !force && s.host_targets_last.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
        return false;
    }
    let token = st.backend.next_token();
    let s = &mut st.sessions[idx];
    s.host_targets_token = token;
    s.host_targets_loading = true;
    s.host_targets_error = None;
    s.host_targets_last = Some(Instant::now());
    st.backend.spawn_discover_host_targets(token, sid);
    true
}

/// 将服务端认证报告压缩为脱敏摘要（去除控制字符、常见密钥/密码片段与超长内容）。
fn sanitize_auth_report(method: &str, detail: &str) -> String {
    let clean_method: String = method
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(24)
        .collect();
    let mut tokens: Vec<String> = Vec::new();
    for raw in detail.split_whitespace() {
        let token: String = raw.chars().filter(|c| !c.is_control()).collect();
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        let sensitive = lower.contains("password")
            || lower.contains("passwd")
            || lower.contains("passphrase")
            || lower.contains("secret")
            || lower.contains("token")
            || lower.contains("privatekey")
            || lower.contains("private_key")
            || (lower.contains("pass=") || lower.contains("pwd=") || lower.contains("key="));
        let shown = if sensitive {
            let key = token
                .split(['=', ':'])
                .next()
                .unwrap_or("secret")
                .chars()
                .take(24)
                .collect::<String>();
            format!("{key}=***")
        } else {
            token
        };
        tokens.push(shown);
    }
    let mut joined = tokens.join(" ");
    if joined.chars().count() > 72 {
        joined = joined.chars().take(72).collect::<String>() + "…";
    }
    if clean_method.is_empty() && joined.is_empty() {
        "认证成功".to_string()
    } else if joined.is_empty() {
        format!("认证 · {clean_method}")
    } else if clean_method.is_empty() {
        format!("认证 · {joined}")
    } else {
        format!("认证 · {clean_method} · {joined}")
    }
}

fn handle_ui_event(
    ui: &AppWindow,
    st: &mut Inner,
    ev: UiEvent,
    toasts: &mut Vec<String>,
    need_home: &mut bool,
    need_ws: &mut bool,
) {
    match ev {
        UiEvent::ProfilesChanged => {
            *need_home = true;
        }
        UiEvent::SettingsChanged => {
            // 服务端（如 MCP update_settings）修改设置后重新加载并应用主题/终端/MCP 等。
            refresh_settings_after_vault_change(ui, st, false);
        }
        UiEvent::SessionSnapshot { mut sessions } => {
            // 事件总线滞后后的对账：先用运行时快照补齐 SessionReady/SessionState，
            // 再把「已就绪但快照中不存在」的会话标记为断开（连接中不打断）。
            // 每个窗口只处理自己的会话：主窗口忽略独立窗口/已关闭标签的 sid，
            // 独立窗口只对账自己已持有的 sid（不能凭快照新建标签）。
            if st.detached_window_id.is_some() {
                sessions.retain(|e| session_index_by_sid(st, &e.session_id).is_some());
            } else {
                sessions.retain(|e| {
                    !sid_owned_by_detached(&e.session_id)
                        && !closed_tabs_contain_sid(st, &e.session_id)
                });
            }
            let known: HashSet<String> = sessions.iter().map(|e| e.session_id.clone()).collect();
            let missing: Vec<String> = st
                .sessions
                .iter()
                .filter(|s| s.phase == Phase::Ready)
                .filter_map(|s| s.service_sid.clone())
                .filter(|sid| !known.contains(sid))
                .collect();
            for sid in missing {
                handle_ui_event(
                    ui,
                    st,
                    UiEvent::SessionState {
                        session_id: sid,
                        state: "disconnected".into(),
                    },
                    toasts,
                    need_home,
                    need_ws,
                );
            }
            for entry in sessions {
                handle_ui_event(
                    ui,
                    st,
                    UiEvent::SessionReady {
                        session_id: entry.session_id.clone(),
                        profile_id: Some(entry.profile_id),
                        service_tab_id: None,
                    },
                    toasts,
                    need_home,
                    need_ws,
                );
                handle_ui_event(
                    ui,
                    st,
                    UiEvent::SessionState {
                        session_id: entry.session_id,
                        state: entry.state,
                    },
                    toasts,
                    need_home,
                    need_ws,
                );
            }
        }
        UiEvent::ServerAudit { token, result } => {
            if token == st.server_mod_token && st.server_mod_open {
                st.server_mod_token = 0;
                ui.set_sm_loading(false);
                match result {
                    Ok(dto) => {
                        st.server_mod_loaded = true;
                        ui.set_sm_error("".into());
                        push_server_audit_ui(ui, st, &dto);
                    }
                    Err(e) => {
                        st.server_mod_loaded = false;
                        ui.set_sm_error(format!("查询失败：{e}").into());
                    }
                }
            }
        }
        UiEvent::ServerModifyDone {
            token,
            action,
            result,
        } => {
            if token == st.server_mod_token && st.server_mod_open {
                st.server_mod_token = 0;
                st.server_mod_busy = false;
                st.server_mod_last = Some((action.clone(), result.is_ok()));
                ui.set_sm_busy(false);
                match result {
                    Ok(detail) => {
                        ui.set_sm_result(
                            format!("{} 完成：{detail}", server_mod_action_label(&action)).into(),
                        );
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("{}：{detail}", server_mod_action_label(&action)),
                        );
                    }
                    Err(e) => {
                        ui.set_sm_error(
                            format!("{} 失败：{e}", server_mod_action_label(&action)).into(),
                        );
                    }
                }
                // 保存/去除只改本地日志或目标登录记录，不改变当前登录信息展示，无需重查。
                if action != "save_login" && action != "remove_current_login" {
                    request_server_audit(ui, st);
                }
            }
        }
        UiEvent::AgentIdentities { token, result } => {
            if token == st.editor_agent_token {
                st.editor_agent_token = 0;
                st.editor_agent_loading = false;
                match result {
                    Ok(ids) => {
                        st.editor_agent_ids = ids;
                        st.editor_agent_error.clear();
                    }
                    Err(e) => {
                        st.editor_agent_ids.clear();
                        st.editor_agent_error = e;
                    }
                }
                push_editor_agent_ui(ui, st);
            }
        }
        UiEvent::ConnectionTestDone { token, result } => {
            if token != 0 && token == st.editor_test_token {
                let same_form = editor_test_signature(ui, st) == st.editor_test_sig;
                st.editor_test_token = 0;
                st.editor_test_sig.clear();
                ui.set_ed_test_busy(false);
                if !same_form {
                    // 表单关键字段已变化：忽略迟到结果并保持状态为空。
                    ui.set_ed_test_status("".into());
                    ui.set_ed_test_logs("".into());
                } else {
                    match result {
                        Ok(r) => {
                            let mark = if r.ok { "✓" } else { "✗" };
                            ui.set_ed_test_status(
                                format!("{mark} {}（{} ms）", r.message, r.latency_ms).into(),
                            );
                            ui.set_ed_test_logs(r.logs.join("\n").into());
                        }
                        Err(e) => {
                            ui.set_ed_test_status(format!("✗ 测试连接失败：{e}").into());
                            ui.set_ed_test_logs("".into());
                        }
                    }
                }
            }
        }
        UiEvent::ReconnectDone {
            token,
            tab_id,
            result,
        } => {
            if let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) {
                if st.sessions[idx].reconnect_token == token && token != 0 {
                    st.sessions[idx].reconnect_token = 0;
                    match result {
                        Ok(sid) => {
                            let already_ready = st.sessions[idx].phase == Phase::Ready
                                && st.sessions[idx].service_sid.as_deref() == Some(sid.as_str());
                            if !already_ready {
                                // Reconnect succeeded; reuse the same SID/label/buffer.
                                // SessionReady will finalize the state/notification.
                                st.sessions[idx].phase = Phase::Connecting;
                                st.sessions[idx].service_sid = Some(sid.clone());
                            }
                            st.sessions[idx].error = None;
                            st.sessions[idx].error_dismissed = false;
                            st.sessions[idx].reconnect_attempts = 0;
                            st.sessions[idx].reconnect_due = None;
                            push_workspace(ui, st);
                        }
                        Err(e) => {
                            let attempt = st.sessions[idx].reconnect_attempts.max(1);
                            st.sessions[idx].phase = Phase::Connecting;
                            st.sessions[idx].error = Some(format!(
                                "第 {attempt}/{} 次自动重连失败：{e}",
                                SSH_RECONNECT_BACKOFF_MS.len()
                            ));
                            st.sessions[idx].error_dismissed = false;
                            if !schedule_ssh_auto_reconnect(ui, st, idx) {
                                push_workspace(ui, st);
                            }
                        }
                    }
                }
            }
        }
        UiEvent::HostTargets {
            token,
            session_id,
            result,
        } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                if st.sessions[idx].host_targets_token == token && token != 0 {
                    let s = &mut st.sessions[idx];
                    s.host_targets_loading = false;
                    match result {
                        Ok(targets) => {
                            s.host_targets = Some(targets);
                            s.host_targets_error = None;
                        }
                        Err(e) => {
                            s.host_targets_error = Some(e);
                        }
                    }
                    *need_ws = true;
                }
            }
        }
        UiEvent::HostTargetsAction {
            token: _,
            session_id,
            action_label,
            container_name,
            result,
        } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                match result {
                    Ok(()) => toasts.push(format!("已{action_label} {container_name}")),
                    Err(e) => toasts.push(format!("{action_label} {container_name} 失败：{e}")),
                }
                let _ = request_host_targets(st, idx, true);
                *need_ws = true;
            }
        }
        UiEvent::SessionReady {
            session_id,
            profile_id,
            ..
        } => {
            let pid = profile_id.clone();
            // 1) In-place reconnect/reattach: the service reuses the same SID.
            //    Match by SID first so a reconnect never creates a second tab and
            //    never splits output between two labels.
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                let already_ready = st.sessions[idx].phase == Phase::Ready
                    && st.sessions[idx].pending_token.is_none()
                    && st.sessions[idx].reconnect_token == 0;
                if !already_ready {
                    let orphan = st.orphan_output.remove(&session_id).unwrap_or_default();
                    let was_auto = st.sessions[idx].reconnect_attempts > 0;
                    {
                        let s = &mut st.sessions[idx];
                        s.phase = Phase::Ready;
                        s.service_sid = Some(session_id.clone());
                        s.pending_token = None;
                        s.reconnect_due = None;
                        s.reconnect_attempts = 0;
                        s.reconnect_token = 0;
                        s.error = None;
                        s.error_dismissed = false;
                        s.has_output = false;
                        s.waiting_input = false;
                        // SSH 就地重连：重置可能残留的 TUI 备用屏幕/鼠标捕获/隐藏光标模式，
                        // 防止在 vim/htop/tmux 中断线重连后新 shell 无法正常交互。
                        if let Some(term) = &s.terminal {
                            term.borrow_mut().reset_stale_modes();
                        }
                        s.zmodem.reset();
                        s.cwd = "~".into();
                        s.metrics = None;
                        s.metrics_error = None;
                        s.forwards.clear();
                        s.forwards_loaded = false;
                        s.host_targets = None;
                        s.host_targets_loading = false;
                        s.host_targets_error = None;
                        s.host_targets_token = 0;
                        s.host_targets_last = None;
                        if !orphan.is_empty() {
                            append_output(&mut s.output, &orphan);
                        }
                        if let Some(p) = pid.as_deref() {
                            s.service_profile_id = p.to_string();
                        }
                    }
                    if let Some(p) = pid.as_deref() {
                        if let Some(conn) = st.model.find_by_service_id(p).cloned() {
                            let s = &mut st.sessions[idx];
                            if s.custom_title.is_none() {
                                s.name = conn.name;
                            }
                            s.protocol = conn.protocol;
                            s.host = conn.host;
                            s.port = conn.port;
                            s.username = conn.username;
                            s.auth = conn.auth;
                            s.domain = conn.domain;
                            s.os = conn.os;
                        }
                    }
                    // Keep the existing terminal buffer and pane tree; refit/resize
                    // the fresh PTY with the current view geometry.
                    terminal::ensure_terminal(st, idx, Some(orphan));
                    let tab_id = st.sessions[idx].id;
                    terminal::reset_session_pty_state(st, tab_id);
                    crate::graphics::on_session_ready(st, idx);
                    if st.is_focused_visible_session(idx) {
                        terminal::request_focus(st);
                        if let Some(sid) = st.sessions[idx].service_sid.clone() {
                            st.backend.spawn_set_active(Some(sid));
                        }
                    }
                    init_session_files(st, idx);
                    if !st.container_window {
                        let _ = request_host_targets(st, idx, false);
                    }
                    *need_home = true;
                    if let Some(p) = pid.as_deref() {
                        let _ = st.backend.service().mark_profile_used(p);
                    }
                    if st.sessions[idx].protocol == Protocol::Ssh {
                        let name = st.sessions[idx].name.clone();
                        notify(
                            ui,
                            &st.toast_gen,
                            format!(
                                "SSH 会话「{name}」{}",
                                if was_auto { "已自动重连" } else { "已重新连接" }
                            ),
                        );
                    }
                    *need_ws = true;
                }
            } else if closed_tabs_contain_sid(st, &session_id) || sid_owned_by_detached(&session_id) {
                // Late SessionReady for a closed tab / another window's detached
                // session: never resurrect a label or steal it into the main window.
            } else {
                let mut target = st.sessions.iter().position(|s| {
                    s.service_sid.is_none()
                        && s.pending_token.is_some()
                        && pid.as_deref().is_some_and(|p| s.service_profile_id == p)
                });
                if target.is_none() {
                    // `new_local_session` picks the first LOCAL profile itself; match
                    // any pending local tab if the resolved profile is LOCAL.
                    let resolved_local = pid
                        .as_deref()
                        .and_then(|p| st.model.find_by_service_id(p))
                        .is_some_and(|c| c.protocol == Protocol::Local);
                    if resolved_local {
                        target = st.sessions.iter().position(|s| {
                            s.service_sid.is_none()
                                && s.pending_token.is_some()
                                && s.protocol == Protocol::Local
                        });
                    }
                }
                if let Some(idx) = target {
                    let orphan = st.orphan_output.remove(&session_id).unwrap_or_default();
                    {
                        let s = &mut st.sessions[idx];
                        s.phase = Phase::Ready;
                        s.service_sid = Some(session_id.clone());
                        s.pending_token = None;
                        s.reconnect_due = None;
                        s.reconnect_attempts = 0;
                        s.reconnect_token = 0;
                        s.error = None;
                        s.error_dismissed = false;
                        s.has_output = false;
                        s.waiting_input = false;
                        // SSH 就地重连：重置可能残留的 TUI 备用屏幕/鼠标捕获/隐藏光标模式，
                        // 防止在 vim/htop/tmux 中断线重连后新 shell 无法正常交互。
                        if let Some(term) = &s.terminal {
                            term.borrow_mut().reset_stale_modes();
                        }
                        s.zmodem.reset();
                        s.cwd = "~".into();
                        s.metrics = None;
                        s.metrics_error = None;
                        s.forwards.clear();
                        s.forwards_loaded = false;
                        s.host_targets = None;
                        s.host_targets_loading = false;
                        s.host_targets_error = None;
                        s.host_targets_token = 0;
                        s.host_targets_last = None;
                        if !orphan.is_empty() {
                            append_output(&mut s.output, &orphan);
                        }
                        if let Some(p) = pid.as_deref() {
                            s.service_profile_id = p.to_string();
                        }
                    }
                    if let Some(p) = pid.as_deref() {
                        let w = profile_smb_wmi(&st.backend, p);
                        st.sessions[idx].smb_wmi = w;
                    }
                    if let Some(report) = st.pending_auth_reports.remove(&session_id) {
                        st.sessions[idx].auth_report = report;
                    }
                    // Refresh display fields from the authoritative profile (local
                    // sessions may have resolved a different LOCAL profile id).
                    if let Some(p) = pid.as_deref() {
                        if let Some(conn) = st.model.find_by_service_id(p).cloned() {
                            let s = &mut st.sessions[idx];
                            if s.custom_title.is_none() {
                                s.name = conn.name;
                            }
                            s.protocol = conn.protocol;
                            s.host = conn.host;
                            s.port = conn.port;
                            s.username = conn.username;
                            s.auth = conn.auth;
                            s.domain = conn.domain;
                            s.os = conn.os;
                        }
                    }
                    if !st.sessions[idx].pane_secondary {
                        apply_pane_template_for_new_session(st, idx);
                    }
                    terminal::ensure_terminal(st, idx, Some(orphan));
                    crate::graphics::on_session_ready(st, idx);
                    if st.is_focused_visible_session(idx) {
                        terminal::request_focus(st);
                        if let Some(sid) = st.sessions[idx].service_sid.clone() {
                            st.backend.spawn_set_active(Some(sid));
                        }
                    }
                    init_session_files(st, idx);
                    if !st.container_window {
                        let _ = request_host_targets(st, idx, false);
                    }
                    *need_home = true;
                    if let Some(p) = pid.as_deref() {
                        let _ = st.backend.service().mark_profile_used(p);
                    }
                    *need_ws = true;
                } else {
                    // A pending tab that was closed before SessionReady: close the
                    // orphaned session instead of opening a new tab.
                    let resolved_proto = pid
                        .as_deref()
                        .and_then(|p| st.model.find_by_service_id(p))
                        .map(|c| c.protocol);
                    let cancelled_idx = st.cancelled_pending.iter().position(|c| {
                        let by_id = match (&c.profile_id, pid.as_deref()) {
                            (Some(a), Some(b)) => !a.is_empty() && a == b,
                            _ => false,
                        };
                        by_id
                            || (c.protocol == Protocol::Local
                                && resolved_proto == Some(Protocol::Local))
                    });
                    if let Some(ci) = cancelled_idx {
                        st.cancelled_pending.remove(ci);
                        st.backend.spawn_close_session(session_id);
                    } else {
                        // Externally started / reattached session: open a real tab.
                        let smb_wmi = profile_smb_wmi(&st.backend, pid.as_deref().unwrap_or(""));
                        let conn = pid
                            .as_deref()
                            .and_then(|p| st.model.find_by_service_id(p))
                            .cloned();
                        st.next_tab_id += 1;
                        let tab_id = st.next_tab_id;
                        let mut s = match &conn {
                            Some(c) => new_session_from_conn(tab_id, 0, c),
                            None => new_local_pending(tab_id, 0, None),
                        };
                        s.phase = Phase::Ready;
                        s.service_sid = Some(session_id.clone());
                        s.pending_token = None;
                        s.service_profile_id = pid.clone().unwrap_or_default();
                        s.smb_wmi = smb_wmi;
                        if let Some(report) = st.pending_auth_reports.remove(&session_id) {
                            s.auth_report = report;
                        }
                        s.metrics = None;
                        s.metrics_error = None;
                        s.forwards_loaded = false;
                        let orphan = st.orphan_output.remove(&session_id).unwrap_or_default();
                        if !orphan.is_empty() {
                            append_output(&mut s.output, &orphan);
                        }
                        st.sessions.push(s);
                        let idx = st.sessions.len() - 1;
                        terminal::ensure_terminal(st, idx, Some(orphan));
                        crate::graphics::on_session_ready(st, idx);
                        init_session_files(st, idx);
                        if !st.container_window {
                            let _ = request_host_targets(st, idx, false);
                        }
                        st.active_sid = tab_id;
                        st.page = 1;
                        terminal::request_focus(st);
                        st.backend.spawn_set_active(Some(session_id));
                        *need_ws = true;
                        *need_home = true;
                    }
                }
            }
        }
        UiEvent::SessionState { session_id, state } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                let prev = st.sessions[idx].phase;
                match state.as_str() {
                    "failed" => {
                        if prev != Phase::Failed {
                            let s = &mut st.sessions[idx];
                            s.phase = Phase::Failed;
                            s.pending_token = None;
                            s.reconnect_token = 0;
                            s.reconnect_due = None;
                            s.error_dismissed = false;
                            if s.error.is_none() {
                                s.error = Some("连接失败（握手或认证未完成）".into());
                            }
                            toasts.push(format!("连接失败：{}", s.name));
                            *need_ws = true;
                        }
                    }
                    "disconnected" => {
                        // During an in-place reconnect the runtime closes the old
                        // session before reusing the SID; don't treat that transient
                        // disconnect as a network drop or schedule a second reconnect.
                        if st.sessions[idx].reconnect_token != 0 && prev != Phase::Ready {
                            crate::graphics::on_session_state(st, &session_id, &state);
                            return;
                        }
                        if prev != Phase::Disconnected {
                            let (name, auto_ssh, is_rdp) = {
                                let s = &mut st.sessions[idx];
                                s.phase = Phase::Disconnected;
                                s.pending_token = None;
                                s.error_dismissed = false;
                                s.error = Some(if s.protocol == Protocol::Rdp {
                                    "RDP 连接已断开，可点击「重连」按钮恢复会话".into()
                                } else {
                                    "会话已断开".into()
                                });
                                let auto_ssh = s.protocol == Protocol::Ssh
                                    && !s.service_profile_id.is_empty()
                                    && prev == Phase::Ready;
                                (s.name.clone(), auto_ssh, s.protocol == Protocol::Rdp)
                            };
                            if auto_ssh {
                                if !schedule_ssh_auto_reconnect(ui, st, idx) {
                                    toasts.push(format!("会话「{name}」已断开"));
                                } else {
                                    toasts.push(format!(
                                        "SSH 会话「{name}」因网络波动断开，正在自动重连…"
                                    ));
                                }
                            } else if is_rdp {
                                toasts
                                    .push(format!("RDP 会话「{name}」连接已断开，可点击重连恢复"));
                            } else {
                                toasts.push(format!("会话「{name}」已断开"));
                            }
                            *need_ws = true;
                        }
                    }
                    "active" | "ready" if prev == Phase::Connecting => {
                        // SessionReady is the authoritative signal that a service
                        // SID is bound; keep the tab Connecting until then so the
                        // SessionReady handler still finds this pending tab.
                        if st.sessions[idx].service_sid.is_some() {
                            st.sessions[idx].phase = Phase::Ready;
                            *need_ws = true;
                        }
                    }
                    _ => {}
                }
            }
            crate::graphics::on_session_state(st, &session_id, &state);
        }
        UiEvent::TerminalOutput { session_id, bytes } => {
            if session_index_by_sid(st, &session_id).is_some() {
                terminal::feed_output(st, &session_id, &bytes);
                st.terminal_dirty = true;
            } else if feed_closed_tab_output(st, &session_id, &bytes) {
                st.terminal_dirty = true;
            } else if !sid_owned_by_detached(&session_id) {
                // Preserve bytes (including split escape sequences) until the
                // matching SessionReady event arrives and replays this buffer in
                // order. Bounded per session and overall so a stale/unknown SID
                // cannot grow memory without limit.
                const ORPHAN_PER_SESSION_LIMIT: usize = 256 * 1024;
                const ORPHAN_MAX_SESSIONS: usize = 64;
                if st.orphan_output.len() >= ORPHAN_MAX_SESSIONS
                    && !st.orphan_output.contains_key(&session_id)
                {
                    if let Some(key) = st.orphan_output.keys().next().cloned() {
                        st.orphan_output.remove(&key);
                    }
                }
                let buf = st.orphan_output.entry(session_id).or_default();
                buf.extend_from_slice(&bytes);
                if buf.len() > ORPHAN_PER_SESSION_LIMIT {
                    let drop_n = buf.len() - ORPHAN_PER_SESSION_LIMIT;
                    buf.drain(..drop_n);
                }
            }
        }
        UiEvent::ShellCwd { session_id, path } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                st.sessions[idx].cwd = path.clone();
                let is_abs = path.starts_with('/')
                    || (path.len() >= 2 && path.as_bytes()[1] == b':');
                let is_active = Some(idx) == st.active_index();
                let editing_path = is_active && st.file_path_input_focused;
                let should_sync = st.sessions[idx].file_follow_cwd
                    && !editing_path
                    && is_abs
                    && matches!(st.sessions[idx].protocol, Protocol::Ssh | Protocol::Local)
                    && st.sessions[idx].last_synced_cwd != path
                    && file_operation_target_dir(&st.sessions[idx]) != path;
                if should_sync {
                    st.sessions[idx].last_synced_cwd = path.clone();
                    if is_active {
                        let target = path;
                        defer_ui_action(st, move |ui| ui.invoke_file_path_commit(target.into()));
                    } else if matches!(st.sessions[idx].protocol, Protocol::Ssh | Protocol::Local) {
                        load_dir_for_index(ui, st, idx, Some(path));
                    }
                }
                if Some(idx) == st.active_index() {
                    *need_ws = true;
                }
            }
        }
        UiEvent::DirListing {
            session_id,
            request_id: _,
            client_token,
            path: _,
            entries,
        } => {
            let idx = session_id
                .as_deref()
                .and_then(|sid| session_index_by_sid(st, sid));
            if let Some(idx) = idx {
                let proto = st.sessions[idx].protocol;
                if matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
                    let is_root =
                        client_token != 0 && st.sessions[idx].dir_request_token == client_token;
                    if is_root {
                        let s = &mut st.sessions[idx];
                        let items: Vec<FileItem> =
                            entries.into_iter().map(dir_entry_to_item).collect();
                        let root = s.file_path.clone();
                        s.tree_children.insert(root, items);
                        s.files_loading = false;
                        s.file_error = None;
                        s.tree_selected = -1;
                        s.dir_request_token = 0;
                        rebuild_tree_files(s);
                        *need_ws = true;
                    } else if let Some(tree_path) =
                        st.sessions[idx].tree_pending.remove(&client_token)
                    {
                        let items: Vec<FileItem> =
                            entries.into_iter().map(dir_entry_to_item).collect();
                        let s = &mut st.sessions[idx];
                        s.tree_loading.remove(&tree_path);
                        s.tree_errors.remove(&tree_path);
                        let is_cwd_parent = s.file_follow_cwd
                            && s.file_view_tree
                            && !s.last_synced_cwd.is_empty()
                            && parent_path(proto, &s.last_synced_cwd) == tree_path;
                        s.tree_children.insert(tree_path, items);
                        rebuild_tree_files(s);
                        if is_cwd_parent {
                            let target = s.last_synced_cwd.clone();
                            if let Some(pos) = s.files.iter().position(|f| f.path == target) {
                                s.tree_selected = pos as i32;
                                if Some(idx) == st.active_index() {
                                    ui.set_ws_file_reveal_index(pos as i32);
                                    ui.set_ws_file_reveal_tick(
                                        ui.get_ws_file_reveal_tick().wrapping_add(1),
                                    );
                                }
                            }
                        }
                        *need_ws = true;
                    }
                }
            }
        }
        UiEvent::DirListFailed {
            session_id,
            client_token,
            path: _,
            message,
        } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                let is_root =
                    client_token != 0 && st.sessions[idx].dir_request_token == client_token;
                if is_root {
                    let s = &mut st.sessions[idx];
                    s.files_loading = false;
                    s.files.clear();
                    s.tree_selected = -1;
                    s.file_error = Some(message.clone());
                    s.dir_request_token = 0;
                    toasts.push(format!("列目录失败：{message}"));
                    *need_ws = true;
                } else if let Some(tree_path) = st.sessions[idx].tree_pending.remove(&client_token)
                {
                    let s = &mut st.sessions[idx];
                    s.tree_loading.remove(&tree_path);
                    s.tree_errors.insert(tree_path.clone(), message.clone());
                    s.tree_expanded.remove(&tree_path);
                    rebuild_tree_files(s);
                    toasts.push(format!("展开目录失败：{message}"));
                    *need_ws = true;
                }
            }
        }
        UiEvent::FileContent { token, job, result } => {
            let _ = job;
            let mut touched = false;
            if let Some(ed) = st.file_editor.as_mut() {
                if ed.load_token == token {
                    ed.loading = false;
                    match result {
                        Ok(FileContentData {
                            content,
                            binary,
                            size,
                        }) => {
                            ed.binary = binary;
                            ed.size = size;
                            ed.error = None;
                            if binary {
                                ed.content.clear();
                                ed.saved_content.clear();
                            } else {
                                ed.content = content;
                                ed.saved_content = ed.content.clone();
                            }
                        }
                        Err(e) => {
                            ed.error = Some(format!("读取失败：{e}"));
                            ed.content.clear();
                            ed.saved_content.clear();
                            toasts.push(format!("读取文件失败：{e}"));
                        }
                    }
                    touched = true;
                }
            }
            if touched {
                push_file_editor(ui, st);
            }
        }
        UiEvent::FileInspected { token, result } => {
            let auto_json = st.auto_json_tree;
            st.auto_json_tree = false;
            let mut touched = false;
            if let Some(ed) = st.file_editor.as_mut() {
                if ed.load_token == token {
                    ed.loading = false;
                    match result {
                        Ok(dto) => {
                            apply_inspect_result(ed, dto);
                            if auto_json && ed.kind == "text" {
                                if let Some(v) = parse_json_lenient(&ed.content) {
                                    ed.json_tree = true;
                                    ed.json_expanded.insert("$".into());
                                    json_collect_default_expanded(
                                        &v,
                                        "$",
                                        0,
                                        &mut ed.json_expanded,
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            ed.error = Some(format!("读取失败：{e}"));
                            ed.content.clear();
                            ed.saved_content.clear();
                            ed.kind = "text".into();
                            toasts.push(format!("读取文件失败：{e}"));
                        }
                    }
                    touched = true;
                }
            }
            if touched {
                push_file_editor(ui, st);
            }
        }
        UiEvent::FileDone { token, job, result } => {
            if matches!(job, FileJob::WriteFile { .. }) && !st.pending_file_ops.contains_key(&token)
            {
                let mut touched = false;
                if let Some(ed) = st.file_editor.as_mut() {
                    if ed.save_token == token {
                        ed.saving = false;
                        match &result {
                            Ok(_) => {
                                if let FileJob::WriteFile { content, .. } = &job {
                                    ed.saved_content = content.clone();
                                    ed.render_content = if ed.lang == "md" {
                                        render_markdown_preview(content)
                                    } else if ed.csv_preview {
                                        render_csv_table(
                                            content,
                                            if ed.lang == "tsv" { '\t' } else { ',' },
                                        )
                                    } else {
                                        render_editor_content(content)
                                    };
                                    ed.highlight_content = render_code_numbered(content);
                                    if ed.lang == "svg" {
                                        ed.preview_image = svg_preview_image(content);
                                        ed.svg_preview = ed.preview_image.is_some();
                                    }
                                }
                                ed.error = None;
                                toasts.push(format!("已保存：{}", ed.name));
                            }
                            Err(e) => {
                                ed.error = Some(format!("保存失败：{e}"));
                                toasts.push(format!("保存失败：{e}"));
                            }
                        }
                        touched = true;
                    }
                }
                if touched {
                    push_file_editor(ui, st);
                }
            } else {
                let transfer_job = matches!(
                    job,
                    FileJob::Upload { .. }
                        | FileJob::Download { .. }
                        | FileJob::TransferAction { .. }
                        | FileJob::ClearTransfers
                );
                let label = job.label();
                let pending = st.pending_file_ops.remove(&token);
                match result {
                    Ok(msg) => {
                        let text = if msg.is_empty() {
                            format!("{label}成功")
                        } else {
                            format!("{label}：{msg}")
                        };
                        toasts.push(text);
                        if let Some(p) = pending {
                            if p.refresh_dir {
                                if let Some(tab_id) = p.tab_id {
                                    refresh_dir_for_tab(ui, st, tab_id, None);
                                    *need_ws = true;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        toasts.push(format!("{label}失败：{e}"));
                        if let Some(p) = pending {
                            if let Some(tab_id) = p.tab_id {
                                if let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) {
                                    st.sessions[idx].file_error = Some(format!("{label}失败：{e}"));
                                    if st.sessions[idx].id == st.active_sid {
                                        push_file_panel(ui, st);
                                    }
                                    *need_ws = true;
                                }
                            }
                        }
                    }
                }
                if transfer_job {
                    st.transfers_dirty = true;
                    refresh_transfers_ui(ui, st);
                    st.transfers_last_ui = Instant::now();
                    if st.page == 1 {
                        *need_ws = true;
                    }
                }
            }
        }
        UiEvent::SudoState {
            session_id,
            state,
            detail,
        } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                if st.sessions[idx].protocol == Protocol::Ssh {
                    let enabled = state.eq_ignore_ascii_case("enabled");
                    st.sessions[idx].sudo_enabled = enabled;
                    st.sessions[idx].sudo_state = if enabled {
                        1
                    } else if state.eq_ignore_ascii_case("disabled") {
                        2
                    } else {
                        3
                    };
                    if enabled {
                        toasts.push(if detail.is_empty() {
                            "SUDO 提权已开启".to_string()
                        } else {
                            format!("SUDO 提权已开启：{detail}")
                        });
                    } else {
                        toasts.push(if detail.is_empty() {
                            "SUDO 提权未开启".to_string()
                        } else {
                            format!("SUDO 提权未开启：{detail}")
                        });
                    }
                    *need_ws = true;
                }
            }
        }
        UiEvent::AuthReport {
            session_id,
            method,
            detail,
        } => {
            let summary = sanitize_auth_report(&method, &detail);
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                st.sessions[idx].auth_report = summary;
                if Some(idx) == st.active_index() {
                    *need_ws = true;
                }
            } else {
                // 认证报告通常先于 SessionReady 发布：按 SID 暂存，会话绑定后回填。
                st.pending_auth_reports.insert(session_id, summary);
            }
        }
        UiEvent::Transfer { .. } => {
            st.transfers_dirty = true;
        }
        UiEvent::RdpClipboard { session_id, text } => {
            crate::graphics::on_remote_clipboard(st, &session_id, &text);
        }
        UiEvent::RdpFiles {
            session_id,
            dir,
            files,
            copied,
            error,
        } => {
            // Only report for a session this UI actually knows (avoid stale/cross-session toasts).
            if session_index_by_sid(st, &session_id).is_some() {
                let msg = crate::graphics::on_remote_files(
                    st,
                    &session_id,
                    &dir,
                    &files,
                    copied,
                    error.as_deref(),
                );
                let kind = crate::graphics::received_files_open_dir_action_kind(st);
                if kind != 0 {
                    st.pending_action_toasts.push(PendingActionToast {
                        text: msg,
                        action_label: "打开目录".into(),
                        action_kind: kind,
                        ttl_ms: 10_000,
                    });
                } else {
                    toasts.push(msg);
                }
            } else {
                eprintln!(
                    "[gfx] 忽略未知会话 {session_id} 的远端文件剪贴板事件（{} 项，目录 {dir}）",
                    files.len()
                );
            }
        }
        UiEvent::Metrics { sid, payload } => {
            if let Some(idx) = session_index_by_sid(st, &sid) {
                match parse_metrics_payload(&payload) {
                    Some(md) => {
                        st.sessions[idx].metrics = Some(md);
                        st.sessions[idx].metrics_error = None;
                    }
                    None => {
                        st.sessions[idx].metrics_error = Some("指标数据格式无效".into());
                    }
                }
                if st.sessions[idx].id == st.active_sid && st.sessions[idx].right_panel == 1 {
                    *need_ws = true;
                }
            }
        }
        UiEvent::AiThinking {
            request_id,
            session_id,
            text,
        } => {
            if let Some(idx) = ai_target_session_idx(st, session_id.as_deref(), request_id) {
                let s = &mut st.sessions[idx];
                if ai_accept_request(s, request_id) {
                ai_begin_request(s, request_id);
                if let Some(it) =
                    s.ai.items
                        .iter_mut()
                        .rev()
                        .find(|i| i.kind == AiItemKind::Thinking && i.request_id == request_id)
                {
                    it.text.push_str(&text);
                } else {
                    let mut item = AiItem::new(AiItemKind::Thinking);
                    item.request_id = request_id;
                    item.text = text;
                    let pos = s.ai.items.iter().position(|i| {
                        i.kind == AiItemKind::Assistant && i.request_id == request_id
                    });
                    if let Some(pos) = pos {
                        s.ai.items.insert(pos, item);
                    } else {
                        s.ai.items.push(item);
                    }
                }
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                *need_ws = true;
                }
            }
        }
        UiEvent::AiToken {
            request_id,
            session_id,
            token,
        } => {
            if let Some(idx) = ai_target_session_idx(st, session_id.as_deref(), request_id) {
                let s = &mut st.sessions[idx];
                if ai_accept_request(s, request_id) {
                ai_begin_request(s, request_id);
                if let Some(it) =
                    s.ai.items
                        .iter_mut()
                        .rev()
                        .find(|i| i.kind == AiItemKind::Assistant && i.request_id == request_id)
                {
                    it.text.push_str(&token);
                } else {
                    let mut item = AiItem::new(AiItemKind::Assistant);
                    item.request_id = request_id;
                    item.text = token;
                    s.ai.items.push(item);
                }
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                *need_ws = true;
                }
            }
        }
        UiEvent::AiToolCall {
            request_id,
            session_id,
            call_id,
            server,
            tool,
            args_summary,
            risk,
            status,
            result_summary,
        } => {
            if let Some(idx) = ai_target_session_idx(st, session_id.as_deref(), request_id) {
                let s = &mut st.sessions[idx];
                if ai_accept_request(s, request_id) {
                ai_begin_request(s, request_id);
                if let Some(it) = s.ai.items.iter_mut().find(|i| {
                    i.kind == AiItemKind::Tool
                        && i.request_id == request_id
                        && i.call_id == call_id
                }) {
                    it.server = server;
                    it.tool = tool;
                    it.args_summary = args_summary;
                    it.risk = risk;
                    it.status = status;
                    it.result_summary = result_summary;
                } else {
                    let mut item = AiItem::new(AiItemKind::Tool);
                    item.request_id = request_id;
                    item.call_id = call_id;
                    item.server = server;
                    item.tool = tool;
                    item.args_summary = args_summary;
                    item.risk = risk;
                    item.status = status;
                    item.result_summary = result_summary;
                    s.ai.items.push(item);
                }
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                *need_ws = true;
                }
            }
        }
        UiEvent::AiDone {
            request_id,
            session_id,
            reason,
        } => {
            if let Some(idx) = ai_target_session_idx(st, session_id.as_deref(), request_id) {
                let s = &mut st.sessions[idx];
                if ai_accept_request(s, request_id) {
                    if s.ai.streaming_request.is_none()
                        || s.ai.streaming_request == Some(request_id)
                    {
                        s.ai.in_flight = false;
                        if s.ai.streaming_request == Some(request_id) {
                            s.ai.streaming_request = None;
                        }
                    }
                    if reason != "completed" {
                        let msg = match reason.as_str() {
                            "cancelled" => "已停止本轮 AI 请求".to_string(),
                            "provider-error" => {
                                "AI 供应商请求失败：请检查 设置 → AI 助手 的端点、密钥与模型"
                                    .to_string()
                            }
                            "max-rounds" => "已达到最大工具调用轮数，AI 已停止".to_string(),
                            "max-calls" => "已达到最大工具调用次数，AI 已停止".to_string(),
                            other => format!("AI 未正常完成：{other}"),
                        };
                        let mut item = AiItem::new(AiItemKind::Error);
                        item.request_id = request_id;
                        item.text = msg;
                        s.ai.items.push(item);
                        for it in s.ai.items.iter_mut() {
                            if it.kind == AiItemKind::Tool
                                && it.request_id == request_id
                                && matches!(it.status.as_str(), "pending-confirm" | "confirming")
                            {
                                it.status = if reason == "cancelled" {
                                    "cancelled".into()
                                } else {
                                    "failed".into()
                                };
                            }
                        }
                        s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                    } else if reason == "completed" {
                        for it in s.ai.items.iter_mut() {
                            if it.kind == AiItemKind::Tool
                                && it.request_id == request_id
                                && matches!(it.status.as_str(), "pending-confirm" | "confirming")
                            {
                                it.status = "failed".into();
                            }
                        }
                    }
                    *need_ws = true;
                }
            }
        }
        UiEvent::AiProbeDone {
            token,
            kind,
            result,
            models,
        } => {
            if token == 0 || token == st.ai_probe_token {
                st.ai_probe_token = 0;
                st.ai_test_busy = false;
                if kind == AiProbeKind::Models && !models.is_empty() {
                    st.ai_fetched_models = models;
                }
                st.ai_test_status = match result {
                    Ok(msg) => msg,
                    Err(e) => format!("失败：{e}"),
                };
                push_ai_settings_ui(ui, st);
            }
        }
        UiEvent::AiConfirmDone {
            request_id,
            call_id,
            allow,
            result,
        } => {
            // 按 (request_id, call_id) 定位工具卡片（不受 min_request_id 过滤影响），
            // 确保失败路径绝不会让卡片停留在 pending-confirm / confirming。
            let mut touched = false;
            for s in st.sessions.iter_mut() {
                if let Some(it) = s.ai.items.iter_mut().find(|i| {
                    i.kind == AiItemKind::Tool
                        && i.request_id == request_id
                        && i.call_id == call_id
                }) {
                    match &result {
                        Ok(()) => {
                            if matches!(it.status.as_str(), "pending-confirm" | "confirming") {
                                it.status = if allow { "running".into() } else { "denied".into() };
                            }
                        }
                        Err(_) => {
                            it.status = "failed".into();
                        }
                    }
                    s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                    touched = true;
                    break;
                }
            }
            if touched {
                *need_ws = true;
            }
            if let Err(e) = result {
                toasts.push(format!("工具确认失败：{e}"));
            }
        }
        UiEvent::ConnectDone { token, result } => {
            if let Err(msg) = result {
                if let Some(idx) = session_index_by_token(st, token) {
                    {
                        let s = &mut st.sessions[idx];
                        s.phase = Phase::Failed;
                        s.pending_token = None;
                        s.error = Some(msg.clone());
                    }
                    toasts.push(format!("连接失败：{msg}"));
                    *need_ws = true;
                } else if !msg.is_empty() {
                    toasts.push(format!("连接失败：{msg}"));
                }
            }
        }
        UiEvent::SettingsAsync(ev) => match ev {
            SettingsAsync::McpStatus(result) => {
                match result {
                    Ok(list) => {
                        st.extra_ui.mcp_status = list.into_iter().collect();
                    }
                    Err(e) => {
                        toasts.push(format!("刷新 MCP 状态失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpConnect { id, result } => {
                st.extra_ui.mcp_busy.remove(&id);
                match result {
                    Ok(info) => {
                        st.extra_ui.mcp_status.insert(id.clone(), info.clone());
                        st.extra_ui.mcp_tools.remove(&id);
                        st.extra_ui.mcp_tools_expanded.remove(&id);
                        toasts.push(format!("已连接 MCP 服务器 {id}：{info}"));
                        st.backend.spawn_mcp_tools(id);
                    }
                    Err(e) => {
                        toasts.push(format!("连接 MCP 服务器失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpDisconnect { id, result } => {
                st.extra_ui.mcp_busy.remove(&id);
                match result {
                    Ok(()) => {
                        st.extra_ui.mcp_status.remove(&id);
                        st.extra_ui.mcp_tools.remove(&id);
                        st.extra_ui.mcp_tools_expanded.remove(&id);
                        toasts.push(format!("已断开 MCP 服务器 {id}"));
                    }
                    Err(e) => {
                        toasts.push(format!("断开 MCP 服务器失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpTools { id, result } => {
                match result {
                    Ok(list) => {
                        st.extra_ui.mcp_tools.insert(id, list);
                    }
                    Err(e) => {
                        toasts.push(format!("读取 MCP 工具列表失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpCall {
                token,
                server,
                tool,
                confirmed,
                result,
            } => {
                if st.extra_ui.mcp_call_token == token {
                    match result {
                        Ok(outcome) if outcome.decision == "RequiresConfirmation" && !confirmed => {
                            let args = st
                                .extra_ui
                                .mcp_call_pending_args
                                .clone()
                                .unwrap_or_else(|| serde_json::json!({}));
                            let risk = st.backend.service().mcp_tool_risk_label(&tool);
                            terminal::clear_focus(st);
                            st.confirm_action = Some(ConfirmAction::McpCallTool {
                                server: server.clone(),
                                tool: tool.clone(),
                                args,
                            });
                            st.confirm_open = true;
                            ui.set_confirm_title("MCP 工具调用确认".into());
                            ui.set_confirm_message(
                                format!(
                                    "服务器：{server}\n工具：{tool}\n风险：{risk}\n\n该工具可能产生副作用，确认调用吗？"
                                )
                                .into(),
                            );
                            ui.set_confirm_label("确认调用".into());
                            ui.set_confirm_third_label("".into());
                            ui.set_confirm_third_primary(false);
                            ui.set_confirm_check_label("".into());
                            ui.set_confirm_checked(false);
                            ui.set_confirm_danger(risk != "ReadOnly");
                            ui.set_confirm_open(true);
                        }
                        Ok(outcome) => {
                            st.extra_ui.mcp_calling = false;
                            st.extra_ui.mcp_call_pending_args = None;
                            let output = if outcome.output.is_empty() {
                                "（无输出）"
                            } else {
                                outcome.output.as_str()
                            };
                            st.extra_ui.mcp_call_result = format!(
                                "[{}] {} @ {}\n{}",
                                outcome.decision, outcome.tool, outcome.server, output
                            );
                        }
                        Err(e) => {
                            st.extra_ui.mcp_calling = false;
                            st.extra_ui.mcp_call_pending_args = None;
                            st.extra_ui.mcp_call_result = format!("调用失败：{e}");
                        }
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::SmbRamStatus(result) => {
                st.smb_ram_busy = false;
                match result {
                    Ok((status, label)) => {
                        st.smb_ram_label = status.clone();
                        if status == "Enabled" {
                            toasts.push(format!(
                                "受限管理员已启用：{label}（RDP NT hash 可直接登录）"
                            ));
                        } else {
                            let sid = st
                                .active_index()
                                .filter(|i| st.sessions[*i].protocol == Protocol::Smb)
                                .and_then(|i| st.sessions[i].service_sid.clone());
                            if let Some(sid) = sid {
                                terminal::clear_focus(st);
                                st.confirm_action = Some(ConfirmAction::SmbEnableRam { sid });
                                st.confirm_open = true;
                                ui.set_confirm_title(
                                    "启用 RDP 受限管理员（直接修改服务端）".into(),
                                );
                                ui.set_confirm_message(
                                    format!(
                                        "当前状态：{label}\n\n将通过 SMB \\PIPE\\winreg 写入 HKLM\\SYSTEM\\CurrentControlSet\\Control\\Lsa 的 DisableRestrictedAdmin=0（写入后回读验证，并记入 commands.log）。\n启用后 RDP 可使用 NT hash 登录受限管理员。"
                                    )
                                    .into(),
                                );
                                ui.set_confirm_label("写入并启用".into());
                                ui.set_confirm_third_label("".into());
                                ui.set_confirm_third_primary(false);
                                ui.set_confirm_check_label("".into());
                                ui.set_confirm_checked(false);
                                ui.set_confirm_danger(true);
                                ui.set_confirm_open(true);
                            }
                        }
                    }
                    Err(e) => {
                        st.smb_ram_label.clear();
                        toasts.push(format!("查询受限管理员状态失败：{e}"));
                    }
                }
                push_workspace(ui, st);
            }
            SettingsAsync::SmbRamEnable(result) => {
                st.smb_ram_busy = false;
                match result {
                    Ok((changed, before, after)) => {
                        st.smb_ram_label = "Enabled".into();
                        if changed {
                            toasts.push(format!(
                                "受限管理员已启用（{before} → {after}，回读验证通过）"
                            ));
                        } else {
                            toasts.push(format!("受限管理员已处于启用状态（零改动，{after}）"));
                        }
                    }
                    Err(e) => {
                        st.smb_ram_label.clear();
                        toasts.push(format!("启用受限管理员失败：{e}"));
                    }
                }
                push_workspace(ui, st);
            }
            SettingsAsync::McpHttpApply(result) => {
                st.extra_ui.http_busy = false;
                match result {
                    Ok((status, newly)) => {
                        let running = status.running;
                        let enabled = status.enabled;
                        let url = status.url.clone();
                        sync_http_baseline(st, &status);
                        // 同步已保存的本机文件工作目录（sync_http_baseline 不包含该字段）；
                        // 应用成功后把规范化值回填草稿与基线，保持 dirty 状态准确。
                        let saved_root = st.app_settings.mcp_local_root.clone();
                        st.extra_saved.mcp_local_root = saved_root.clone();
                        st.extra_draft.mcp_local_root = saved_root;
                        if let Some(tok) = newly {
                            st.extra_ui.http_visible_token = Some(tok);
                            toasts.push(
                                "内置 MCP HTTP 服务已启动，已生成强制 Auth Token（仅显示一次，不写入日志/截图）"
                                    .into(),
                            );
                        } else if running {
                            toasts.push(format!("内置 MCP HTTP 服务已实时生效：{url}"));
                        } else if enabled {
                            toasts.push("内置 MCP HTTP 服务配置已生效（监听未运行）".into());
                        } else {
                            toasts.push("内置 MCP HTTP 服务已停止".into());
                        }
                    }
                    Err(e) => {
                        st.extra_ui.http_error = e.clone();
                        toasts.push(format!("MCP HTTP 应用失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpHttpRotate(result) => {
                st.extra_ui.http_busy = false;
                match result {
                    Ok((status, newly)) => {
                        st.extra_ui.http_status = Some(status);
                        if let Some(tok) = newly {
                            st.extra_ui.http_visible_token = Some(tok);
                        }
                        st.extra_ui.http_error.clear();
                        toasts.push("MCP Auth Token 已轮换并实时生效，旧 Token 立即失效".into());
                    }
                    Err(e) => {
                        st.extra_ui.http_error = e.clone();
                        toasts.push(format!("轮换 MCP Auth Token 失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::VaultChange(result) => {
                st.extra_ui.vault_aux_busy = false;
                st.vault = backend::vault_snapshot(st.backend.service());
                push_vault(ui, st);
                match result {
                    Ok(()) => {
                        st.extra_ui.vault_change_error.clear();
                        toasts.push("主口令已修改并写入本机自动解锁文件 vault.key".into());
                    }
                    Err(e) => {
                        st.extra_ui.vault_change_error = format!("修改失败：{e}");
                        toasts.push(format!("修改主口令失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::VaultExport(result) => {
                st.extra_ui.vault_aux_busy = false;
                match result {
                    Ok((bytes, path)) => {
                        st.extra_ui.vault_export_status = format!(
                            "已导出 {bytes} 字节到 {path}。文件包含敏感凭证，请妥善保管并限制访问权限（Unix 已设为 0600），使用后建议删除原件。"
                        );
                        toasts.push("凭证已加密导出到文件（请妥善保管，限制访问权限）".into());
                    }
                    Err(e) => {
                        st.extra_ui.vault_export_status = format!("导出失败：{e}");
                        toasts.push(format!("导出凭证失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
        },
        UiEvent::VaultDone {
            token,
            op,
            result,
        } => {
            if token != 0 && token != st.vault_token {
                return;
            }
            st.vault_token = 0;
            st.vault_busy = false;
            st.vault = backend::vault_snapshot(st.backend.service());
            push_vault(ui, st);
            match (&result, op) {
                (Ok(()), VaultOp::Initialize) => {
                    ui.set_vault_pass("".into());
                    // 首次启动强制设置弹窗完成后清空输入与校验状态（弹窗随 vault_initialized 自动关闭）
                    ui.set_vault_setup_pass("".into());
                    ui.set_vault_setup_confirm("".into());
                    ui.set_vault_setup_ack(false);
                    ui.set_vault_setup_error("".into());
                    refresh_settings_after_vault_change(ui, st, false);
                    toasts.push("凭证保险库已启用，请妥善保存主口令".into());
                }
                (Ok(()), VaultOp::Unlock) => {
                    ui.set_vault_pass("".into());
                    refresh_settings_after_vault_change(ui, st, false);
                    toasts.push("凭证保险库已解锁".into());
                }
                (Ok(()), VaultOp::Lock) => {
                    refresh_settings_after_vault_change(ui, st, false);
                    toasts.push("凭证保险库已锁定".into());
                }
                (Ok(()), VaultOp::Reset { delete_profiles }) => {
                    ui.set_vault_pass("".into());
                    ui.set_vault_reset_confirm(false);
                    ui.set_vault_reset_delete_profiles(false);
                    refresh_settings_after_vault_change(ui, st, true);
                    if delete_profiles {
                        toasts.push("凭证保险库与全部连接记录已重置，请重新设置主口令".into());
                    } else {
                        toasts.push(
                            "凭证保险库已重置（已清除存储的账户密码，连接记录已保留），请重新设置主口令"
                                .into(),
                        );
                    }
                }
                (Err(e), _) => {
                    // 强制设置弹窗保持打开：在弹窗内保留一条可见错误
                    if matches!(op, VaultOp::Initialize) && !st.vault.initialized {
                        ui.set_vault_setup_error(format!("初始化失败：{e}").into());
                    }
                    toasts.push(format!("凭证保险库{}失败：{e}", op.label()));
                }
            }
        }
        UiEvent::Error { message } => {
            st.forwards_dirty = true;
            st.transfers_dirty = true;
            toasts.push(format!("服务错误：{message}"));
        }
        UiEvent::UpdateCheck(result) => {
            st.update_checking = false;
            let silent = st.update_check_silent;
            st.update_check_silent = false;
            match result {
                Ok(info) => {
                    st.update_error.clear();
                    if info.has_update {
                        st.update_banner_dismissed = false;
                        st.extra_ui.about_update_status = format!(
                            "发现新版本 v{}（当前 v{}）；{}",
                            info.latest_version,
                            info.current_version,
                            if info.can_auto_update {
                                "可下载并一键安装更新。"
                            } else {
                                "可前往 GitHub Release 下载安装包。"
                            }
                        );
                        if !silent {
                            toasts.push(format!("发现新版本 v{}", info.latest_version));
                        }
                    } else {
                        st.extra_ui.about_update_status = format!(
                            "当前已是最新版本（v{}，检查仓库 {}）",
                            info.current_version, info.repo
                        );
                        if !silent {
                            toasts.push(format!("当前已是最新版本（v{}）", info.current_version));
                        }
                    }
                    st.update_result = Some(info);
                }
                Err(e) => {
                    st.extra_ui.about_update_status = format!("检查更新失败：{e}");
                    if !silent {
                        st.update_error = e.clone();
                        toasts.push(format!("检查更新失败：{e}"));
                    }
                }
            }
            push_update_ui(ui, st);
            if st.settings_open {
                push_extra_ui(ui, st);
            }
        }
        UiEvent::UpdateProgress(ev) => {
            if ev.phase == "error" && !ev.message.is_empty() {
                st.update_error = ev.message.clone();
            }
            st.update_progress = Some(ev);
            push_update_ui(ui, st);
        }
        UiEvent::UpdateDownloadDone { token, result } => {
            if token != st.update_download_token {
                return;
            }
            match result {
                Ok(path) => {
                    st.update_error.clear();
                    // 下载校验完成：先记录待安装路径，由退出/脏编辑器确认流程决定是否启动安装。
                    st.pending_update_install = Some(path);
                    st.update_quit_approved = false;
                    st.update_updating = false;
                    st.update_progress = Some(crate::updater::UpdateProgressEvent::new(
                        "ready",
                        0,
                        0,
                        "更新包已下载并通过校验，准备启动安装程序",
                    ));
                    begin_update_install_or_quit(ui, st);
                }
                Err(e) => {
                    st.pending_update_install = None;
                    st.update_quit_approved = false;
                    st.update_updating = false;
                    st.update_progress = None;
                    st.update_error = e.clone();
                    toasts.push(format!("下载更新包失败：{e}"));
                }
            }
            push_update_ui(ui, st);
        }
        UiEvent::UpdateInstallDone(result) => match result {
            Ok(()) => {
                st.update_updating = false;
                st.pending_update_install = None;
                st.update_quit_approved = false;
                st.update_progress = None;
                st.update_error.clear();
                notify(
                    ui,
                    &st.toast_gen,
                    "更新安装程序已启动，应用即将退出完成更新",
                );
                push_update_ui(ui, st);
                if st.quit_suppressed_for_test {
                    st.quit_requested_for_test = true;
                } else {
                    // 已获退出确认（或本就无脏编辑器）：直接强制退出，不再弹出二次确认。
                    perform_quit(ui, st);
                }
            }
            Err(e) => {
                // 保留 pending_update_install：验证记录仍有效，用户可再次点击更新直接重试启动。
                st.update_updating = false;
                st.update_progress = None;
                st.update_error = format!("安装更新失败：{e}");
                toasts.push(format!("安装更新失败：{e}"));
                push_update_ui(ui, st);
            }
        },
        UiEvent::Info { message } => {
            eprintln!("[service] {message}");
            let important = message.contains("转发")
                || message.contains("AI")
                || message.starts_with("[RDP]")
                || message.starts_with("[VNC]")
                || message.contains("剪贴板")
                || message.contains("RDP")
                || message.contains("VNC")
                || message.contains("配额");
            if message.contains("转发") {
                st.forwards_dirty = true;
            }
            if important {
                toasts.push(message);
            }
        }
    }
}

/// 拖放事件在统一窗口过滤器中的状态更新（由 `input::install_unified_window_events` 调用）。
fn on_window_drop_event(st: &mut Inner, event: crate::input::WindowDropEvent) {
    match event {
        crate::input::WindowDropEvent::CursorMoved { x, y } => {
            st.os_drop_pos = Some((x, y));
        }
        crate::input::WindowDropEvent::HoveredFile { pos } => {
            st.os_drag_active = true;
            if let Some(pos) = pos {
                st.os_drop_pos = Some(pos);
            }
        }
        crate::input::WindowDropEvent::HoveredFileCancelled => {
            st.os_drag_active = false;
        }
        crate::input::WindowDropEvent::DroppedFile { path, pos } => {
            st.os_drag_active = false;
            if let Some(pos) = pos {
                st.os_drop_pos = Some(pos);
            }
            st.pending_os_drop.push(path);
        }
    }
}

// ── main-window geometry persistence ──────────────────────────────────────

#[cfg(target_os = "windows")]
fn win32_monitors() -> Vec<MonitorRect> {
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateDCW, DeleteDC, EnumDisplayMonitors, GetDeviceCaps, GetMonitorInfoW, HDC, HMONITOR,
        LOGPIXELSX, MONITORINFO,
    };
    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> windows_sys::Win32::Foundation::BOOL {
        let list = &mut *(lparam as *mut Vec<MonitorRect>);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut info) == 0 {
            return 1;
        }
        let width = (info.rcWork.right - info.rcWork.left).max(1) as u32;
        let height = (info.rcWork.bottom - info.rcWork.top).max(1) as u32;
        list.push(MonitorRect::new(
            info.rcWork.left,
            info.rcWork.top,
            width,
            height,
            1.0,
        ));
        1
    }
    let mut list: Vec<MonitorRect> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            &mut list as *mut Vec<MonitorRect> as LPARAM,
        );
    }
    let scale = unsafe {
        let driver: Vec<u16> = "DISPLAY\0".encode_utf16().collect();
        let hdc = CreateDCW(
            driver.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        );
        if hdc.is_null() {
            1.0
        } else {
            let dpi = GetDeviceCaps(hdc, LOGPIXELSX as i32);
            DeleteDC(hdc);
            if dpi > 0 {
                dpi as f64 / 96.0
            } else {
                1.0
            }
        }
    };
    for m in &mut list {
        m.scale_factor = scale;
    }
    list
}

/// Collect monitor rectangles from winit when a window exists, falling back
/// to the Win32 work areas before the Slint event loop creates the window.
pub fn collect_available_monitors(window: &slint::Window) -> Vec<MonitorRect> {
    let scale_override = std::env::var("SLINT_SCALE_FACTOR")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0);
    #[cfg(target_os = "windows")]
    {
        // Prefer Win32 work areas (rcWork excludes taskbar), then refine each
        // monitor's DPI scale with winit's per-monitor scale when available.
        let mut out = win32_monitors();
        if let Some(list) = window.with_winit_window(|w| {
            w.available_monitors()
                .map(|m| {
                    let pos = m.position();
                    let size = m.size();
                    (pos.x, pos.y, size.width, size.height, m.scale_factor())
                })
                .collect::<Vec<_>>()
        }) {
            for m in &mut out {
                let found = list
                    .iter()
                    .find(|(x, y, ..)| *x == m.x && *y == m.y)
                    .or_else(|| {
                        list.iter().find(|(x, y, w, h, _)| {
                            let right = *x as i64 + *w as i64;
                            let bottom = *y as i64 + *h as i64;
                            let cx = m.x as i64 + m.width as i64 / 2;
                            let cy = m.y as i64 + m.height as i64 / 2;
                            cx >= *x as i64 && cx <= right && cy >= *y as i64 && cy <= bottom
                        })
                    });
                if let Some((_, _, _, _, scale)) = found {
                    if scale.is_finite() && *scale > 0.0 {
                        m.scale_factor = *scale;
                    }
                }
            }
        }
        if let Some(s) = scale_override {
            for m in &mut out {
                m.scale_factor = s;
            }
        }
        out
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut out: Vec<MonitorRect> = Vec::new();
        if let Some(list) = window.with_winit_window(|w| {
            w.available_monitors()
                .map(|m| {
                    let pos = m.position();
                    let size = m.size();
                    MonitorRect::new(
                        pos.x,
                        pos.y,
                        size.width.max(1),
                        size.height.max(1),
                        scale_override.unwrap_or_else(|| m.scale_factor()),
                    )
                })
                .collect::<Vec<_>>()
        }) {
            out = list;
        }
        out
    }
}

/// Read `data_dir/window-state.json` and apply validated geometry to the new
/// main window before it is shown. Uses physical pixels for set_position/size.
pub fn restore_window_geometry(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
) -> WindowGeometry {
    let monitors = collect_available_monitors(ui.window());
    let mut st = inner.borrow_mut();
    let saved = st.window_state.load();
    let g = resolve_geometry(saved, &monitors, 0);
    ui.window()
        .set_size(slint::PhysicalSize::new(g.width, g.height));
    ui.window()
        .set_position(slint::PhysicalPosition::new(g.x, g.y));
    ui.window().set_maximized(g.maximized);
    ui.set_win_maximized(g.maximized);
    st.window_geom = Some(WindowGeometry {
        maximized: false,
        ..g
    });
    st.window_state_dirty_since = None;
    g
}

/// Re-resolve once the winit event loop is active and `available_monitors()`
/// is available (matters on Wayland/macOS where pre-show enumeration is empty).
/// Only runs at startup for a fresh window; no-op when geometry already matches.
pub fn sync_window_geometry_with_winit(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> bool {
    let monitors = collect_available_monitors(ui.window());
    if monitors.is_empty() {
        return false;
    }
    let mut st = inner.borrow_mut();
    let saved = st.window_state.load();
    let g = resolve_geometry(saved, &monitors, 0);
    if let Some(cur) = st.window_geom {
        if cur.x == g.x && cur.y == g.y && cur.width == g.width && cur.height == g.height {
            if g.maximized != ui.get_win_maximized() {
                ui.set_win_maximized(g.maximized);
                ui.window().set_maximized(g.maximized);
            }
            return false;
        }
    }
    ui.window()
        .set_size(slint::PhysicalSize::new(g.width, g.height));
    ui.window()
        .set_position(slint::PhysicalPosition::new(g.x, g.y));
    ui.window().set_maximized(g.maximized);
    ui.set_win_maximized(g.maximized);
    st.window_geom = Some(WindowGeometry {
        maximized: false,
        ..g
    });
    st.window_state_dirty_since = None;
    true
}

fn on_window_geometry_event(
    _ui: &AppWindow,
    st: &mut Inner,
    event: crate::input::WindowGeometryEvent,
) {
    if st.detached_window_id.is_some() || HEADLESS_TEST.with(|h| h.get()) {
        return;
    }
    let ignorable = match event {
        crate::input::WindowGeometryEvent::Moved { x, y } => x <= -30000 || y <= -30000,
        crate::input::WindowGeometryEvent::Resized { width, height } => {
            width == 0 || height == 0
        }
    };
    if ignorable {
        return;
    }
    st.window_state_dirty_since = Some(Instant::now());
}

fn save_window_geometry_now(ui: &AppWindow, st: &mut Inner) -> Result<(), String> {
    let minimized = ui.window().is_minimized();
    let maximized = ui.window().is_maximized();
    let pos = ui.window().position();
    let size = ui.window().size();
    if !minimized
        && !maximized
        && size.width > 0
        && size.height > 0
        && pos.x > -30000
        && pos.y > -30000
    {
        st.window_geom = Some(WindowGeometry {
            x: pos.x,
            y: pos.y,
            width: size.width,
            height: size.height,
            maximized: false,
        });
    }
    let fallback = st
        .window_geom
        .unwrap_or_else(|| resolve_geometry(None, &[], 0));
    let Some(to_save) = geometry_for_save(st.window_geom, fallback, maximized) else {
        return Err("无效的窗口几何".into());
    };
    match st.window_state.save(&to_save) {
        Ok(()) => {
            st.window_state_dirty_since = None;
            Ok(())
        }
        Err(e) => Err(format!("保存窗口几何失败: {e}")),
    }
}

fn flush_due_window_state(ui: &AppWindow, st: &mut Inner) {
    if HEADLESS_TEST.with(|h| h.get()) || st.detached_window_id.is_some() {
        return;
    }
    let due = st
        .window_state_dirty_since
        .is_some_and(|t| t.elapsed() >= Duration::from_millis(250));
    if due {
        if let Err(e) = save_window_geometry_now(ui, st) {
            eprintln!("[window-state] {e}");
        }
    }
}

fn save_window_geometry_on_exit(ui: &AppWindow, st: &mut Inner) {
    if HEADLESS_TEST.with(|h| h.get()) || st.detached_window_id.is_some() {
        return;
    }
    if let Err(e) = save_window_geometry_now(ui, st) {
        eprintln!("[window-state] 退出时{e}");
    }
}

/// 处理系统拖入的文件/目录：本地/远端文件面板上传，或 RDP 图形会话发送文件剪贴板。
pub(crate) fn handle_os_dropped_paths(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    paths: Vec<std::path::PathBuf>,
) {
    if paths.is_empty() {
        return;
    }
    let mut st = inner.borrow_mut();
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先打开会话");
        return;
    };
    let (tab_id, proto, sid, mut dir, files_open, file_only, ready, mut drop_in_panel) = {
        let s = &st.sessions[idx];
        (
            s.id,
            s.protocol,
            s.service_sid.clone(),
            st.os_drop_target_dir.clone(),
            s.files_open,
            s.file_only(),
            s.phase == Phase::Ready,
            st.os_drop_in_panel,
        )
    };
    // 真实 Windows OLE 拖放不会持续触发 CursorMoved，且 DroppedFile 已把 os_drag_active 置 false；
    // 松开瞬间必须用最新落点坐标重新做一次文件面板/行命中计算，避免沿用刚进窗口时的过期状态。
    if matches!(
        proto,
        Protocol::Local | Protocol::Ssh | Protocol::Ftp | Protocol::Smb
    ) && (files_open || file_only)
    {
        if let Some((px, py)) = crate::input::query_cursor_pos_logical(ui.window())
            .or(st.os_drop_pos)
        {
            let win = ui.window().size();
            let sf = ui.window().scale_factor().max(0.1);
            let win_w = win.width as f32 / sf;
            let win_h = win.height as f32 / sf;
            let scale = (st.settings_saved.ui_scale as f32 / 100.0).clamp(0.75, 1.5);
            let compact = st.settings_saved.compact;
            let tabbar_h = if compact { 36.0 } else { 44.0 } * scale;
            let banner_h = if ui.get_ws_session_error().is_empty() {
                0.0
            } else {
                58.0
            };
            let body_y = 36.0 + tabbar_h + banner_h;
            let body_h = (win_h - body_y - 28.0).max(0.0);
            let right_panel_w = if st.sessions[idx].right_panel > 0 {
                320.0
            } else {
                0.0
            };
            let panel_w = if file_only {
                (win_w - 52.0 - right_panel_w).max(0.0)
            } else {
                st.prefs.file_panel_width.clamp(220, 640) as f32
            };
            let row_h = if compact { 24.0 } else { 28.0 } * scale;
            let file_scroll_y = ui.get_ws_file_scroll_y().max(0.0);
            if px >= 52.0 && px <= 52.0 + panel_w && py >= body_y && py <= body_y + body_h {
                drop_in_panel = true;
                let s = &st.sessions[idx];
                let rows = build_files(s, &st.transfers).0;
                let hit_idx = hit_test_file_rows(
                    &rows,
                    px,
                    py,
                    win_w,
                    win_h,
                    body_y,
                    body_h,
                    panel_w,
                    row_h,
                    file_scroll_y,
                );
                let hit_row = hit_idx.and_then(|i| rows.get(i));
                let (resolved_dir, _) = os_drop_target_for_row(s, hit_row);
                dir = if resolved_dir.is_empty() || resolved_dir == "@drives" {
                    file_operation_target_dir(s)
                } else {
                    resolved_dir
                };
            }
        }
    }
    // 非 UI 悬停触发的直接投递（自动化/旧接口）没有坐标时按当前有效目标目录处理；
    let direct_without_hover = dir.is_empty() && !drop_in_panel && st.os_drop_pos.is_none();
    if direct_without_hover {
        dir = file_operation_target_dir(&st.sessions[idx]);
    }
    // RDP 图形会话：松开瞬间同步最新光标位置，仅当落点在图形视口内时发送到远端剪贴板。
    if proto == Protocol::Rdp {
        if let Some(live_pos) = crate::input::query_cursor_pos_logical(ui.window()) {
            st.os_drop_pos = Some(live_pos);
        }
        let inside = st
            .os_drop_pos
            .is_some_and(|pos| crate::graphics::point_in_viewport(&st, pos));
        if !inside {
            notify(ui, &st.toast_gen, "请把文件拖到 RDP 图形区域再松开");
            return;
        }
        if !ready || sid.is_none() {
            notify(ui, &st.toast_gen, "RDP 会话尚未就绪，无法发送拖入文件");
            return;
        }
        let valid: Vec<String> = paths
            .iter()
            .filter(|p| {
                // 防止将本机刚从 RDP 接收暂存到 rdp-drop 目录的文件误拖回自身 RDP 窗口导致死循环。
                let s = p.to_string_lossy();
                let is_rdp_staging = s.contains("rdp-drop\\") || s.contains("rdp-drop/");
                p.exists() && !is_rdp_staging
            })
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        if valid.is_empty() {
            return;
        }
        if let Some(sid) = sid {
            let n = valid.len();
            // 若已知最近光标位置且落在图形视口内，先发送鼠标移动 + 左键点击聚焦目标窗口。
            let mut focused = false;
            if let Some((fx, fy)) = st
                .os_drop_pos
                .and_then(|pos| crate::graphics::drop_focus_point(&st, &sid, pos))
            {
                for ev in [
                    jsh_core::InputEvent::MouseMove { x: fx, y: fy },
                    jsh_core::InputEvent::MouseButton {
                        button: 1,
                        pressed: true,
                        x: fx,
                        y: fy,
                    },
                    jsh_core::InputEvent::MouseButton {
                        button: 1,
                        pressed: false,
                        x: fx,
                        y: fy,
                    },
                ] {
                    st.backend
                        .spawn_gfx_input(sid.clone(), "rdp".to_string(), ev);
                }
                focused = true;
            }
            st.backend.spawn_gfx_input(
                sid.clone(),
                "rdp".to_string(),
                jsh_core::InputEvent::ClipboardFiles(valid),
            );
            // 发送 Ctrl+V 触发远端粘贴（Ctrl 按下/抬起 + V 扫描码 0x2f，modifiers Ctrl 位 0x02）
            for ev in [
                jsh_core::InputEvent::KeyDown {
                    code: 0x1d,
                    modifiers: 0x02,
                    extended: false,
                },
                jsh_core::InputEvent::KeyDown {
                    code: 0x2f,
                    modifiers: 0x02,
                    extended: false,
                },
                jsh_core::InputEvent::KeyUp {
                    code: 0x2f,
                    modifiers: 0x02,
                    extended: false,
                },
                jsh_core::InputEvent::KeyUp {
                    code: 0x1d,
                    modifiers: 0,
                    extended: false,
                },
            ] {
                st.backend
                    .spawn_gfx_input(sid.clone(), "rdp".to_string(), ev);
            }
            notify(
                ui,
                &st.toast_gen,
                format!(
                    "已发送 {n} 个项目到远端剪贴板并触发 Ctrl+V 粘贴{}",
                    if focused { "（落点聚焦）" } else { "" }
                ),
            );
        }
        return;
    }
    if !matches!(
        proto,
        Protocol::Local | Protocol::Ssh | Protocol::Ftp | Protocol::Smb
    ) {
        notify(ui, &st.toast_gen, "当前会话不支持拖入文件");
        return;
    }
    if !direct_without_hover && (!drop_in_panel || dir.is_empty() || (!files_open && !file_only)) {
        st.os_drop_target_dir.clear();
        st.os_drop_in_panel = false;
        notify(
            ui,
            &st.toast_gen,
            "松开位置不在文件面板内，已取消拖入；请拖到文件面板的目标目录/行后再松开",
        );
        return;
    }
    if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
        notify(ui, &st.toast_gen, "请先进入目标目录再拖入文件");
        return;
    }
    if proto != Protocol::Local && (!ready || sid.is_none()) {
        notify(ui, &st.toast_gen, "会话尚未就绪，无法上传拖入文件");
        return;
    }
    let mut ok_files = 0usize;
    let mut ok_dirs = 0usize;
    let mut skipped = 0usize;
    for path in paths {
        if !path.exists() {
            skipped += 1;
            continue;
        }
        let is_dir = path.is_dir();
        if is_dir {
            match proto {
                Protocol::Ssh => {
                    spawn_file_job_ui(
                        &mut st,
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
                        &mut st,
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
                _ => skipped += 1,
            }
        } else {
            spawn_file_job_ui(
                &mut st,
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
    if ok_files + ok_dirs > 0 {
        notify(
            ui,
            &st.toast_gen,
            format!(
                "已开始处理拖入项目：{ok_files} 个文件、{ok_dirs} 个目录{}",
                if skipped > 0 {
                    format!("（跳过 {skipped} 项）")
                } else {
                    String::new()
                }
            ),
        );
    } else {
        notify(ui, &st.toast_gen, "拖入的路径中没有可用文件或目录");
    }
}

/// 自检：AI 会话状态（是否在途、条目 (kind, text)；kind 0 用户/1 助手/2 思考/3 工具/4 错误）。
pub(crate) fn ai_state_for_test(
    inner: &Rc<RefCell<Inner>>,
    tab_id: i32,
) -> Option<(bool, Vec<(i32, String)>)> {
    let st = inner.borrow();
    let s = st.sessions.iter().find(|s| s.id == tab_id)?;
    let items =
        s.ai.items
            .iter()
            .map(|i| {
                let k = match i.kind {
                    AiItemKind::User => 0,
                    AiItemKind::Assistant => 1,
                    AiItemKind::Thinking => 2,
                    AiItemKind::Tool => 3,
                    AiItemKind::Error => 4,
                };
                (k, i.text.clone())
            })
            .collect();
    Some((s.ai.in_flight, items))
}

/// 自检：AI 工具条目（工具名、状态、结果摘要）。
pub(crate) fn ai_tool_items_for_test(
    inner: &Rc<RefCell<Inner>>,
    tab_id: i32,
) -> Vec<(String, String, String)> {
    let st = inner.borrow();
    let Some(s) = st.sessions.iter().find(|s| s.id == tab_id) else {
        return Vec::new();
    };
    s.ai.items
        .iter()
        .filter(|i| matches!(i.kind, AiItemKind::Tool))
        .map(|i| (i.tool.clone(), i.status.clone(), i.result_summary.clone()))
        .collect()
}

/// 自检：某标签已检测到的 Zmodem 信号数。
/// 自检：最近一次服务端修改动作与是否成功。
pub(crate) fn server_mod_last_for_test(inner: &Rc<RefCell<Inner>>) -> Option<(String, bool)> {
    inner.borrow().server_mod_last.clone()
}

/// 自检：注入 ssh-agent 身份列表（避免依赖本机 agent）。
pub(crate) fn set_editor_agent_ids_for_test(
    inner: &Rc<RefCell<Inner>>,
    ui: &AppWindow,
    items: &[(&str, &str)],
) {
    let mut st = inner.borrow_mut();
    st.editor_agent_ids = items
        .iter()
        .map(|(fp, alg)| AgentIdentityDto {
            fingerprint: (*fp).to_string(),
            comment: String::new(),
            algorithm: (*alg).to_string(),
            certificate: false,
        })
        .collect();
    st.editor_agent_loading = false;
    st.editor_agent_error.clear();
    st.editor_agent_token = 0;
    push_editor_agent_ui(ui, &st);
}

/// 自检：为合成 SSH 会话写入 profile id，用于验证断联自动重连排期。
pub(crate) fn set_session_profile_for_test(
    inner: &Rc<RefCell<Inner>>,
    service_sid: &str,
    profile_id: &str,
) -> bool {
    let mut st = inner.borrow_mut();
    if let Some(s) = st
        .sessions
        .iter_mut()
        .find(|s| s.service_sid.as_deref() == Some(service_sid))
    {
        s.service_profile_id = profile_id.to_string();
        true
    } else {
        false
    }
}

/// 自检：模拟最近一次光标位置（拖入目标命中判断）。
pub(crate) fn set_os_drop_pos_for_test(inner: &Rc<RefCell<Inner>>, pos: Option<(f32, f32)>) {
    inner.borrow_mut().os_drop_pos = pos;
}

/// 自检：模拟 Winit 拖入悬停状态（HoveredFile / HoveredFileCancelled）。
pub(crate) fn set_os_drag_active_for_test(inner: &Rc<RefCell<Inner>>, active: bool) {
    inner.borrow_mut().os_drag_active = active;
}

/// 自检：直接投递一组拖入路径（等价于 Winit DroppedFile 排队后的事件泵处理）。
pub(crate) fn handle_os_drop_for_test(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    paths: Vec<std::path::PathBuf>,
) {
    handle_os_dropped_paths(ui, inner, paths);
}

/// 系统拖入命中的目标目录：选中目录取自身，文件取父目录，空白/根取当前目录。
fn os_drop_target_for_row(s: &Session, row: Option<&FileRow>) -> (String, Option<String>) {
    let Some(row) = row else {
        return (s.file_path.clone(), None);
    };
    if row.index < 0 {
        return (s.file_path.clone(), None);
    }
    let Some(item) = s.files.get(row.index as usize) else {
        return (s.file_path.clone(), None);
    };
    if item.is_dir {
        (item.path.clone(), Some(item.path.clone()))
    } else {
        (parent_path(s.protocol, &item.path), None)
    }
}

/// 文件面板行命中测试（返回显示行下标）。纯函数便于单测。
fn hit_test_file_rows(
    rows: &[FileRow],
    x: f32,
    y: f32,
    win_w: f32,
    win_h: f32,
    body_y: f32,
    body_h: f32,
    panel_w: f32,
    row_h: f32,
    scroll_y: f32,
) -> Option<usize> {
    if x < 52.0 || x > 52.0 + panel_w || y < body_y || y > body_y + body_h {
        return None;
    }
    let list_y0 = body_y + 132.0;
    let list_h = (body_h - 132.0 - 28.0).max(0.0);
    if y < list_y0 || y > list_y0 + list_h {
        return None;
    }
    // Rows are shifted up by the ScrollView content-y offset (scroll_y >= 0).
    let rel = y - (list_y0 + 2.0) + scroll_y.max(0.0);
    if rel < 0.0 {
        return None;
    }
    let step = row_h + 2.0;
    let idx = (rel / step).floor() as usize;
    if idx < rows.len() {
        Some(idx)
    } else {
        let _ = win_w;
        let _ = win_h;
        None
    }
}

/// 同步拖入遮罩状态并取出待处理路径。
fn sync_os_drag_state(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Vec<std::path::PathBuf> {
    let (active, target, hint, drag_row, pending) = {
        let mut st = inner.borrow_mut();
        let mut target = 0;
        let mut hint = String::new();
        let mut drag_row = -2;
        let mut expand_action: Option<(usize, String, bool)> = None;
        if st.os_drag_active {
            // Windows OLE 拖放悬停期间 winit 不会重复触发 CursorMoved，每帧主动轮询真实光标位置以实时更新命中行与目标目录。
            if let Some(live_pos) = crate::input::query_cursor_pos_logical(ui.window()) {
                st.os_drop_pos = Some(live_pos);
            }
            match st.active_index() {
                None => hint = "请先打开会话再拖入文件".to_string(),
                Some(idx) if st.sessions[idx].graphics() && st.sessions[idx].protocol == Protocol::Rdp => {
                    let inside = st
                        .os_drop_pos
                        .is_some_and(|pos| crate::graphics::point_in_viewport(&st, pos));
                    if inside {
                        target = 2;
                        hint =
                            "松开以发送到 RDP 远端剪贴板并触发 Ctrl+V 粘贴（图形区域）".to_string();
                    } else {
                        hint = "把文件拖到图形区域以发送到 RDP 远端".to_string();
                    }
                }
                Some(idx)
                    if matches!(
                        st.sessions[idx].protocol,
                        Protocol::Local | Protocol::Ssh | Protocol::Ftp | Protocol::Smb
                    ) =>
                {
                    let win = ui.window().size();
                    let sf = ui.window().scale_factor().max(0.1);
                    let win_w = win.width as f32 / sf;
                    let win_h = win.height as f32 / sf;
                    let scale = (st.settings_saved.ui_scale as f32 / 100.0).clamp(0.75, 1.5);
                    let compact = st.settings_saved.compact;
                    let tabbar_h = if compact { 36.0 } else { 44.0 } * scale;
                    let banner_h = if ui.get_ws_session_error().is_empty() {
                        0.0
                    } else {
                        58.0
                    };
                    let body_y = 36.0 + tabbar_h + banner_h;
                    let body_h = (win_h - body_y - 28.0).max(0.0);
                    let file_only = st.sessions[idx].file_only();
                    let right_panel_w = if st.sessions[idx].right_panel > 0 {
                        320.0
                    } else {
                        0.0
                    };
                    let panel_w = if file_only {
                        (win_w - 52.0 - right_panel_w).max(0.0)
                    } else {
                        st.prefs.file_panel_width.clamp(220, 640) as f32
                    };
                    let row_h = if compact { 24.0 } else { 28.0 } * scale;
                    let pos = st.os_drop_pos;
                    let file_scroll_y = ui.get_ws_file_scroll_y().max(0.0);

                    let computed = {
                        let s = &st.sessions[idx];
                        if !s.files_open && !file_only {
                            Err("文件面板未打开，拖入已取消；请先打开文件面板".to_string())
                        } else if win_w <= 0.0 || win_h <= 0.0 {
                            // 无窗口几何（无头/窗口尚未布局）：按当前有效目标目录给出提示。
                            let dir = file_operation_target_dir(s);
                            if s.protocol == Protocol::Local
                                && (dir.is_empty() || dir == "@drives")
                            {
                                Err("请先进入目标目录再拖入文件".to_string())
                            } else if s.protocol != Protocol::Local
                                && (s.phase != Phase::Ready || s.service_sid.is_none())
                            {
                                Err("会话尚未就绪，无法上传拖入文件".to_string())
                            } else {
                                Ok((dir, None, -2, false))
                            }
                        } else {
                            let in_panel = pos.is_some_and(|(px, py)| {
                                px >= 52.0
                                    && px <= 52.0 + panel_w
                                    && py >= body_y
                                    && py <= body_y + body_h
                            });
                            let rows = if in_panel {
                                build_files(s, &st.transfers).0
                            } else {
                                Vec::new()
                            };
                            let hit_idx = pos.and_then(|(px, py)| {
                                hit_test_file_rows(
                                    &rows, px, py, win_w, win_h, body_y, body_h, panel_w,
                                    row_h, file_scroll_y,
                                )
                            });
                            if !in_panel {
                                Err("松开位置不在文件面板内：将取消拖入".to_string())
                            } else {
                                let hit_row = hit_idx.and_then(|i| rows.get(i));
                                let (dir, hover_dir) = os_drop_target_for_row(s, hit_row);
                                let row_id = hit_row.map(|r| r.index).unwrap_or(-2);
                                let expanded = hit_row.is_some_and(|r| r.expanded);
                                if s.protocol == Protocol::Local
                                    && (dir.is_empty() || dir == "@drives")
                                {
                                    Err("请先进入目标目录再拖入文件".to_string())
                                } else if s.protocol != Protocol::Local
                                    && (s.phase != Phase::Ready || s.service_sid.is_none())
                                {
                                    Err("会话尚未就绪，无法上传拖入文件".to_string())
                                } else {
                                    Ok((dir, hover_dir, row_id, expanded))
                                }
                            }
                        }
                    };
                    match computed {
                        Ok((dir, hover_dir, row_id, expanded)) => {
                            target = 1;
                            drag_row = row_id;
                            st.os_drop_target_dir = dir.clone();
                            st.os_drop_in_panel = true;
                            hint = match st.sessions[idx].protocol {
                                Protocol::Local => {
                                    format!("松开以复制到当前本地目录：{dir}")
                                }
                                Protocol::Ssh => format!(
                                    "松开以 SFTP 上传到：{dir}（目录自动压缩上传）"
                                ),
                                Protocol::Ftp => format!("松开以 FTP 上传到：{dir}"),
                                Protocol::Smb => format!("松开以 SMB 上传到：{dir}"),
                                _ => format!("松开以上传到：{dir}"),
                            };
                            if let Some(hd) = hover_dir {
                                let same = st.os_drop_hover_row == row_id;
                                if !same {
                                    st.os_drop_hover_row = row_id;
                                    st.os_drop_hover_since = Some(Instant::now());
                                    st.os_drop_hover_done_row = -2;
                                } else if st.os_drop_hover_done_row != row_id {
                                    if let Some(since) = st.os_drop_hover_since {
                                        if since.elapsed() >= Duration::from_millis(550) {
                                            st.os_drop_hover_done_row = row_id;
                                            if !expanded {
                                                let flat = !st.sessions[idx].file_view_tree;
                                                expand_action = Some((idx, hd.clone(), flat));
                                            }
                                        }
                                    }
                                }
                                let done = st.os_drop_hover_done_row == row_id;
                                hint.push_str(if done {
                                    "（目录已展开）"
                                } else {
                                    "（悬停约 550ms 展开目录）"
                                });
                            } else {
                                st.os_drop_hover_row = -2;
                                st.os_drop_hover_since = None;
                                st.os_drop_hover_done_row = -2;
                            }
                        }
                        Err(reason) => {
                            hint = reason;
                            st.os_drop_target_dir.clear();
                            st.os_drop_in_panel = false;
                            st.os_drop_hover_row = -2;
                            st.os_drop_hover_since = None;
                            st.os_drop_hover_done_row = -2;
                        }
                    }
                }
                Some(_) => hint = "当前会话不支持拖入文件".to_string(),
            }
        } else {
            // 保留刚落下的目标信息供 handle_os_dropped_paths 使用；处理完后下一轮再清空。
            if st.pending_os_drop.is_empty() {
                st.os_drop_target_row = -2;
                st.os_drop_target_dir.clear();
                st.os_drop_hover_row = -2;
                st.os_drop_hover_since = None;
                st.os_drop_hover_done_row = -2;
                st.os_drop_in_panel = false;
            }
        }
        st.os_drop_target_row = drag_row;
        if let Some((idx, path, flat)) = expand_action {
            if flat {
                load_dir_for_index(ui, &mut st, idx, Some(path));
            } else {
                toggle_tree_expand(ui, &mut st, idx, &path);
            }
        }
        (
            st.os_drag_active,
            target,
            hint,
            drag_row,
            std::mem::take(&mut st.pending_os_drop),
        )
    };
    if ui.get_os_drag_active() != active {
        ui.set_os_drag_active(active);
    }
    if ui.get_os_drag_target() != target {
        ui.set_os_drag_target(target);
    }
    if ui.get_os_drag_row() != drag_row {
        ui.set_os_drag_row(drag_row);
    }
    if ui.get_os_drag_hint() != hint {
        ui.set_os_drag_hint(hint.into());
    }
    pending
}
/// Drain backend events on the UI thread and update the Slint projections.
/// Returns true when at least one event was processed.
pub fn process_backend_events(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> bool {
    let pending_drop = sync_os_drag_state(ui, inner);
    if !pending_drop.is_empty() {
        handle_os_dropped_paths(ui, inner, pending_drop);
    }
    {
        let due = {
            let st = inner.borrow();
            st.recording_enabled
                && st
                    .recording_status_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        };
        if due {
            let mut st = inner.borrow_mut();
            refresh_recording_ui(ui, &mut st);
            st.recording_status_at = Some(Instant::now());
        }
    }
    if !CLIPBOARD_POLL_DISABLED.with(|c| c.get()) {
        let mut st = inner.borrow_mut();
        crate::graphics::maybe_poll_rdp_clipboard(&mut st);
    }
    let toast_bus = inner.borrow().toast_gen.clone();
    toast_bus.expire(ui);
    let events = {
        let st = inner.borrow();
        st.backend.drain_events()
    };
    let mut errors: Vec<String> = Vec::new();
    let mut toasts: Vec<String> = Vec::new();
    let tray_events = crate::tray::take_events();

    // 独立窗口拥有自己的会话：把属于它们的 UI 事件转投到各自队列，主窗口只处理剩余事件。
    let mut main_events: Vec<UiEvent> = Vec::with_capacity(events.len());
    for ev in events {
        if !route_event_to_detached(&ev, inner) {
            main_events.push(ev);
        }
    }

    let toast_gen_ref;
    let processed = !main_events.is_empty() || !tray_events.is_empty();
    let gfx_changed;
    let mut action_toasts: Vec<PendingActionToast> = Vec::new();
    {
        let mut st = inner.borrow_mut();
        toast_gen_ref = st.toast_gen.clone();
        let mut need_home = false;
        let mut need_ws = false;
        for ev in main_events {
            handle_ui_event(ui, &mut st, ev, &mut toasts, &mut need_home, &mut need_ws);
        }
        action_toasts.append(&mut st.pending_action_toasts);
        let now = Instant::now();
        let due_tabs: Vec<i32> = st
            .sessions
            .iter()
            .filter(|s| {
                s.reconnect_token == 0
                    && s.phase != Phase::Ready
                    && s.reconnect_due.is_some_and(|due| due <= now)
            })
            .map(|s| s.id)
            .collect();
        for tab_id in due_tabs {
            if let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) {
                st.sessions[idx].reconnect_due = None;
                start_reconnect_attempt(ui, &mut st, idx);
                need_ws = true;
            }
        }
        toasts.append(&mut st.pending_zmodem_notices);
        if st.terminal_dirty {
            st.terminal_dirty = false;
        }
        if need_home {
            reload_home(ui, &mut st);
        }
        // Transfer center polling (~350 ms) while visible; file row/status bar
        // progress refreshes on a 200 ms throttle so progress storms don't stall UI.
        let panel4 = st.page == 1
            && st
                .active_index()
                .is_some_and(|i| st.sessions[i].right_panel == 4);
        let should_poll_transfers = (panel4
            && (st.transfers_dirty
                || st.transfers_last_poll.elapsed() >= Duration::from_millis(350)))
            || (st.page == 1
                && st.transfers_dirty
                && st.transfers_last_ui.elapsed() >= Duration::from_millis(200));
        if should_poll_transfers {
            refresh_transfers(&mut st);
            push_transfers_ui(ui, &st);
            st.transfers_last_ui = Instant::now();
            need_ws = true;
        }
        // 容器 / 隐藏 Shell 面板可见时每 12 秒自动刷新一次发现结果。
        let targets_panel = st.page == 1
            && st.active_index().is_some_and(|i| {
                matches!(st.sessions[i].right_panel, 5 | 6)
                    && st.sessions[i].protocol == Protocol::Ssh
                    && st.sessions[i].phase == Phase::Ready
            });
        if targets_panel {
            if let Some(idx) = st.active_index() {
                let due = !st.sessions[idx].host_targets_loading
                    && st.sessions[idx]
                        .host_targets_last
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(12));
                if due && request_host_targets(&mut st, idx, false) {
                    need_ws = true;
                }
            }
        }
        if need_ws {
            push_workspace(ui, &mut st);
        }
        let panel3 = st.page == 1
            && st.active_index().is_some_and(|i| {
                st.sessions[i].right_panel == 3 && st.sessions[i].protocol == Protocol::Ssh
            });
        if panel3
            && (st.forwards_dirty || st.forwards_last_poll.elapsed() >= Duration::from_millis(500))
        {
            if let Some(idx) = st.active_index() {
                refresh_forwards_for_session(&mut st, idx);
            }
            st.forwards_dirty = false;
            st.forwards_last_poll = Instant::now();
            push_forwards_ui(ui, &st);
        }
        // Always tick the terminal state: feeds are already applied, this refreshes the
        // active view once, drains DSR/resize/key events to the service and presents
        // only when something changed.
        terminal::tick(ui, &mut st);
        if st.tabs_dirty {
            st.tabs_dirty = false;
            push_workspace(ui, &mut st);
        }
        // Graphics frame inbox → FrameSurface → Slint Image (active visible session only).
        gfx_changed = crate::graphics::pump_packets(&mut st);
        crate::graphics::sync(ui, &mut st);
        if let Some(e) = flush_due_prefs(&mut st) {
            errors.push(e);
        }
        flush_due_window_state(ui, &mut st);
        // 关闭标签的 8 秒撤销窗口到期后真正关闭服务会话。
        expire_closed_tabs(&mut st);
    }
    // 右键菜单等延后动作：在释放 Inner 借用后通过既有 Slint 回调重放。
    let pending_actions: Vec<_> = inner.borrow_mut().pending_ui_action.drain(..).collect();
    for action in pending_actions {
        action(ui);
    }
    // 独立窗口也按同一 20 ms 节奏消费自己的事件队列并刷新终端/图形。
    let applied_broadcast = {
        let mut st = inner.borrow_mut();
        apply_settings_broadcast(ui, &mut st)
    };
    let detached_changed = pump_detached_windows() || applied_broadcast;
    let processed = processed || gfx_changed || detached_changed;
    let toast_gen = toast_gen_ref;
    for t in toasts {
        notify(ui, &toast_gen, t);
    }
    for a in action_toasts {
        toast_gen.push(
            ui,
            a.text,
            0,
            a.action_label,
            a.action_kind,
            a.ttl_ms,
        );
    }
    for e in errors {
        notify(ui, &toast_gen, e);
    }
    let mut tray_show = false;
    let mut tray_quit = false;
    for ev in tray_events {
        match ev {
            crate::tray::TrayEvent::Show => tray_show = true,
            crate::tray::TrayEvent::Quit => tray_quit = true,
        }
    }
    if tray_show {
        let _ = ui.show();
        ui.window().set_minimized(false);
    }
    if tray_quit {
        let mut st = inner.borrow_mut();
        request_quit(ui, &mut st);
    }
    processed
}

/// Re-apply the persisted window opacity once the native window exists.
/// Returns `false` when the platform window is not created yet (retry later).
pub fn apply_saved_window_opacity(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> bool {
    let opacity = inner.borrow().settings_saved.window_opacity;
    apply_window_opacity(ui, opacity)
}

/// Start the 20 ms UI pump timer (returns the timer; keep it alive in `main`).
pub fn start_ui_pump(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Timer {
    let timer = Timer::default();
    let weak = ui.as_weak();
    let inner = inner.clone();
    // On Windows the native HWND / layered style is only reliably ready once
    // the event loop is running; retry on early ticks until opacity is applied.
    let opacity_synced = Rc::new(Cell::new(false));
    timer.start(TimerMode::Repeated, Duration::from_millis(20), move || {
        if let Some(ui) = weak.upgrade() {
            if !opacity_synced.get() && apply_saved_window_opacity(&ui, &inner) {
                opacity_synced.set(true);
            }
            process_backend_events(&ui, &inner);
        }
    });
    timer
}

