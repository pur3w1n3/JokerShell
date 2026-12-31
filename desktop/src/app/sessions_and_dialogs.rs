// ── sessions ──────────────────────────────────────────────────────────────

// ── split panes / pane layout persistence ────────────────────────────────

fn pane_profile_key(s: &Session) -> String {
    let raw = s.service_profile_id.trim();
    if !raw.is_empty() {
        raw.to_string()
    } else if s.protocol == Protocol::Local {
        "local".to_string()
    } else {
        String::new()
    }
}

fn alloc_pane_id(st: &mut Inner) -> i32 {
    st.next_pane_id += 1;
    st.next_pane_id
}

fn ensure_primary_pane_tree(st: &mut Inner, idx: usize) {
    let Some(s) = st.sessions.get(idx) else {
        return;
    };
    if s.pane_secondary || s.panes.is_some() {
        return;
    }
    let sid = s.id;
    let leaf = alloc_pane_id(st);
    st.sessions[idx].panes = Some(PaneState {
        root: PaneNode::leaf(leaf, Some(sid)),
        active_leaf: leaf,
    });
}

fn leaf_at_slot(st: &Inner, slot: usize) -> Option<i32> {
    st.visible_leaf_bindings().get(slot).map(|(id, _)| *id)
}

fn leaf_session_protocol(st: &Inner, leaf_id: i32) -> Option<Protocol> {
    let (_, sess_idx) = st.leaf_binding_by_id(leaf_id)?;
    let idx = sess_idx?;
    st.sessions.get(idx).map(|s| s.protocol)
}

fn leaf_is_graphics(st: &Inner, leaf_id: i32) -> bool {
    leaf_session_protocol(st, leaf_id).is_some_and(|p| matches!(p, Protocol::Rdp | Protocol::Vnc))
}

fn remove_pane_template_key(st: &mut Inner, key: &str) {
    if key.is_empty() {
        return;
    }
    if st.prefs.pane_layout.by_profile.remove(key).is_some() {
        mark_prefs_dirty(st);
    }
}

fn sync_pane_template_prefs(st: &mut Inner, idx: usize) {
    let Some(s) = st.sessions.get(idx) else {
        return;
    };
    if s.pane_secondary || s.detached_window.is_some() {
        return;
    }
    let key = pane_profile_key(s);
    if key.is_empty() {
        return;
    }
    let desired = s
        .panes
        .as_ref()
        .and_then(|p| p.root.is_split().then(|| p.root.to_template()));
    let changed = match (&desired, st.prefs.pane_layout.by_profile.get(&key)) {
        (Some(t), Some(cur)) => cur != t,
        (Some(_), None) | (None, Some(_)) => true,
        (None, None) => false,
    };
    if !changed {
        return;
    }
    match desired {
        Some(tpl) => {
            st.prefs.pane_layout.by_profile.insert(key, tpl);
        }
        None => {
            st.prefs.pane_layout.by_profile.remove(&key);
        }
    }
    mark_prefs_dirty(st);
}

/// Restore a persisted recursive `PaneTemplate` for a newly opened top-level
/// tab: first leaf binds the primary session, all other leaves start empty;
/// invalid / too-deep templates are discarded; >4 leaves are capped safely.
fn apply_pane_template_for_new_session(st: &mut Inner, idx: usize) {
    let Some(s) = st.sessions.get(idx) else {
        return;
    };
    if s.pane_secondary || s.detached_window.is_some() || s.pane_template_checked {
        return;
    }
    st.sessions[idx].pane_template_checked = true;
    ensure_primary_pane_tree(st, idx);
    let key = pane_profile_key(&st.sessions[idx]);
    if key.is_empty() {
        return;
    }
    let has_other = st.sessions.iter().enumerate().any(|(i, other)| {
        i != idx
            && !other.pane_secondary
            && other.detached_window.is_none()
            && pane_profile_key(other) == key
    });
    if has_other {
        return;
    }
    let Some(tpl) = st.prefs.pane_layout.by_profile.get(&key).cloned() else {
        return;
    };
    if tpl.validate().is_err() {
        remove_pane_template_key(st, &key);
        return;
    }
    match tpl {
        PaneTemplate::Leaf => {
            remove_pane_template_key(st, &key);
        }
        PaneTemplate::Split { .. } => {
            let primary_sid = st.sessions[idx].id;
            let mut next = st.next_pane_id;
            let root = PaneNode::from_template(&tpl, primary_sid, &mut next);
            st.next_pane_id = next;
            let active_leaf = root.first_leaf_id();
            st.sessions[idx].panes = Some(PaneState { root, active_leaf });
        }
    }
}

fn sync_service_active_session(st: &mut Inner) {
    let sid = st
        .active_pane_index()
        .and_then(|i| st.sessions[i].service_sid.clone());
    st.backend.spawn_set_active(sid);
}

/// Update the focused leaf of the active tab. Returns true when changed.
fn set_active_leaf_state(st: &mut Inner, leaf_id: i32) -> bool {
    let Some(idx) = st.active_index() else {
        return false;
    };
    let Some(panes) = st.sessions[idx].panes.as_mut() else {
        return false;
    };
    if !panes.root.contains_leaf(leaf_id) || panes.active_leaf == leaf_id {
        return false;
    }
    panes.active_leaf = leaf_id;
    terminal::on_active_pane_switched(st);
    sync_service_active_session(st);
    true
}

fn register_cancelled_pending(st: &mut Inner, s: &Session) {
    if s.service_sid.is_some() || s.pending_token.is_none() {
        return;
    }
    let profile_id = Some(s.service_profile_id.clone());
    if st
        .cancelled_pending
        .iter()
        .any(|c| c.profile_id == profile_id && c.protocol == s.protocol)
    {
        return;
    }
    st.cancelled_pending.push(CancelledPending {
        profile_id,
        protocol: s.protocol,
    });
}

fn detach_and_close_session(st: &mut Inner, s: &Session) {
    detach_and_close_session_with(st, s, true);
}

fn detach_and_close_session_with(st: &mut Inner, s: &Session, register_pending: bool) {
    if let Some(term) = &s.terminal {
        term.borrow_mut().detach();
    }
    crate::graphics::on_tab_closed(st, s.service_sid.as_deref());
    if let Some(sid) = &s.service_sid {
        st.backend.spawn_close_session(sid.clone());
    } else if register_pending && s.phase == Phase::Connecting {
        register_cancelled_pending(st, s);
    }
    terminal::on_session_removed(st, s.id);
}

/// Split the currently focused leaf (new recursive UI / command palette).
fn split_active_leaf(ui: &AppWindow, st: &mut Inner, direction_code: i32) -> bool {
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再分屏");
        return false;
    };
    ensure_primary_pane_tree(st, idx);
    if st.sessions[idx].graphics() {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）仅支持单窗格；终端会话可分屏",
        );
        return false;
    }
    let Some(panes) = st.sessions[idx].panes.clone() else {
        return false;
    };
    let leaf_id = if panes.root.contains_leaf(panes.active_leaf) {
        panes.active_leaf
    } else {
        panes.root.first_leaf_id()
    };
    split_leaf_by_id(ui, st, leaf_id, direction_code)
}

fn split_leaf_by_id(ui: &AppWindow, st: &mut Inner, leaf_id: i32, direction_code: i32) -> bool {
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再分屏");
        return false;
    };
    ensure_primary_pane_tree(st, idx);
    if st.sessions[idx].graphics() {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）仅支持单窗格；终端会话可分屏",
        );
        return false;
    }
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return false;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return false;
    }
    if leaf_is_graphics(st, leaf_id) {
        notify(
            ui,
            &st.toast_gen,
            "图形会话窗格（RDP/VNC）不可再拆分，仅终端窗格可分屏",
        );
        return false;
    }
    let count = panes.root.leaf_count();
    if count >= MAX_PANES {
        notify(
            ui,
            &st.toast_gen,
            format!("最多支持 {MAX_PANES} 个终端窗格，请先关闭一个窗格"),
        );
        return false;
    }
    let dir = SplitDirection::from_code(direction_code);
    let new_leaf = alloc_pane_id(st);
    let new_split = alloc_pane_id(st);
    let res = {
        let p = st.sessions[idx].panes.as_mut().unwrap();
        p.root.split_leaf(leaf_id, dir, new_leaf, new_split, 0.5)
    };
    if let Err(e) = res {
        notify(ui, &st.toast_gen, e);
        return false;
    }
    let active_changed = {
        let p = st.sessions[idx].panes.as_mut().unwrap();
        let old = p.active_leaf;
        p.active_leaf = leaf_id;
        old != leaf_id
    };
    st.sessions[idx].pane_template_checked = true;
    if active_changed {
        terminal::on_active_pane_switched(st);
        sync_service_active_session(st);
    }
    sync_pane_template_prefs(st, idx);
    terminal::request_focus(st);
    push_workspace(ui, st);
    notify(
        ui,
        &st.toast_gen,
        format!(
            "已拆分{}：新窗格为空，请选择已打开会话或新建终端",
            dir.label()
        ),
    );
    true
}

/// Legacy `pane-split(direction)` callback: single leaf splits; root 2-leaf
/// split changes direction while preserving bindings/ratio (old selftest API).
fn split_active_pane(ui: &AppWindow, st: &mut Inner, direction_code: i32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, idx);
    if st.sessions[idx].graphics() {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）仅支持单窗格；终端会话可分屏",
        );
        return;
    }
    let Some(panes) = st.sessions[idx].panes.clone() else {
        return;
    };
    let count = panes.root.leaf_count();
    if count == 1 {
        let leaf = panes.root.first_leaf_id();
        split_leaf_by_id(ui, st, leaf, direction_code);
        return;
    }
    let dir = SplitDirection::from_code(direction_code);
    if count == 2 && panes.root.is_split() {
        let mut changed = false;
        if let Some(p) = st.sessions[idx].panes.as_mut() {
            if let PaneNode::Split { direction, .. } = &mut p.root {
                if *direction != dir {
                    *direction = dir;
                    changed = true;
                }
            }
        }
        if changed {
            st.sessions[idx].pane_template_checked = true;
            sync_pane_template_prefs(st, idx);
            terminal::request_focus(st);
            push_workspace(ui, st);
            notify(ui, &st.toast_gen, format!("已切换为{}", dir.label()));
        }
        return;
    }
    let leaf = if panes.root.contains_leaf(panes.active_leaf) {
        panes.active_leaf
    } else {
        panes.root.first_leaf_id()
    };
    split_leaf_by_id(ui, st, leaf, direction_code);
}

fn focus_leaf_callback(ui: &AppWindow, st: &mut Inner, leaf_id: i32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let exists = st.sessions[idx]
        .panes
        .as_ref()
        .is_some_and(|p| p.root.contains_leaf(leaf_id));
    if !exists {
        return;
    }
    let changed = set_active_leaf_state(st, leaf_id);
    terminal::request_focus(st);
    if changed {
        push_workspace(ui, st);
    } else {
        terminal::tick(ui, st);
    }
}

fn focus_pane_callback(ui: &AppWindow, st: &mut Inner, pane: i32) {
    let slot = pane.max(0) as usize;
    if let Some(leaf_id) = leaf_at_slot(st, slot) {
        focus_leaf_callback(ui, st, leaf_id);
    }
}

fn new_local_in_leaf(ui: &AppWindow, st: &mut Inner, leaf_id: i32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, idx);
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return;
    }
    if panes.root.leaf_binding(leaf_id).flatten().is_some() {
        notify(ui, &st.toast_gen, "该窗格已有会话，请先移出或关闭");
        return;
    }
    let local = st
        .model
        .connections
        .iter()
        .find(|c| c.protocol == Protocol::Local)
        .cloned();
    st.next_tab_id += 1;
    let sec_id = st.next_tab_id;
    let token = st.backend.next_token();
    let mut s = new_local_pending(sec_id, token, local.as_ref());
    s.pane_secondary = true;
    s.panes = None;
    s.pane_template_checked = true;
    st.sessions.push(s);
    if let Some(p) = st.sessions[idx].panes.as_mut() {
        p.root.set_leaf_binding(leaf_id, Some(sec_id));
        p.active_leaf = leaf_id;
    }
    st.sessions[idx].pane_template_checked = true;
    sync_pane_template_prefs(st, idx);
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    st.backend.spawn_new_local(token);
}

fn new_local_in_secondary_pane(ui: &AppWindow, st: &mut Inner) {
    if let Some(leaf_id) = leaf_at_slot(st, 1) {
        new_local_in_leaf(ui, st, leaf_id);
    }
}

fn connect_profile_in_leaf(ui: &AppWindow, st: &mut Inner, leaf_id: i32, profile_ui_id: i32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, idx);
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return;
    }
    if panes.root.leaf_binding(leaf_id).flatten().is_some() {
        notify(ui, &st.toast_gen, "该窗格已有会话，请先移出或关闭");
        return;
    }
    let Some(conn) = st.model.find(profile_ui_id).cloned() else {
        notify(ui, &st.toast_gen, "找不到所选连接配置");
        return;
    };
    if matches!(conn.protocol, Protocol::Rdp | Protocol::Vnc) {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）仅支持单窗格，请从首页在新标签中打开",
        );
        return;
    }
    st.next_tab_id += 1;
    let sid = st.next_tab_id;
    let token = st.backend.next_token();
    let service_id = conn.service_id.clone();
    let mut s = new_session_from_conn(sid, token, &conn);
    s.smb_wmi = profile_smb_wmi(&st.backend, &conn.service_id);
    s.pane_secondary = true;
    s.panes = None;
    s.pane_template_checked = true;
    st.sessions.push(s);
    if let Some(p) = st.sessions[idx].panes.as_mut() {
        p.root.set_leaf_binding(leaf_id, Some(sid));
        p.active_leaf = leaf_id;
    }
    st.sessions[idx].pane_template_checked = true;
    sync_pane_template_prefs(st, idx);
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    st.backend.spawn_connect(token, service_id);
}

fn move_session_into_leaf(ui: &AppWindow, st: &mut Inner, leaf_id: i32, source_id: i32) {
    let primary_id = st.active_sid;
    if primary_id < 0 {
        return;
    }
    let Some(primary_idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, primary_idx);
    let Some(panes) = st.sessions[primary_idx].panes.as_ref() else {
        return;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return;
    }
    if panes.root.leaf_binding(leaf_id).flatten().is_some() {
        notify(ui, &st.toast_gen, "该窗格已有会话，请先移出或关闭");
        return;
    }
    if source_id == primary_id {
        return;
    }
    let Some(src_idx) = st
        .sessions
        .iter()
        .position(|s| s.id == source_id && !s.pane_secondary && s.detached_window.is_none())
    else {
        return;
    };
    if st.sessions[src_idx].graphics() {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）暂不支持移入分屏窗格，仅终端会话可分屏",
        );
        return;
    }
    let src_leaf_count = st.sessions[src_idx]
        .panes
        .as_ref()
        .map(|p| p.root.leaf_count())
        .unwrap_or(1);
    if src_leaf_count > 1 {
        notify(
            ui,
            &st.toast_gen,
            "仅支持移入单叶标签会话，请先关闭该标签的分屏窗格",
        );
        return;
    }
    let source_name = st.sessions[src_idx].name.clone();
    let source_key = pane_profile_key(&st.sessions[src_idx]);
    let target_key = pane_profile_key(&st.sessions[primary_idx]);
    st.sessions[src_idx].panes = None;
    st.sessions[src_idx].pane_secondary = true;
    st.sessions[src_idx].pane_template_checked = true;
    if let Some(p) = st.sessions[primary_idx].panes.as_mut() {
        p.root.set_leaf_binding(leaf_id, Some(source_id));
        p.active_leaf = leaf_id;
    }
    st.sessions[primary_idx].pane_template_checked = true;
    if !source_key.is_empty() && source_key != target_key {
        remove_pane_template_key(st, &source_key);
    }
    sync_pane_template_prefs(st, primary_idx);
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    push_home(ui, st);
    notify(
        ui,
        &st.toast_gen,
        format!("已将标签「{source_name}」移入窗格"),
    );
}

fn close_leaf_and_cleanup(ui: &AppWindow, st: &mut Inner, leaf_id: i32) {
    let Some(top_idx) = st.active_index() else {
        return;
    };
    let top_id = st.sessions[top_idx].id;
    ensure_primary_pane_tree(st, top_idx);
    let Some(panes) = st.sessions[top_idx].panes.clone() else {
        return;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return;
    }
    if panes.root.leaf_count() <= 1 {
        close_tab(ui, st, top_id);
        return;
    }
    let mut probe = panes.root.clone();
    let removal = probe.remove_leaf(leaf_id);
    if !removal.removed {
        return;
    }
    let Some(new_root) = removal.node else {
        close_tab(ui, st, top_id);
        return;
    };
    let new_active = if panes.active_leaf != leaf_id && new_root.contains_leaf(panes.active_leaf) {
        panes.active_leaf
    } else {
        removal
            .neighbor_leaf
            .filter(|id| new_root.contains_leaf(*id))
            .unwrap_or_else(|| new_root.first_leaf_id())
    };
    let old_key = pane_profile_key(&st.sessions[top_idx]);
    terminal::on_leaf_removed(st, leaf_id);

    if removal.removed_sid == Some(top_id) {
        let promote_leaf = if matches!(new_root.leaf_binding(new_active), Some(Some(_))) {
            Some(new_active)
        } else {
            new_root
                .ordered_leaves()
                .into_iter()
                .find(|(_, sid)| sid.is_some())
                .map(|(id, _)| id)
        };
        let Some(promote_leaf) = promote_leaf else {
            close_tab(ui, st, top_id);
            return;
        };
        let Some(promote_id) = new_root.leaf_binding(promote_leaf).flatten() else {
            close_tab(ui, st, top_id);
            return;
        };
        if let Some(pos) = st
            .sessions
            .iter()
            .position(|s| s.id == top_id && !s.pane_secondary)
        {
            let old = st.sessions.remove(pos);
            if st.file_editor.as_ref().and_then(|e| e.tab_id) == Some(old.id) {
                st.file_editor = None;
                st.file_editor_open = false;
                push_file_editor(ui, st);
            }
            detach_and_close_session(st, &old);
        }
        let Some(new_pos) = st.sessions.iter().position(|s| s.id == promote_id) else {
            return;
        };
        let promoted_key = pane_profile_key(&st.sessions[new_pos]);
        st.sessions[new_pos].pane_secondary = false;
        st.sessions[new_pos].panes = Some(PaneState {
            root: new_root,
            active_leaf: new_active,
        });
        st.sessions[new_pos].pane_template_checked = true;
        st.active_sid = promote_id;
        remove_pane_template_key(st, &old_key);
        if promoted_key != old_key {
            remove_pane_template_key(st, &promoted_key);
        }
        sync_pane_template_prefs(st, new_pos);
        terminal::on_active_pane_switched(st);
        terminal::request_focus(st);
        sync_service_active_session(st);
        push_workspace(ui, st);
        notify(ui, &st.toast_gen, "已关闭主窗格，剩余窗格提升为主窗格");
        return;
    }

    if let Some(rid) = removal.removed_sid {
        if let Some(pos) = st.sessions.iter().position(|s| s.id == rid) {
            let removed = st.sessions.remove(pos);
            if st.file_editor.as_ref().and_then(|e| e.tab_id) == Some(rid) {
                st.file_editor = None;
                st.file_editor_open = false;
                push_file_editor(ui, st);
            }
            let removed_key = pane_profile_key(&removed);
            detach_and_close_session(st, &removed);
            if !removed_key.is_empty() && removed_key != old_key {
                remove_pane_template_key(st, &removed_key);
            }
        }
    }
    if let Some(ti) = st
        .sessions
        .iter()
        .position(|s| s.id == top_id && !s.pane_secondary)
    {
        if let Some(p) = st.sessions[ti].panes.as_mut() {
            p.root = new_root;
            p.active_leaf = new_active;
        }
        st.sessions[ti].pane_template_checked = true;
        sync_pane_template_prefs(st, ti);
    }
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    notify(ui, &st.toast_gen, "已关闭窗格");
}

fn pick_next_top_tab(st: &Inner, after: i32) -> Option<i32> {
    st.sessions
        .iter()
        .filter(|s| !s.pane_secondary && s.detached_window.is_none() && s.id != after)
        .map(|s| s.id)
        .next_back()
}

/// 把绑定到 `leaf_id` 的终端会话从当前标签窗格树和 `st.sessions` 中取出，
/// 交给独立窗口接管；**不会关闭**真实的服务会话。
/// 成功返回被移出的会话，窗格不存在时返回 `None`。
fn extract_leaf_session_for_detach(
    ui: &AppWindow,
    st: &mut Inner,
    top_idx: usize,
    leaf_id: i32,
) -> Option<Session> {
    let top_id = st.sessions.get(top_idx)?.id;
    let panes = st.sessions[top_idx].panes.clone()?;

    // ── 单叶标签：整标签一起移出 ───────────────────────────────────────────
    if panes.root.leaf_count() <= 1 {
        let idx = st
            .sessions
            .iter()
            .position(|s| s.id == top_id && !s.pane_secondary)?;
        let moved = st.sessions.remove(idx);
        let key = pane_profile_key(&moved);
        if !key.is_empty() {
            remove_pane_template_key(st, &key);
        }
        handoff_moved_session(ui, st, &moved);
        terminal::on_leaf_removed(st, leaf_id);
        let was_active = st.active_sid == top_id;
        if was_active {
            let next = pick_next_top_tab(st, top_id);
            st.active_sid = next.unwrap_or(-1);
            if st.top_level_session_count() == 0 {
                st.page = 0;
                terminal::clear_focus(st);
            } else {
                terminal::on_active_pane_switched(st);
                terminal::request_focus(st);
                sync_service_active_session(st);
            }
        }
        if st.top_level_session_count() == 0 {
            st.backend.spawn_set_active(None);
        }
        push_workspace(ui, st);
        push_home(ui, st);
        return Some(moved);
    }

    // ── 多叶窗格树：移除目标叶并塌缩父节点 ────────────────────────────────
    let mut probe = panes.root.clone();
    let removal = probe.remove_leaf(leaf_id);
    if !removal.removed {
        return None;
    }
    let new_root = removal.node?;
    let new_active = if panes.active_leaf != leaf_id && new_root.contains_leaf(panes.active_leaf) {
        panes.active_leaf
    } else {
        removal
            .neighbor_leaf
            .filter(|id| new_root.contains_leaf(*id))
            .unwrap_or_else(|| new_root.first_leaf_id())
    };
    let old_key = pane_profile_key(&st.sessions[top_idx]);
    terminal::on_leaf_removed(st, leaf_id);

    // ── 被移出的是标签主会话：提升相邻已绑定窗格为新主标签 ────────────────
    if removal.removed_sid == Some(top_id) {
        let promote_leaf = if matches!(new_root.leaf_binding(new_active), Some(Some(_))) {
            Some(new_active)
        } else {
            new_root
                .ordered_leaves()
                .into_iter()
                .find(|(_, sid)| sid.is_some())
                .map(|(id, _)| id)
        };
        let promote_sid = promote_leaf.and_then(|lid| new_root.leaf_binding(lid).flatten());
        let moved_pos = st
            .sessions
            .iter()
            .position(|s| s.id == top_id && !s.pane_secondary)?;
        let moved = st.sessions.remove(moved_pos);
        handoff_moved_session(ui, st, &moved);
        let was_active = st.active_sid == top_id;
        remove_pane_template_key(st, &old_key);

        if let Some(promote_sid) = promote_sid {
            let pos = st.sessions.iter().position(|s| s.id == promote_sid)?;
            let promoted_key = pane_profile_key(&st.sessions[pos]);
            st.sessions[pos].pane_secondary = false;
            st.sessions[pos].panes = Some(PaneState {
                root: new_root,
                active_leaf: new_active,
            });
            st.sessions[pos].pane_template_checked = true;
            if promoted_key != old_key {
                remove_pane_template_key(st, &promoted_key);
            }
            sync_pane_template_prefs(st, pos);
            if was_active {
                st.active_sid = promote_sid;
                terminal::on_active_pane_switched(st);
                terminal::request_focus(st);
                sync_service_active_session(st);
            }
        } else {
            // 树上已没有任何已绑定会话：丢弃只剩空叶的标签壳。
            if was_active {
                let next = pick_next_top_tab(st, top_id);
                st.active_sid = next.unwrap_or(-1);
                if st.top_level_session_count() == 0 {
                    st.page = 0;
                    terminal::clear_focus(st);
                    st.backend.spawn_set_active(None);
                } else {
                    terminal::on_active_pane_switched(st);
                    terminal::request_focus(st);
                    sync_service_active_session(st);
                }
            }
        }
        push_workspace(ui, st);
        push_home(ui, st);
        return Some(moved);
    }

    // ── 被移出的是次级窗格会话：原标签主会话保留 ──────────────────────────
    let removed_sid = removal.removed_sid?;
    let removed_pos = st
        .sessions
        .iter()
        .position(|s| s.id == removed_sid && s.pane_secondary)
        .or_else(|| st.sessions.iter().position(|s| s.id == removed_sid))?;
    let moved = st.sessions.remove(removed_pos);
    handoff_moved_session(ui, st, &moved);
    let removed_key = pane_profile_key(&moved);
    if !removed_key.is_empty() && removed_key != old_key {
        remove_pane_template_key(st, &removed_key);
    }
    let ti = st
        .sessions
        .iter()
        .position(|s| s.id == top_id && !s.pane_secondary)?;
    if let Some(p) = st.sessions[ti].panes.as_mut() {
        p.root = new_root;
        p.active_leaf = new_active;
    }
    st.sessions[ti].pane_template_checked = true;
    sync_pane_template_prefs(st, ti);
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    push_home(ui, st);
    Some(moved)
}

/// 释放会话离开本窗口时的界面侧终端绑定与缓存，但**不关闭**服务会话。
fn handoff_moved_session(ui: &AppWindow, st: &mut Inner, s: &Session) {
    if let Some(term) = &s.terminal {
        term.borrow_mut().detach();
    }
    if let Some(sid) = &s.service_sid {
        if st.metrics_watched.as_deref() == Some(sid.as_str()) {
            let _ = st.backend.service().set_metrics_watch(sid, false);
            st.metrics_watched = None;
        }
    }
    if st.file_editor.as_ref().and_then(|e| e.tab_id) == Some(s.id) {
        st.file_editor = None;
        st.file_editor_open = false;
        push_file_editor(ui, st);
    }
    terminal::on_session_removed(st, s.id);
}

/// 把当前焦点（或指定）的真实终端窗格分离到新的顶层窗口。
/// Open a dedicated floating window for a container terminal instead of adding
/// a tab to the current window. The session is bound to the container context so
/// the files panel uses the in-container file channel; host-only surfaces
/// (monitor, port forwarding) remain hidden.
fn open_container_window(
    ui: &AppWindow,
    st: &mut Inner,
    title: String,
    command: String,
    container: jsh_app_service::HostContainer,
) -> bool {
    let Some(cur_idx) = st.active_index() else {
        return false;
    };
    let service_profile_id = st.sessions[cur_idx].service_profile_id.clone();
    let Some(conn) = st
        .model
        .connections
        .iter()
        .find(|c| c.service_id == service_profile_id)
        .cloned()
    else {
        notify(ui, &st.toast_gen, "当前会话缺少连接配置，无法打开容器窗口");
        return false;
    };
    if conn.protocol != Protocol::Ssh {
        notify(ui, &st.toast_gen, "仅 SSH 会话支持打开容器终端窗口");
        return false;
    }

    let ui2 = match AppWindow::new() {
        Ok(w) => w,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("创建容器窗口失败：{e}"));
            return false;
        }
    };
    let inner2 = wire_ui(&ui2, st.backend.clone());
    let window_id = next_detached_window_id();
    ui2.window()
        .set_size(slint::LogicalSize::new(1120.0, 760.0));
    {
        let weak_close = ui2.as_weak();
        let inner_close = inner2.clone();
        ui2.window().on_close_requested(move || {
            if let Some(ui_close) = weak_close.upgrade() {
                if let Ok(mut st_close) = inner_close.try_borrow_mut() {
                    return handle_window_close_requested(&ui_close, &mut st_close);
                }
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    if !HEADLESS_TEST.with(|h| h.get()) {
        if let Err(e) = ui2.show() {
            let _ = ui2.hide();
            notify(ui, &st.toast_gen, format!("显示容器窗口失败：{e}"));
            return false;
        }
    }
    let opacity = inner2.borrow().settings_saved.window_opacity;
    if !apply_window_opacity(&ui2, opacity) {
        let weak = ui2.as_weak();
        let inner_op = inner2.clone();
        slint::Timer::single_shot(Duration::from_millis(0), move || {
            if let Some(ui) = weak.upgrade() {
                let opacity = inner_op.borrow().settings_saved.window_opacity;
                apply_window_opacity(&ui, opacity);
            }
        });
    }

    let token = st.backend.next_token();
    let service_id = conn.service_id.clone();
    {
        let mut st2 = inner2.borrow_mut();
        st2.detached_window_id = Some(window_id);
        st2.container_window = true;
        st2.next_tab_id = 1;
        let mut sess = new_session_from_conn(1, token, &conn);
        sess.name = title.clone();
        sess.custom_title = Some(title.clone());
        sess.files_open = true;
        sess.right_panel = 0;
        st2.sessions.push(sess);
        st2.active_sid = 1;
        st2.page = 1;
        st2.right_panel_input_focused = false;
        push_home(&ui2, &st2);
        push_workspace(&ui2, &mut st2);
    }

    let weak = ui2.as_weak();
    DETACHED_WINDOWS.with(|reg| {
        reg.borrow_mut().push(DetachedWindowEntry {
            id: window_id,
            ui: ui2,
            weak,
            inner: inner2,
            events: VecDeque::new(),
            closing: false,
        });
    });
    st.backend
        .spawn_connect_container(token, service_id, command, container);
    true
}

fn detach_leaf_to_window(ui: &AppWindow, st: &mut Inner, leaf_id: Option<i32>) -> bool {
    let Some(top_idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再分离窗口");
        return false;
    };
    ensure_primary_pane_tree(st, top_idx);
    let Some(panes) = st.sessions[top_idx].panes.clone() else {
        return false;
    };
    let target_leaf = leaf_id.unwrap_or(panes.active_leaf);
    if !panes.root.contains_leaf(target_leaf) {
        return false;
    }
    let Some(Some(bound_sid)) = panes.root.leaf_binding(target_leaf) else {
        notify(ui, &st.toast_gen, "空窗格不能分离到新窗口");
        return false;
    };
    let Some(sess_pos) = st.sessions.iter().position(|s| s.id == bound_sid) else {
        return false;
    };
    if st.sessions[sess_pos].graphics() {
        notify(ui, &st.toast_gen, "图形会话（RDP/VNC）暂不支持分离到新窗口");
        return false;
    }
    if st.sessions[sess_pos].phase != Phase::Ready || st.sessions[sess_pos].service_sid.is_none() {
        notify(ui, &st.toast_gen, "请等待会话就绪后再分离窗口");
        return false;
    }

    // 先创建第二个 Slint 窗口再修改主窗口状态：创建失败时原标签保持不动。
    let ui2 = match AppWindow::new() {
        Ok(w) => w,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("创建独立窗口失败：{e}"));
            return false;
        }
    };
    let inner2 = wire_ui(&ui2, st.backend.clone());
    let window_id = next_detached_window_id();
    ui2.window()
        .set_size(slint::LogicalSize::new(1120.0, 760.0));
    // 系统关闭请求：独立窗口默认把会话交还主窗口（合并），而不是终止会话。
    {
        let weak_close = ui2.as_weak();
        let inner_close = inner2.clone();
        ui2.window().on_close_requested(move || {
            if let Some(ui_close) = weak_close.upgrade() {
                if let Ok(mut st_close) = inner_close.try_borrow_mut() {
                    return handle_window_close_requested(&ui_close, &mut st_close);
                }
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    // Show the new window before mutating main state so a show failure leaves
    // the original pane/session untouched.
    if !HEADLESS_TEST.with(|h| h.get()) {
        if let Err(e) = ui2.show() {
            let _ = ui2.hide();
            notify(ui, &st.toast_gen, format!("显示独立窗口失败：{e}"));
            return false;
        }
    }

    let opacity = inner2.borrow().settings_saved.window_opacity;
    if !apply_window_opacity(&ui2, opacity) {
        let weak = ui2.as_weak();
        let inner_op = inner2.clone();
        slint::Timer::single_shot(Duration::from_millis(0), move || {
            if let Some(ui) = weak.upgrade() {
                let opacity = inner_op.borrow().settings_saved.window_opacity;
                apply_window_opacity(&ui, opacity);
            }
        });
    }

    let Some(moved) = extract_leaf_session_for_detach(ui, st, top_idx, target_leaf) else {
        let _ = ui2.hide();
        notify(ui, &st.toast_gen, "分离窗格失败：目标窗格已不存在");
        return false;
    };
    let moved_id = moved.id;
    let moved_name = moved.name.clone();

    {
        let mut st2 = inner2.borrow_mut();
        st2.detached_window_id = Some(window_id);
        st2.next_tab_id = st2.next_tab_id.max(moved_id + 1);
        st2.sessions.push(moved);
        let idx = st2.sessions.len() - 1;
        st2.sessions[idx].panes = None;
        st2.sessions[idx].pane_secondary = false;
        st2.sessions[idx].pane_template_checked = true;
        st2.sessions[idx].detached_window = None;
        st2.active_sid = moved_id;
        st2.page = 1;
        ensure_primary_pane_tree(&mut st2, idx);
        if let Some(term) = st2.sessions[idx].terminal.clone() {
            terminal::adopt_session_clipboard(&st2, &term);
        }
        push_home(&ui2, &st2);
        push_workspace(&ui2, &mut st2);
    }

    let weak = ui2.as_weak();
    DETACHED_WINDOWS.with(|reg| {
        reg.borrow_mut().push(DetachedWindowEntry {
            id: window_id,
            ui: ui2,
            weak,
            inner: inner2,
            events: VecDeque::new(),
            closing: false,
        });
    });
    notify(
        ui,
        &st.toast_gen,
        format!("已将「{moved_name}」分离到新窗口"),
    );
    true
}

/// 关闭单个独立顶层窗口，并回收它持有的服务会话。
fn close_detached_window(ui: &AppWindow, st: &mut Inner, window_id: i32) {
    let sids = collect_sids(st);
    let pending_cancellations: Vec<CancelledPending> = st
        .sessions
        .iter()
        .filter(|s| s.service_sid.is_none() && s.pending_token.is_some())
        .map(|s| CancelledPending {
            profile_id: Some(s.service_profile_id.clone()),
            protocol: s.protocol,
        })
        .collect();
    if !pending_cancellations.is_empty() {
        MAIN_WINDOW.with(|slot| {
            if let Some((_, main_inner)) = slot.borrow().as_ref() {
                if let Ok(mut main_st) = main_inner.try_borrow_mut() {
                    for c in pending_cancellations {
                        if !main_st
                            .cancelled_pending
                            .iter()
                            .any(|x| x.profile_id == c.profile_id && x.protocol == c.protocol)
                        {
                            main_st.cancelled_pending.push(c);
                        }
                    }
                }
            }
        });
    }
    for session in &st.sessions {
        if let Some(term) = &session.terminal {
            term.borrow_mut().detach();
        }
    }
    terminal::shutdown(st);
    for sid in sids {
        st.backend.spawn_close_session(sid);
    }
    st.sessions.clear();
    st.active_sid = -1;
    st.page = 0;
    st.detached_window_id = None;
    let _ = ui.hide();
    DETACHED_WINDOWS.with(|reg| {
        if let Some(entry) = reg.borrow_mut().iter_mut().find(|e| e.id == window_id) {
            entry.closing = true;
            entry.events.clear();
        }
    });
}

/// 退出应用时关闭并隐藏所有独立窗口，返回它们仍需由服务关闭的会话 sid。
fn shutdown_detached_sessions() -> Vec<String> {
    let mut sids = Vec::new();
    DETACHED_WINDOWS.with(|reg| {
        let mut reg = reg.borrow_mut();
        for entry in reg.iter_mut().filter(|e| !e.closing) {
            if let Ok(mut dst) = entry.inner.try_borrow_mut() {
                sids.extend(collect_sids(&dst));
                terminal::shutdown(&mut dst);
                dst.sessions.clear();
                dst.active_sid = -1;
                dst.page = 0;
                dst.detached_window_id = None;
            }
            entry.closing = true;
            entry.events.clear();
            let _ = entry.ui.hide();
        }
    });
    sids
}

/// 截图预览专用：把当前标签焦点窗格分离到独立窗口。
pub fn detach_preview_leaf(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> bool {
    let mut st = inner.borrow_mut();
    detach_leaf_to_window(ui, &mut st, None)
}

/// 把独立窗口里的全部标签/会话合并回主窗口，作为新的顶层标签；
/// 合并时重映射本地会话 id，避免与主窗口后来新建的会话冲突。
fn merge_detached_to_main(ui2: &AppWindow, st2: &mut Inner) -> bool {
    let Some(window_id) = st2.detached_window_id else {
        return false;
    };
    let Some((main_ui, main_inner)) = with_main_window(|ui, inner| (ui.as_weak(), inner.clone()))
    else {
        return false;
    };
    let Some(main_ui) = main_ui.upgrade() else {
        return false;
    };

    let mut main_st = main_inner.borrow_mut();
    let mut imported_active: Option<i32> = None;
    let mut moved_count = 0usize;

    let top_ids: Vec<i32> = st2
        .sessions
        .iter()
        .filter(|s| !s.pane_secondary)
        .map(|s| s.id)
        .collect();
    for old_top in top_ids {
        let Some(pos) = st2
            .sessions
            .iter()
            .position(|s| s.id == old_top && !s.pane_secondary)
        else {
            continue;
        };
        let mut old_ids = vec![old_top];
        if let Some(p) = st2.sessions[pos].panes.as_ref() {
            for sid in p.root.session_ids() {
                if !old_ids.contains(&sid) {
                    old_ids.push(sid);
                }
            }
        }
        // 在主窗口分配新的本地会话 id，防止与独立窗口自增 id 撞号。
        let mut map: HashMap<i32, i32> = HashMap::new();
        for old in &old_ids {
            main_st.next_tab_id += 1;
            map.insert(*old, main_st.next_tab_id);
        }
        for old in &old_ids {
            let Some(spos) = st2.sessions.iter().position(|s| s.id == *old) else {
                continue;
            };
            let mut sess = st2.sessions.remove(spos);
            let new_id = map[old];
            sess.id = new_id;
            sess.pane_secondary = *old != old_top;
            sess.detached_window = None;
            if let Some(p) = sess.panes.as_mut() {
                p.root.remap_sessions(&map);
                main_st.next_pane_id = main_st.next_pane_id.max(p.root.max_node_id());
            }
            if let Some(term) = &sess.terminal {
                term.borrow_mut().detach();
                terminal::adopt_session_clipboard(&main_st, term);
            }
            terminal::on_session_removed(st2, *old);
            if *old == old_top {
                imported_active = Some(new_id);
            }
            main_st.sessions.push(sess);
            moved_count += 1;
        }
    }

    st2.sessions.clear();
    st2.active_sid = -1;
    st2.page = 0;
    st2.detached_window_id = None;
    let _ = ui2.hide();
    DETACHED_WINDOWS.with(|reg| {
        if let Some(entry) = reg.borrow_mut().iter_mut().find(|e| e.id == window_id) {
            entry.closing = true;
            entry.events.clear();
        }
    });

    if moved_count > 0 {
        if let Some(active) = imported_active {
            main_st.active_sid = active;
            main_st.page = 1;
        }
        terminal::on_active_pane_switched(&mut main_st);
        terminal::request_focus(&mut main_st);
        sync_service_active_session(&mut main_st);
        push_home(&main_ui, &main_st);
        push_workspace(&main_ui, &mut main_st);
    }
    if !HEADLESS_TEST.with(|h| h.get()) {
        let _ = main_ui.show();
        main_ui.window().set_minimized(false);
    }
    true
}

/// 把属于独立窗口会话的 UI 事件转投到对应窗口队列。
/// 返回 `true` 表示该事件已由独立窗口消费，主窗口不再处理；
/// `ProfilesChanged / Error / Info` 属于广播事件，主窗口与独立窗口都会收到。
fn route_event_to_detached(ev: &UiEvent, main: &Rc<RefCell<Inner>>) -> bool {
    let broadcast = matches!(
        ev,
        UiEvent::ProfilesChanged
            | UiEvent::SessionSnapshot { .. }
            | UiEvent::Error { .. }
            | UiEvent::Info { .. }
            | UiEvent::Transfer { .. }
    );
    let owned_sid = event_primary_sid(ev);
    DETACHED_WINDOWS.with(|reg| {
        let mut reg = reg.borrow_mut();
        if broadcast {
            for det in reg.iter_mut().filter(|e| !e.closing) {
                det.events.push_back(ev.clone());
            }
            return false;
        }
        // 按服务会话 id 归属（终端输出、会话状态、指标、AI、剪贴板等）。
        if let Some(sid) = owned_sid {
            for det in reg.iter_mut().filter(|e| !e.closing) {
                let owned = det
                    .inner
                    .borrow()
                    .sessions
                    .iter()
                    .any(|s| s.service_sid.as_deref() == Some(sid.as_str()))
                    || dir_request_token_matches(&det.inner.borrow(), ev, sid.as_str());
                if owned {
                    det.events.push_back(ev.clone());
                    return true;
                }
            }
            if let UiEvent::SessionReady { profile_id, .. } = ev {
                let main_pending = main
                    .try_borrow()
                    .ok()
                    .is_some_and(|st| session_ready_pending_matches(&st, profile_id.as_deref()));
                if !main_pending {
                    for det in reg.iter_mut().filter(|e| !e.closing) {
                        let owned = det.inner.try_borrow().ok().is_some_and(|st| {
                            session_ready_pending_matches(&st, profile_id.as_deref())
                                || session_ready_cancelled_matches(&st, profile_id.as_deref())
                        });
                        if owned {
                            det.events.push_back(ev.clone());
                            return true;
                        }
                    }
                }
            }
            return false;
        }
        // 无会话 id 的事件按 token 归属：连接完成 / 异步文件任务。
        match ev {
            UiEvent::ConnectDone { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .borrow()
                        .sessions
                        .iter()
                        .any(|s| s.pending_token == Some(*token));
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::ConnectionTestDone { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| *token != 0 && st.editor_test_token == *token);
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::AgentIdentities { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| *token != 0 && st.editor_agent_token == *token);
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::AiProbeDone { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| *token != 0 && st.ai_probe_token == *token);
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::VaultDone { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| *token != 0 && st.vault_token == *token);
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::SettingsAsync(inner_ev) => {
                let owned = |st: &Inner| match inner_ev {
                    SettingsAsync::McpCall { token, .. } => {
                        *token != 0 && st.extra_ui.mcp_call_token == *token
                    }
                    SettingsAsync::McpConnect { id, .. }
                    | SettingsAsync::McpDisconnect { id, .. } => st.extra_ui.mcp_busy.contains(id),
                    SettingsAsync::McpTools { id, .. } => st.extra_ui.mcp_status.contains_key(id),
                    SettingsAsync::SmbRamStatus(_) | SettingsAsync::SmbRamEnable(_) => {
                        st.smb_ram_busy
                    }
                    SettingsAsync::McpHttpApply(_) | SettingsAsync::McpHttpRotate(_) => {
                        st.extra_ui.http_busy
                    }
                    SettingsAsync::VaultChange(_) | SettingsAsync::VaultExport(_) => {
                        st.extra_ui.vault_aux_busy
                    }
                    SettingsAsync::McpStatus(_) => false,
                };
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let hit = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| owned(&st));
                    if hit {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::FileDone { token, job, .. } | UiEvent::FileContent { token, job, .. } => {
                let job_sid = file_job_service_sid(job);
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let inner = det.inner.borrow();
                    let owned = inner.pending_file_ops.contains_key(token)
                        || job_sid.as_deref().is_some_and(|sid| {
                            inner
                                .sessions
                                .iter()
                                .any(|s| s.service_sid.as_deref() == Some(sid))
                        });
                    if owned {
                        drop(inner);
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::FileInspected { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let inner = det.inner.borrow();
                    let owned = inner
                        .file_editor
                        .as_ref()
                        .is_some_and(|ed| ed.load_token == *token);
                    if owned {
                        drop(inner);
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::ReconnectDone { token, tab_id, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let inner = det.inner.borrow();
                    let owned = inner.sessions.iter().any(|s| {
                        s.id == *tab_id && s.reconnect_token == *token && *token != 0
                    });
                    if owned {
                        drop(inner);
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            _ => {}
        }
        false
    })
}

/// Pending-connect match used when SessionReady has no bound service_sid yet.
fn session_ready_pending_matches(st: &Inner, profile_id: Option<&str>) -> bool {
    let Some(pid) = profile_id else {
        return false;
    };
    if st.sessions.iter().any(|s| {
        s.service_sid.is_none() && s.pending_token.is_some() && s.service_profile_id == pid
    }) {
        return true;
    }
    let resolved_local = st
        .model
        .find_by_service_id(pid)
        .is_some_and(|c| c.protocol == Protocol::Local);
    resolved_local
        && st.sessions.iter().any(|s| {
            s.service_sid.is_none() && s.pending_token.is_some() && s.protocol == Protocol::Local
        })
}

/// Match a SessionReady that belongs to a pending tab already closed in this
/// window (registered cancellation), so the owning window closes it instead of
/// letting the main window resurrect it as a new tab.
fn session_ready_cancelled_matches(st: &Inner, profile_id: Option<&str>) -> bool {
    let Some(pid) = profile_id else {
        return false;
    };
    let resolved_proto = st.model.find_by_service_id(pid).map(|c| c.protocol);
    st.cancelled_pending.iter().any(|c| {
        let by_id = c
            .profile_id
            .as_deref()
            .is_some_and(|a| !a.is_empty() && a == pid);
        by_id || (c.protocol == Protocol::Local && resolved_proto == Some(Protocol::Local))
    })
}

fn event_primary_sid(ev: &UiEvent) -> Option<String> {
    match ev {
        UiEvent::SessionReady { session_id, .. }
        | UiEvent::SessionState { session_id, .. }
        | UiEvent::AuthReport { session_id, .. }
        | UiEvent::TerminalOutput { session_id, .. }
        | UiEvent::ShellCwd { session_id, .. }
        | UiEvent::DirListFailed { session_id, .. }
        | UiEvent::SudoState { session_id, .. }
        | UiEvent::HostTargets { session_id, .. }
        | UiEvent::HostTargetsAction { session_id, .. }
        | UiEvent::RdpClipboard { session_id, .. }
        | UiEvent::RdpFiles { session_id, .. } => Some(session_id.clone()),
        UiEvent::DirListing { session_id, .. } => session_id.clone(),
        UiEvent::Metrics { sid, .. } => Some(sid.clone()),
        UiEvent::AiThinking {
            session_id: Some(sid),
            ..
        }
        | UiEvent::AiToken {
            session_id: Some(sid),
            ..
        }
        | UiEvent::AiToolCall {
            session_id: Some(sid),
            ..
        }
        | UiEvent::AiDone {
            session_id: Some(sid),
            ..
        } => Some(sid.clone()),
        _ => None,
    }
}

fn file_job_service_sid(job: &FileJob) -> Option<String> {
    match job {
        FileJob::Mkdir { sid, .. }
        | FileJob::Rename { sid, .. }
        | FileJob::Remove { sid, .. }
        | FileJob::Chmod { sid, .. }
        | FileJob::Upload { sid, .. }
        | FileJob::Download { sid, .. }
        | FileJob::ReadFile { sid, .. }
        | FileJob::Inspect { sid, .. }
        | FileJob::WriteFile { sid, .. } => sid.clone(),
        _ => None,
    }
}

/// 目录事件未带 session_id（如 SMB）时，按会话请求 token 归属。
fn dir_request_token_matches(st: &Inner, ev: &UiEvent, sid: &str) -> bool {
    let UiEvent::DirListing {
        client_token,
        session_id: None,
        ..
    } = ev
    else {
        return false;
    };
    st.sessions
        .iter()
        .any(|s| s.service_sid.as_deref() == Some(sid) && s.dir_request_token == *client_token)
}

/// 每次界面泵（约 20 ms）为所有独立窗口分发排队事件并刷新一次终端/图形状态。
fn pump_detached_windows() -> bool {
    // 在回调之外回收上一轮已关闭/合并的窗口强句柄，避免在回调内销毁自身。
    DETACHED_WINDOWS.with(|reg| reg.borrow_mut().retain(|e| !e.closing));
    let count = DETACHED_WINDOWS.with(|reg| reg.borrow().len());
    if count == 0 {
        return false;
    }
    let mut any = false;
    for i in 0..count {
        let item = DETACHED_WINDOWS.with(|reg| {
            let mut reg = reg.borrow_mut();
            let entry = reg.get_mut(i)?;
            let weak = entry.weak.clone();
            let inner = entry.inner.clone();
            let events: Vec<UiEvent> = entry.events.drain(..).collect();
            Some((weak, inner, events))
        });
        let Some((weak, inner, events)) = item else {
            continue;
        };
        let Some(ui) = weak.upgrade() else {
            continue;
        };
        let pending_drop = sync_os_drag_state(&ui, &inner);
        if !pending_drop.is_empty() {
            handle_os_dropped_paths(&ui, &inner, pending_drop);
            any = true;
        }
        let mut pending_actions: Vec<Box<dyn FnOnce(&AppWindow)>> = Vec::new();
        {
            let mut st = inner.borrow_mut();
            st.toast_gen.expire(&ui);
            // 双向同步：任一窗口保存设置后广播；独立窗口打开中的未保存草稿不被覆盖。
            if apply_settings_broadcast(&ui, &mut st) {
                any = true;
            }
            if !events.is_empty() {
                any = true;
                let mut toasts: Vec<String> = Vec::new();
                let mut need_home = false;
                let mut need_ws = false;
                for ev in events {
                    if st.detached_window_id.is_none() {
                        break;
                    }
                    handle_ui_event(&ui, &mut st, ev, &mut toasts, &mut need_home, &mut need_ws);
                }
                if st.detached_window_id.is_some() {
                    if need_home {
                        reload_home(&ui, &mut st);
                    }
                    if need_ws {
                        push_workspace(&ui, &mut st);
                    }
                    terminal::tick(&ui, &mut st);
                    if st.tabs_dirty {
                        st.tabs_dirty = false;
                        push_workspace(&ui, &mut st);
                    }
                    crate::graphics::sync(&ui, &mut st);
                    expire_closed_tabs(&mut st);
                    for t in toasts {
                        notify(&ui, &st.toast_gen, t);
                    }
                    let ats = std::mem::take(&mut st.pending_action_toasts);
                    for a in ats {
                        notify_styled(
                            &ui,
                            &st.toast_gen,
                            a.text,
                            0,
                            &a.action_label,
                            a.action_kind,
                            a.ttl_ms,
                        );
                    }
                    if st.page == 1
                        && st.transfers_dirty
                        && st.transfers_last_ui.elapsed() >= Duration::from_millis(200)
                    {
                        refresh_transfers(&mut st);
                        push_transfers_ui(&ui, &st);
                        st.transfers_last_ui = Instant::now();
                        push_workspace(&ui, &mut st);
                        any = true;
                    }
                }
            } else if !st.sessions.is_empty() {
                terminal::tick(&ui, &mut st);
                if st.tabs_dirty {
                    st.tabs_dirty = false;
                    push_workspace(&ui, &mut st);
                }
                crate::graphics::sync(&ui, &mut st);
                expire_closed_tabs(&mut st);
            }
            if st.detached_window_id.is_some() {
                let zmodem_notices = std::mem::take(&mut st.pending_zmodem_notices);
                for n in zmodem_notices {
                    notify(&ui, &st.toast_gen, n);
                    any = true;
                }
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
                        if start_reconnect_attempt(&ui, &mut st, idx) {
                            any = true;
                        }
                    }
                }
                if let Some(e) = flush_due_prefs(&mut st) {
                    let tg = st.toast_gen.clone();
                    notify(&ui, &tg, format!("保存偏好失败：{e}"));
                    any = true;
                }
                expire_closed_tabs(&mut st);
                pending_actions.extend(st.pending_ui_action.drain(..));
            }
        }
        if !pending_actions.is_empty() {
            any = true;
            for action in pending_actions {
                action(&ui);
            }
        }
    }
    any
}

fn close_leaf_by_id(ui: &AppWindow, st: &mut Inner, leaf_id: i32) {
    close_leaf_and_cleanup(ui, st, leaf_id);
}

/// Close a non-focused leaf first (command palette `close-split`).
fn close_secondary_leaf_for_command(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return;
    };
    let leaves = panes.root.leaf_ids();
    if leaves.len() <= 1 {
        return;
    }
    let target = leaves
        .iter()
        .copied()
        .rev()
        .find(|id| *id != panes.active_leaf)
        .or_else(|| leaves.last().copied());
    if let Some(leaf_id) = target {
        close_leaf_and_cleanup(ui, st, leaf_id);
    }
}

fn close_pane_callback(ui: &AppWindow, st: &mut Inner, pane: i32) {
    let slot = pane.max(0) as usize;
    if let Some(leaf_id) = leaf_at_slot(st, slot) {
        close_leaf_and_cleanup(ui, st, leaf_id);
    }
}

fn divider_ratio_changed(ui: &AppWindow, st: &mut Inner, split_id: i32, ratio: f32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let clamped = clamp_tree_ratio(ratio);
    let changed = {
        let Some(p) = st.sessions[idx].panes.as_mut() else {
            return;
        };
        p.root.update_split_ratio(split_id, clamped)
    };
    if changed {
        sync_pane_template_prefs(st, idx);
        push_pane_view_props(ui, st);
    }
}

fn ratio_changed_callback(ui: &AppWindow, st: &mut Inner, ratio: f32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let clamped = clamp_split_ratio(ratio);
    let changed = {
        let Some(p) = st.sessions[idx].panes.as_mut() else {
            return;
        };
        if let PaneNode::Split { ratio: current, .. } = &mut p.root {
            if (*current - clamped).abs() <= 0.0001 {
                false
            } else {
                *current = clamped;
                true
            }
        } else {
            false
        }
    };
    if !changed {
        return;
    }
    sync_pane_template_prefs(st, idx);
    push_pane_view_props(ui, st);
    if (ui.get_split_ratio() - clamped).abs() > 0.0001 {
        ui.set_split_ratio(clamped);
    }
}

// ── recursive tree projection to Slint ─────────────────────────────────────

fn push_pane_view_props(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, idx);
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return;
    };
    let (leaves, dividers) = panes.root.layout();
    ui.set_pane_count(leaves.len() as i32);
    ui.set_active_leaf_id(panes.active_leaf);
    let padded = |slot: usize| -> (f32, f32, f32, f32) {
        leaves
            .get(slot)
            .map(|l| (l.rect.x, l.rect.y, l.rect.w, l.rect.h))
            .unwrap_or((0.0, 0.0, 1.0, 1.0))
    };
    let leaf_id_at = |slot: usize| -> i32 { leaves.get(slot).map(|l| l.leaf_id).unwrap_or(-1) };
    let active_at = |slot: usize| -> bool {
        leaves
            .get(slot)
            .is_some_and(|l| l.leaf_id == panes.active_leaf)
    };
    {
        let (x, y, w, h) = padded(0);
        ui.set_pane1_leaf_id(leaf_id_at(0));
        ui.set_pane1_x(x);
        ui.set_pane1_y(y);
        ui.set_pane1_w(w);
        ui.set_pane1_h(h);
        ui.set_pane1_active(active_at(0));
    }
    {
        let (x, y, w, h) = padded(1);
        ui.set_pane2_leaf_id(leaf_id_at(1));
        ui.set_pane2_x(x);
        ui.set_pane2_y(y);
        ui.set_pane2_w(w);
        ui.set_pane2_h(h);
        ui.set_pane2_active(active_at(1));
    }
    {
        let (x, y, w, h) = padded(2);
        ui.set_pane3_leaf_id(leaf_id_at(2));
        ui.set_pane3_x(x);
        ui.set_pane3_y(y);
        ui.set_pane3_w(w);
        ui.set_pane3_h(h);
        ui.set_pane3_active(active_at(2));
    }
    {
        let (x, y, w, h) = padded(3);
        ui.set_pane4_leaf_id(leaf_id_at(3));
        ui.set_pane4_x(x);
        ui.set_pane4_y(y);
        ui.set_pane4_w(w);
        ui.set_pane4_h(h);
        ui.set_pane4_active(active_at(3));
    }
    let div_models: Vec<PaneDivider> = dividers
        .into_iter()
        .map(|d: DividerLayout| PaneDivider {
            split_id: d.split_id,
            direction: d.direction,
            x: d.x,
            y: d.y,
            w: d.w,
            h: d.h,
            ratio: d.ratio,
        })
        .collect();
    ui.set_pane_dividers(model(div_models));
}

#[derive(Clone)]
struct PaneSlotData {
    empty: bool,
    name: String,
    protocol: String,
    user_host: String,
    state: i32,
    cursor: bool,
    lines: Vec<TermLine>,
    prompt: String,
}

fn empty_slot_data(accent: Color) -> PaneSlotData {
    let _ = accent;
    PaneSlotData {
        empty: true,
        name: "空窗格".into(),
        protocol: String::new(),
        user_host: String::new(),
        state: 1,
        cursor: false,
        lines: Vec::new(),
        prompt: String::new(),
    }
}

fn push_pane_tree_data(
    ui: &AppWindow,
    st: &mut Inner,
    top_idx: usize,
    accent: Color,
    settings: &Settings,
) {
    ensure_primary_pane_tree(st, top_idx);
    let Some(panes) = st.sessions[top_idx].panes.clone() else {
        return;
    };
    let top_id = st.sessions[top_idx].id;
    let root_is_split = panes.root.is_split();
    let root_direction = match &panes.root {
        PaneNode::Split { direction, .. } => direction.code(),
        PaneNode::Leaf { .. } => 0,
    };
    let root_ratio = match &panes.root {
        PaneNode::Split { ratio, .. } => clamp_split_ratio(*ratio),
        PaneNode::Leaf { .. } => SPLIT_RATIO_DEFAULT,
    };
    let (leaves, _dividers) = panes.root.layout();
    let split_open = root_is_split && leaves.len() > 1;
    let active_pane = leaves
        .iter()
        .position(|l| l.leaf_id == panes.active_leaf)
        .unwrap_or(0) as i32;

    let container_window = st.container_window;
    let mut slot_data: Vec<PaneSlotData> = Vec::new();
    for slot in 0..4usize {
        let sess_idx = leaves.get(slot).and_then(|l| {
            l.session_id
                .and_then(|sid| st.sessions.iter().position(|s| s.id == sid))
        });
        let Some(sess_idx) = sess_idx else {
            slot_data.push(empty_slot_data(accent));
            continue;
        };
        let data = {
            let s = &st.sessions[sess_idx];
            let (lines, prompt, cursor) = build_terminal(s, settings);
            PaneSlotData {
                empty: false,
                name: s.name.clone(),
                protocol: if container_window {
                    "CONTAINER".to_string()
                } else {
                    s.protocol.as_str().to_string()
                },
                user_host: if container_window {
                    String::new()
                } else {
                    s.user_host()
                },
                state: s.phase.code(),
                cursor,
                lines,
                prompt,
            }
        };
        slot_data.push(data);
    }

    // Empty-pane actions: choose another opened (single-leaf terminal) tab.
    let mut choices: Vec<PaneChoice> = Vec::new();
    if split_open && slot_data.iter().any(|d| d.empty) {
        for s in st
            .sessions
            .iter()
            .filter(|s| !s.pane_secondary && s.detached_window.is_none())
        {
            if s.id == top_id {
                continue;
            }
            let multi_leaf = s
                .panes
                .as_ref()
                .map(|p| p.root.leaf_count() > 1)
                .unwrap_or(false);
            let (disabled, reason) = if s.graphics() {
                (true, "图形会话仅支持单窗格")
            } else if multi_leaf {
                (true, "请先关闭该标签的分屏")
            } else {
                (false, "")
            };
            choices.push(PaneChoice {
                id: s.id,
                name: s.name.clone().into(),
                protocol: s.protocol.as_str().into(),
                user_host: s.user_host().into(),
                state: s.phase.code(),
                disabled,
                reason: reason.into(),
            });
        }
    }
    let profiles: Vec<PaneProfileChoice> = st
        .model
        .connections
        .iter()
        .map(|c| {
            let gfx = matches!(c.protocol, Protocol::Rdp | Protocol::Vnc);
            PaneProfileChoice {
                id: c.id,
                name: c.name.clone().into(),
                protocol: c.protocol.as_str().into(),
                user_host: c.login().into(),
                disabled: gfx,
                reason: if gfx {
                    "图形会话仅支持单窗格".into()
                } else {
                    "".into()
                },
            }
        })
        .collect();

    ui.set_split_open(split_open);
    ui.set_split_direction(root_direction);
    ui.set_split_ratio(root_ratio);
    ui.set_active_pane(active_pane);
    ui.set_pane_choices(model(choices));
    ui.set_pane_profile_choices(model(profiles));

    for (slot, d) in slot_data.into_iter().enumerate() {
        let lines = d.lines;
        let line_model = model(lines);
        match slot {
            0 => {
                ui.set_pane1_empty(d.empty);
                ui.set_pane1_name(d.name.into());
                ui.set_pane1_protocol(d.protocol.into());
                ui.set_pane1_user_host(d.user_host.into());
                ui.set_pane1_state(d.state);
                ui.set_pane1_term_cursor(d.cursor);
                ui.set_pane1_lines(line_model);
                ui.set_pane1_prompt(d.prompt.into());
                ui.set_pane1_prompt_color(accent);
            }
            1 => {
                ui.set_pane2_empty(d.empty);
                ui.set_pane2_name(d.name.into());
                ui.set_pane2_protocol(d.protocol.into());
                ui.set_pane2_user_host(d.user_host.into());
                ui.set_pane2_state(d.state);
                ui.set_pane2_term_cursor(d.cursor);
                ui.set_pane2_lines(line_model);
                ui.set_pane2_prompt(d.prompt.into());
                ui.set_pane2_prompt_color(accent);
            }
            2 => {
                ui.set_pane3_empty(d.empty);
                ui.set_pane3_name(d.name.into());
                ui.set_pane3_protocol(d.protocol.into());
                ui.set_pane3_user_host(d.user_host.into());
                ui.set_pane3_state(d.state);
                ui.set_pane3_term_cursor(d.cursor);
                ui.set_pane3_lines(line_model);
                ui.set_pane3_prompt(d.prompt.into());
                ui.set_pane3_prompt_color(accent);
            }
            _ => {
                ui.set_pane4_empty(d.empty);
                ui.set_pane4_name(d.name.into());
                ui.set_pane4_protocol(d.protocol.into());
                ui.set_pane4_user_host(d.user_host.into());
                ui.set_pane4_state(d.state);
                ui.set_pane4_term_cursor(d.cursor);
                ui.set_pane4_lines(line_model);
                ui.set_pane4_prompt(d.prompt.into());
                ui.set_pane4_prompt_color(accent);
            }
        }
    }
    push_pane_view_props(ui, st);
}

/// SSH 弱网断联自动重连退避（毫秒，最多 6 次）。
const SSH_RECONNECT_BACKOFF_MS: [u64; 6] = [1500, 3000, 5000, 8000, 12000, 15000];

/// 为意外断联的 SSH 会话排期下一次指数退避自动重连。
/// 返回 false 表示会话不满足自动重连条件或已在进行中。
fn schedule_ssh_auto_reconnect(ui: &AppWindow, st: &mut Inner, idx: usize) -> bool {
    let Some(s) = st.sessions.get(idx) else {
        return false;
    };
    if s.protocol != Protocol::Ssh
        || s.service_profile_id.is_empty()
        || s.reconnect_token != 0
        || s.reconnect_due.is_some()
        || s.phase == Phase::Ready
    {
        return false;
    }
    let attempt = s.reconnect_attempts.saturating_add(1);
    if attempt as usize > SSH_RECONNECT_BACKOFF_MS.len() {
        let s = &mut st.sessions[idx];
        s.reconnect_attempts = 0;
        s.reconnect_due = None;
        s.phase = Phase::Disconnected;
        s.error = Some(format!(
            "网络断开，自动重连已达上限（{} 次），请恢复网络后点击「重连」",
            SSH_RECONNECT_BACKOFF_MS.len()
        ));
        s.error_dismissed = false;
        let name = s.name.clone();
        push_workspace(ui, st);
        notify_styled(
            ui,
            &st.toast_gen,
            format!("SSH 会话「{name}」自动重连失败，请检查网络后手动重连"),
            1,
            "",
            0,
            5000,
        );
        return true;
    }
    let delay = SSH_RECONNECT_BACKOFF_MS[(attempt - 1) as usize];
    let s = &mut st.sessions[idx];
    s.reconnect_attempts = attempt;
    s.reconnect_token = 0;
    s.reconnect_due = Some(Instant::now() + Duration::from_millis(delay));
    s.phase = Phase::Connecting;
    s.error = Some(format!(
        "SSH 连接因网络波动断开，{:.1}s 后进行第 {attempt}/{} 次自动重连…",
        delay as f64 / 1000.0,
        SSH_RECONNECT_BACKOFF_MS.len()
    ));
    s.error_dismissed = false;
    push_workspace(ui, st);
    true
}

/// 立刻发起一次 SSH 就地重连（保留同一 sid / 标签 / 终端缓冲）。
fn start_reconnect_attempt(ui: &AppWindow, st: &mut Inner, idx: usize) -> bool {
    let Some(s) = st.sessions.get_mut(idx) else {
        return false;
    };
    if s.protocol != Protocol::Ssh || s.reconnect_token != 0 {
        return false;
    }
    let Some(sid) = s.service_sid.clone() else {
        return false;
    };
    let profile = s.service_profile_id.clone();
    if profile.is_empty() {
        return false;
    }
    let token = st.backend.next_token();
    let tab_id = s.id;
    s.reconnect_due = None;
    s.reconnect_token = token;
    s.phase = Phase::Connecting;
    s.error = Some("正在重新连接 SSH 会话…".into());
    s.error_dismissed = false;
    push_workspace(ui, st);
    st.backend
        .spawn_reconnect_session(token, tab_id, sid, profile);
    true
}

/// 按标签 ID 复制指定会话（新建独立 SID/标签，不关闭、不打断原会话）。
fn duplicate_session_by_id(ui: &AppWindow, st: &mut Inner, tab_id: i32) {
    if st.detached_window_id.is_some() {
        notify(ui, &st.toast_gen, "独立窗口暂不支持新建标签，请回到主窗口操作");
        return;
    }
    let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) else {
        open_local_tab(ui, st);
        return;
    };
    let protocol = st.sessions[idx].protocol;
    let service_pid = st.sessions[idx].service_profile_id.clone();
    let name = st.sessions[idx].name.clone();
    if protocol == Protocol::Local {
        open_local_tab(ui, st);
        notify(ui, &st.toast_gen, format!("已新建本地标签页：{name}"));
        return;
    }
    let model_id = st
        .model
        .connections
        .iter()
        .find(|c| c.service_id == service_pid)
        .map(|c| c.id);
    match model_id {
        Some(id) => {
            if open_profile_session(ui, st, id) {
                notify(ui, &st.toast_gen, format!("已新建连接标签页：{name}"));
            }
        }
        None => notify(ui, &st.toast_gen, "当前会话缺少连接配置，无法新建同连接标签"),
    }
}

/// 复制当前活动会话：新建独立 SID/标签，不关闭、不打断原会话。
fn duplicate_active_session(ui: &AppWindow, st: &mut Inner) {
    if st.detached_window_id.is_some() {
        notify(ui, &st.toast_gen, "独立窗口暂不支持复制会话，请回到主窗口操作");
        return;
    }
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再复制会话");
        return;
    };
    let tab_id = st.sessions[idx].id;
    duplicate_session_by_id(ui, st, tab_id);
}

/// 重新连接当前活动会话（顶部按钮 / 命令面板 / 横幅共用）：
/// SSH 优先就地重连；无服务会话或其它协议回退为新标签重开。
fn reconnect_active_session(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再重新连接");
        return;
    };
    let protocol = st.sessions[idx].protocol;
    let service_pid = st.sessions[idx].service_profile_id.clone();
    let name = st.sessions[idx].name.clone();
    let model_id = st
        .model
        .connections
        .iter()
        .find(|c| c.service_id == service_pid)
        .map(|c| c.id);
    if protocol == Protocol::Local {
        open_local_tab(ui, st);
        notify(ui, &st.toast_gen, format!("已重新打开本地终端：{name}"));
        return;
    }
    if protocol == Protocol::Ssh {
        if st.sessions[idx].reconnect_token != 0 {
            notify(ui, &st.toast_gen, "SSH 正在重连中，请稍候");
            return;
        }
        st.sessions[idx].reconnect_attempts = 0;
        st.sessions[idx].reconnect_due = None;
        if start_reconnect_attempt(ui, st, idx) {
            return;
        }
    }
    if let Some(pid) = model_id {
        open_profile_session(ui, st, pid);
        notify(ui, &st.toast_gen, format!("已重新连接：{name}"));
    } else {
        notify(ui, &st.toast_gen, "当前会话缺少连接配置，无法重新连接");
    }
}

fn open_profile_session(ui: &AppWindow, st: &mut Inner, profile_id: i32) -> bool {
    let Some(conn) = st.model.find(profile_id).cloned() else {
        return false;
    };
    st.next_tab_id += 1;
    let tab_id = st.next_tab_id;
    let token = st.backend.next_token();
    let service_id = conn.service_id.clone();
    st.sessions
        .push(new_session_from_conn(tab_id, token, &conn));
    let idx = st.sessions.len() - 1;
    st.sessions[idx].smb_wmi = profile_smb_wmi(&st.backend, &service_id);
    apply_pane_template_for_new_session(st, idx);
    st.active_sid = tab_id;
    st.page = 1;
    st.right_panel_input_focused = false;
    push_workspace(ui, st);
    push_home(ui, st);
    st.backend.spawn_connect(token, service_id);
    true
}

/// 为当前活动 SSH 会话所属连接新建标签页，并在登录后自动执行 `command`
/// （进入容器 / 附加 tmux、screen、herdr 会话）。
fn open_target_session(ui: &AppWindow, st: &mut Inner, title: String, command: String) -> bool {
    let Some(idx) = st.active_index() else {
        return false;
    };
    let service_profile_id = st.sessions[idx].service_profile_id.clone();
    let Some(conn) = st
        .model
        .connections
        .iter()
        .find(|c| c.service_id == service_profile_id)
        .cloned()
    else {
        notify(ui, &st.toast_gen, "当前会话缺少连接配置，无法打开新标签");
        return false;
    };
    if conn.protocol != Protocol::Ssh {
        notify(ui, &st.toast_gen, "仅 SSH 会话支持打开容器或隐藏 Shell");
        return false;
    }
    st.next_tab_id += 1;
    let tab_id = st.next_tab_id;
    let token = st.backend.next_token();
    let service_id = conn.service_id.clone();
    let mut sess = new_session_from_conn(tab_id, token, &conn);
    sess.name = title.clone();
    sess.custom_title = Some(title);
    st.sessions.push(sess);
    let idx = st.sessions.len() - 1;
    apply_pane_template_for_new_session(st, idx);
    st.active_sid = tab_id;
    st.page = 1;
    st.right_panel_input_focused = false;
    push_workspace(ui, st);
    push_home(ui, st);
    st.backend
        .spawn_connect_command(token, service_id, command);
    true
}

fn open_local_tab(ui: &AppWindow, st: &mut Inner) -> i32 {
    let local = st
        .model
        .connections
        .iter()
        .find(|c| c.protocol == Protocol::Local)
        .cloned();
    st.next_tab_id += 1;
    let tab_id = st.next_tab_id;
    let token = st.backend.next_token();
    st.sessions
        .push(new_local_pending(tab_id, token, local.as_ref()));
    let idx = st.sessions.len() - 1;
    apply_pane_template_for_new_session(st, idx);
    st.active_sid = tab_id;
    st.page = 1;
    st.right_panel_input_focused = false;
    push_workspace(ui, st);
    push_home(ui, st);
    st.backend.spawn_new_local(token);
    tab_id
}

fn close_tab(ui: &AppWindow, st: &mut Inner, tab_id: i32) {
    let dirty_tab = st.file_editor.as_ref().and_then(|ed| {
        if file_editor_dirty(ed) {
            ed.tab_id
        } else {
            None
        }
    });
    if dirty_tab == Some(tab_id) {
        let name = st
            .file_editor
            .as_ref()
            .map(|ed| ed.name.clone())
            .unwrap_or_default();
        terminal::clear_focus(st);
        st.confirm_action = Some(ConfirmAction::CloseTabDiscardFileEdit { tab_id });
        st.confirm_open = true;
        ui.set_confirm_third_label("".into());
        ui.set_confirm_third_primary(false);
        ui.set_confirm_check_label("".into());
        ui.set_confirm_checked(false);
        ui.set_confirm_danger(true);
        ui.set_confirm_title("放弃未保存的修改并关闭标签".into());
        ui.set_confirm_message(
            format!("标签「{name}」中的文件有未保存的修改，关闭后将丢失。").into(),
        );
        ui.set_confirm_label("放弃修改并关闭".into());
        ui.set_confirm_open(true);
        return;
    }
    close_tab_now(ui, st, tab_id);
}

fn close_tab_now(ui: &AppWindow, st: &mut Inner, tab_id: i32) {
    let Some(index) = st
        .sessions
        .iter()
        .position(|s| s.id == tab_id && !s.pane_secondary)
    else {
        return;
    };
    let restore_index = index;
    let primary = st.sessions.remove(index);
    let primary_key = pane_profile_key(&primary);
    let active_closed = st.active_sid == tab_id;
    if active_closed {
        st.right_panel_input_focused = false;
    }
    // Remove every secondary session bound to any leaf of this tab's tree
    // (deduplicated; detached windows / moved-out sessions are already gone).
    let mut bound_ids: Vec<i32> = Vec::new();
    if let Some(panes) = primary.panes.as_ref() {
        for sid in panes.root.session_ids() {
            if sid != primary.id && !bound_ids.contains(&sid) {
                bound_ids.push(sid);
            }
        }
    }
    let mut removed_keys: Vec<String> = Vec::new();
    if !primary_key.is_empty() {
        removed_keys.push(primary_key);
    }
    let mut secondary: Vec<Session> = Vec::new();
    for sec_id in &bound_ids {
        if let Some(pos) = st
            .sessions
            .iter()
            .position(|s| s.id == *sec_id && s.pane_secondary && s.detached_window.is_none())
        {
            let s = st.sessions.remove(pos);
            let k = pane_profile_key(&s);
            if !k.is_empty() && !removed_keys.contains(&k) {
                removed_keys.push(k);
            }
            secondary.push(s);
        }
    }
    let editor_tab = st.file_editor.as_ref().and_then(|e| e.tab_id);
    if editor_tab == Some(primary.id) || editor_tab.is_some_and(|id| bound_ids.contains(&id)) {
        st.file_editor = None;
        st.file_editor_open = false;
        push_file_editor(ui, st);
    }
    // 不立即关闭服务会话/终端：进入 8 秒撤销窗口（Ctrl+Shift+T 或命令面板可恢复）。
    // 关闭仍处于连接中（尚未 SessionReady）的标签时立即登记 pending 取消，
    // 防止撤销窗口内到达的 SessionReady 复活标签或误关后续新连接。
    let mut pending_cancelled = false;
    if primary.service_sid.is_none() && primary.pending_token.is_some() {
        register_cancelled_pending(st, &primary);
        pending_cancelled = true;
    }
    for sec in &secondary {
        if sec.service_sid.is_none() && sec.pending_token.is_some() {
            register_cancelled_pending(st, sec);
            pending_cancelled = true;
        }
    }
    let closed_name = primary.name.clone();
    let closed_primary_id = primary.id;
    let closed_primary_sid = primary.service_sid.clone();
    st.closed_tabs.push_back(ClosedTab {
        primary,
        secondary,
        removed_keys,
        restore_index,
        deadline: Instant::now() + Duration::from_secs(8),
        pending_cancelled,
    });
    while st.closed_tabs.len() > 10 {
        if let Some(old) = st.closed_tabs.pop_front() {
            finalize_closed_tab(st, old);
        }
    }
    terminal::on_tab_closed(st, closed_primary_id, active_closed);
    if active_closed {
        let next = if st.sessions.is_empty() {
            None
        } else {
            let top: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| !s.pane_secondary && s.detached_window.is_none())
                .map(|s| s.id)
                .collect();
            if top.is_empty() {
                None
            } else {
                Some(top[index.saturating_sub(1).min(top.len() - 1)])
            }
        };
        st.active_sid = next.unwrap_or(-1);
        terminal::on_active_pane_switched(st);
        if next.is_some() {
            sync_service_active_session(st);
        } else {
            st.backend.spawn_set_active(None);
        }
    }
    let _ = closed_primary_sid;
    if st.top_level_session_count() == 0 {
        if let Some(window_id) = st.detached_window_id {
            close_detached_window(ui, st, window_id);
            return;
        }
        st.page = 0;
        terminal::clear_focus(st);
    } else if active_closed && st.page == 1 {
        terminal::request_focus(st);
    }
    push_workspace(ui, st);
    push_home(ui, st);
    // 与现版一致：关闭 Toast 带「撤销」按钮，8 秒内可恢复标签。
    notify_action(
        ui,
        st,
        format!("已关闭会话「{closed_name}」"),
        "撤销",
        TOAST_ACTION_UNDO_CLOSE_BASE + closed_primary_id.max(1),
        8000,
    );
}

/// 真正关闭一个已过撤销窗口的标签（关闭终端绑定与服务会话）。
/// 布局模板按连接 profile 保留（与旧版一致），重新打开该连接时恢复树形/比例。
fn finalize_closed_tab(st: &mut Inner, tab: ClosedTab) {
    let _ = &tab.removed_keys;
    if let Some(sid) = tab.primary.service_sid.as_deref() {
        st.pending_auth_reports.remove(sid);
    }
    for sec in &tab.secondary {
        if let Some(sid) = sec.service_sid.as_deref() {
            st.pending_auth_reports.remove(sid);
        }
    }
    detach_and_close_session_with(st, &tab.primary, !tab.pending_cancelled);
    for sec in &tab.secondary {
        detach_and_close_session_with(st, sec, !tab.pending_cancelled);
    }
}

/// 过期撤销窗口（每轮事件泵调用）。
pub(crate) fn expire_closed_tabs(st: &mut Inner) {
    let now = Instant::now();
    while st
        .closed_tabs
        .front()
        .is_some_and(|tab| tab.deadline <= now)
    {
        if let Some(tab) = st.closed_tabs.pop_front() {
            finalize_closed_tab(st, tab);
        }
    }
}

/// 自测辅助：立即结束撤销窗口并真正关闭所有待关闭标签。
pub fn finalize_closed_tabs_for_test(inner: &Rc<RefCell<Inner>>) {
    let mut st = inner.borrow_mut();
    while let Some(tab) = st.closed_tabs.pop_front() {
        finalize_closed_tab(&mut st, tab);
    }
}

/// 撤销关闭标签（Ctrl+Shift+T / 命令面板）：恢复最近关闭的标签（不重连，保留终端状态）。
fn undo_closed_tab(ui: &AppWindow, st: &mut Inner) {
    undo_closed_tab_opt(ui, st, None);
}

/// 撤销指定标签的关闭通知（Toast「撤销」按 tab id 精确恢复）。
fn undo_closed_tab_for(ui: &AppWindow, st: &mut Inner, tab_id: i32) {
    undo_closed_tab_opt(ui, st, Some(tab_id));
}

fn undo_closed_tab_opt(ui: &AppWindow, st: &mut Inner, tab_id: Option<i32>) {
    let pos = match tab_id {
        Some(id) => st
            .closed_tabs
            .iter()
            .position(|tab| tab.primary.id == id),
        None => st.closed_tabs.len().checked_sub(1),
    };
    let Some(tab) = pos.and_then(|i| st.closed_tabs.remove(i)) else {
        notify(ui, &st.toast_gen, "没有可恢复的标签");
        return;
    };
    let primary_id = tab.primary.id;
    if tab.pending_cancelled {
        for s in std::iter::once(&tab.primary).chain(tab.secondary.iter()) {
            if s.service_sid.is_none() && s.pending_token.is_some() {
                let pid = Some(s.service_profile_id.clone());
                if let Some(i) = st
                    .cancelled_pending
                    .iter()
                    .position(|c| c.profile_id == pid && c.protocol == s.protocol)
                {
                    st.cancelled_pending.remove(i);
                }
            }
        }
    }
    let insert_at = tab.restore_index.min(st.sessions.len());
    st.sessions.insert(insert_at, tab.primary);
    for sec in tab.secondary {
        st.sessions.push(sec);
    }
    st.active_sid = primary_id;
    st.page = 1;
    st.right_panel_input_focused = false;
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    push_home(ui, st);
}

fn load_dir_for_index(ui: &AppWindow, st: &mut Inner, idx: usize, new_path: Option<String>) {
    let backend = st.backend.clone();
    let active = Some(idx) == st.active_index();
    // 本地目录树刷新（F5 / 文件操作完成刷新）：保留 @drives 合成根与已展开祖先链，
    // 原地重列已缓存目录，避免刷新后跳回根并丢失当前浏览位置。
    if new_path.is_none()
        && st.sessions[idx].protocol == Protocol::Local
        && st.sessions[idx].file_view_tree
    {
        {
            let s = &mut st.sessions[idx];
            let selected_path = if s.tree_selected >= 0 {
                s.files
                    .get(s.tree_selected as usize)
                    .map(|f| f.path.clone())
            } else {
                None
            };
            let keys: Vec<String> = s.tree_children.keys().cloned().collect();
            for key in keys {
                match local_entries(&backend, &key) {
                    Ok(items) => {
                        s.tree_children.insert(key.clone(), items);
                        s.tree_errors.remove(&key);
                    }
                    Err(e) => {
                        s.tree_children.remove(&key);
                        s.tree_expanded.remove(&key);
                        s.tree_errors.insert(key, e);
                    }
                }
            }
            let root = s.file_path.clone();
            if !s.tree_children.contains_key(&root) {
                match local_entries(&backend, &root) {
                    Ok(items) => {
                        s.tree_children.insert(root, items);
                        s.file_error = None;
                    }
                    Err(e) => {
                        s.file_error = Some(e);
                    }
                }
            }
            s.files_loading = false;
            s.dir_request_token = 0;
            rebuild_tree_files(s);
            s.tree_selected = selected_path
                .and_then(|p| {
                    s.files.iter().position(|f| {
                        if cfg!(windows) {
                            f.path.eq_ignore_ascii_case(&p)
                        } else {
                            f.path == p
                        }
                    })
                })
                .map(|i| i as i32)
                .unwrap_or(-1);
        }
        if active {
            push_file_panel(ui, st);
        }
        return;
    }
    {
        let s = &mut st.sessions[idx];
        s.tree_selected = -1;
        s.tree_children.clear();
        s.tree_expanded.clear();
        s.tree_loading.clear();
        s.tree_errors.clear();
        s.tree_depths.clear();
        s.tree_pending.clear();
    }
    if let Some(p) = new_path {
        let s = &mut st.sessions[idx];
        s.file_path = p;
        s.files.clear();
        s.file_error = None;
        let path_for_ui = s.file_path.clone();
        if active {
            ui.set_ws_file_path(path_for_ui.into());
        }
    }
    let proto = st.sessions[idx].protocol;
    match proto {
        Protocol::Local => {
            let path = st.sessions[idx].file_path.clone();
            let (items, err) = match local_entries(&backend, &path) {
                Ok(items) => (items, None),
                Err(e) => (Vec::new(), Some(e)),
            };
            let s = &mut st.sessions[idx];
            s.files_loading = false;
            s.file_error = err;
            s.dir_request_token = 0;
            s.tree_children.insert(path, items);
            rebuild_tree_files(s);
        }
        Protocol::Ssh | Protocol::Ftp | Protocol::Smb => {
            let sid = st.sessions[idx].service_sid.clone();
            let path = st.sessions[idx].file_path.clone();
            let token = backend.next_token();
            {
                let s = &mut st.sessions[idx];
                s.files_loading = true;
                s.file_error = None;
                s.dir_request_token = token;
            }
            match sid {
                Some(sid) => backend.spawn_list_dir(sid, path, token, proto),
                None => {
                    let s = &mut st.sessions[idx];
                    s.files_loading = false;
                    s.dir_request_token = 0;
                    s.file_error = Some("会话尚未就绪，无法列出目录".into());
                }
            }
        }
        _ => {}
    }
    if active {
        push_file_panel(ui, st);
    }
}

fn load_active_dir(ui: &AppWindow, st: &mut Inner, new_path: Option<String>) {
    let Some(idx) = st.active_index() else {
        return;
    };
    load_dir_for_index(ui, st, idx, new_path);
}

fn refresh_dir_for_tab(ui: &AppWindow, st: &mut Inner, tab_id: i32, new_path: Option<String>) {
    if let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) {
        load_dir_for_index(ui, st, idx, new_path);
    }
}

// ── connection editor ─────────────────────────────────────────────────────

fn editor_groups_ui(st: &Inner) -> ModelRc<SharedString> {
    model(
        st.model
            .custom_group_names()
            .into_iter()
            .map(SharedString::from)
            .collect(),
    )
}

/// 重置连接编辑器的高级选项字段（每次新建/编辑前保证不残留上一次输入）。
fn reset_editor_advanced_ui(ui: &AppWindow) {
    ui.set_ed_key_text("".into());
    ui.set_ed_key_passphrase("".into());
    ui.set_ed_privacy(false);
    ui.set_ed_login_cleanup(false);
    ui.set_ed_legacy_algorithms(false);
    ui.set_ed_client_banner("".into());
    ui.set_ed_init_commands("".into());
    ui.set_ed_color_depth("".into());
    ui.set_ed_rdp_resolution("".into());
    ui.set_ed_rdp_fps("".into());
    ui.set_ed_rdp_tls_cert_policy("systemRoots".into());
    ui.set_ed_rdp_tls_min("1.2".into());
    ui.set_ed_rdp_allow_standard_security(false);
    ui.set_ed_rdp_allow_remote_clipboard_files(false);
    ui.set_ed_auto_restricted_admin(false);
    ui.set_ed_vnc_username_auth(false);
    ui.set_ed_vnc_tls_policy("systemRoots".into());
    ui.set_ed_vnc_tls_pinned_pem("".into());
    ui.set_ed_ftps(false);
    ui.set_ed_ftps_accept_invalid(false);
    ui.set_ed_smb_wmi(false);
    ui.set_ed_smb_share("".into());
    ui.set_ed_serial_baud("115200".into());
    ui.set_ed_serial_data_bits("8".into());
    ui.set_ed_serial_stop_bits("1".into());
    ui.set_ed_serial_parity("none".into());
    ui.set_ed_serial_flow("none".into());
    ui.set_ed_proxy_kind("".into());
    ui.set_ed_proxy_host("".into());
    ui.set_ed_proxy_port("".into());
    ui.set_ed_proxy_user("".into());
    ui.set_ed_proxy_pass("".into());
    ui.set_ed_agent_fingerprints("".into());
}

/// 归一化/校验 NT hash（对应现版 validateNtHash：32 位十六进制，支持
/// `$NTLM$:` 前缀、`0x` 前缀与空格/冒号/下划线/连字符分隔）。
fn normalize_nt_hash(raw: &str) -> Result<String, String> {
    let mut text = raw.trim();
    if text.is_empty() {
        return Err("NT hash 不能为空".into());
    }
    let lower = text.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("$ntlm$:") {
        text = &text[text.len() - rest.len()..];
    } else if let Some(rest) = lower.strip_prefix("ntlm:") {
        text = &text[text.len() - rest.len()..];
    }
    let mut cleaned: String = text
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .chars()
        .filter(|c| !matches!(c, ' ' | ':' | '_' | '-'))
        .collect::<String>()
        .to_ascii_lowercase();
    if let Some(rest) = cleaned.strip_prefix("$ntlm$") {
        cleaned = rest.to_string();
    }
    if cleaned.len() != 32 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "NT hash 必须是 32 位十六进制（可带 $NTLM$: 前缀），当前长度 {}",
            cleaned.len()
        ));
    }
    Ok(cleaned)
}

fn push_editor_agent_ui(ui: &AppWindow, st: &Inner) {
    let selected: Vec<String> = ui
        .get_ed_agent_fingerprints()
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let rows: Vec<AgentIdentityRow> = st
        .editor_agent_ids
        .iter()
        .map(|id| {
            let mut detail = String::new();
            if id.certificate {
                detail.push_str(" · 证书");
            }
            if !id.comment.is_empty() {
                detail.push_str(&format!(" · {}", id.comment));
            }
            AgentIdentityRow {
                fingerprint: id.fingerprint.clone().into(),
                algorithm: id.algorithm.clone().into(),
                detail: detail.into(),
                selected: selected.iter().any(|s| s == &id.fingerprint),
            }
        })
        .collect();
    ui.set_ed_agent_loading(st.editor_agent_loading);
    ui.set_ed_agent_error(st.editor_agent_error.clone().into());
    ui.set_ed_agent_rows(model(rows));
}

fn reset_editor_agent_ui(ui: &AppWindow, st: &mut Inner) {
    st.editor_agent_ids.clear();
    st.editor_agent_loading = false;
    st.editor_agent_error.clear();
    st.editor_agent_token = 0;
    push_editor_agent_ui(ui, st);
}

fn request_editor_agent_identities(ui: &AppWindow, st: &mut Inner) {
    if editor_protocol(ui) != Protocol::Ssh {
        return;
    }
    let token = st.backend.next_token();
    st.editor_agent_token = token;
    st.editor_agent_loading = true;
    st.editor_agent_error.clear();
    st.editor_agent_ids.clear();
    push_editor_agent_ui(ui, st);
    st.backend.spawn_agent_identities(token);
}

fn push_editor_extra_keys_ui(ui: &AppWindow, st: &Inner) {
    let rows: Vec<ExtraKeyRow> = st
        .editor_extra_keys
        .iter()
        .enumerate()
        .map(|(i, k)| ExtraKeyRow {
            index: i as i32,
            content: k.content.clone().into(),
            passphrase: k.passphrase.clone().into(),
            certificate: k.certificate.clone().into(),
        })
        .collect();
    ui.set_ed_extra_keys(model(rows));
}

fn push_editor_jump_hosts_ui(ui: &AppWindow, st: &Inner) {
    let rows: Vec<JumpHostRow> = st
        .editor_jump_hosts
        .iter()
        .enumerate()
        .map(|(i, j)| JumpHostRow {
            index: i as i32,
            profile_ref: j.profile_ref.clone().into(),
            host: j.host.clone().into(),
            port: j.port.clone().into(),
            username: j.username.clone().into(),
            auth: j.auth.clone().into(),
            secret: j.secret.clone().into(),
        })
        .collect();
    ui.set_ed_jump_hosts(model(rows));
    let candidates: Vec<JumpCandidateRow> = st
        .model
        .connections
        .iter()
        .filter(|c| c.protocol == Protocol::Ssh)
        .map(|c| JumpCandidateRow {
            profile_ref: c.service_id.clone().into(),
            label: if c.name.trim().is_empty() {
                c.address().into()
            } else {
                format!("{} ({})", c.name, c.address()).into()
            },
        })
        .collect();
    ui.set_ed_jump_candidates(model(candidates));
}

fn refresh_editor_serial_ports(ui: &AppWindow, st: &mut Inner) {
    match st.backend.service().list_serial_ports() {
        Ok(ports) => {
            ui.set_ed_serial_ports(model(
                ports.into_iter().map(SharedString::from).collect::<Vec<_>>(),
            ));
        }
        Err(e) => {
            ui.set_ed_serial_ports(model(Vec::<SharedString>::new()));
            notify(ui, &st.toast_gen, format!("枚举串口设备失败：{e}"));
        }
    }
}

/// 把连接编辑器里的跳板机草稿转成服务入参（profileRef 引用或手填）。
fn build_jump_host_inputs(st: &Inner) -> Result<Vec<JumpHostInput>, String> {
    let mut out = Vec::new();
    for (i, d) in st.editor_jump_hosts.iter().enumerate() {
        let label = i + 1;
        let pref = d.profile_ref.trim();
        if !pref.is_empty() {
            out.push(JumpHostInput {
                config: jsh_core::JumpHostConfig::default(),
                profile_ref: Some(pref.to_string()),
            });
            continue;
        }
        if d.host.trim().is_empty() || d.username.trim().is_empty() {
            return Err(format!(
                "跳板机 #{label} 需填写主机和用户名（或填写引用 profileId）"
            ));
        }
        let port: u16 = if d.port.trim().is_empty() {
            22
        } else {
            match d.port.trim().parse::<u16>() {
                Ok(v) if v > 0 => v,
                _ => return Err(format!("跳板机 #{label} 端口无效（应为 1-65535）")),
            }
        };
        let auth = match d.auth.as_str() {
            "agent" => jsh_core::JumpAuth::Agent,
            "privatekey" => {
                if d.secret.trim().is_empty() {
                    return Err(format!("跳板机 #{label} 选择私钥认证但未填写私钥"));
                }
                jsh_core::JumpAuth::PrivateKey {
                    content: d.secret.clone(),
                    passphrase: None,
                }
            }
            _ => {
                if d.secret.is_empty() {
                    return Err(format!("跳板机 #{label} 密码认证需要填写密码"));
                }
                jsh_core::JumpAuth::Password(d.secret.clone())
            }
        };
        out.push(JumpHostInput {
            config: jsh_core::JumpHostConfig {
                host: d.host.trim().to_string(),
                port,
                username: d.username.trim().to_string(),
                auth,
                proxy: None,
            },
            profile_ref: None,
        });
    }
    Ok(out)
}

fn reset_editor_test_ui(ui: &AppWindow) {
    ui.set_ed_test_busy(false);
    ui.set_ed_test_status("".into());
    ui.set_ed_test_logs("".into());
}

/// 使当前测试结果/在途测试失效（切换协议/认证/主机等字段变化时）。
fn invalidate_editor_test(ui: &AppWindow, st: &mut Inner) {
    st.editor_test_token = 0;
    st.editor_test_sig.clear();
    ui.set_ed_test_busy(false);
    if !ui.get_ed_test_status().is_empty() {
        ui.set_ed_test_status("".into());
    }
    if !ui.get_ed_test_logs().is_empty() {
        ui.set_ed_test_logs("".into());
    }
}

fn editor_test_kind(proto: Protocol) -> u8 {
    match proto {
        Protocol::Ssh => 0,
        Protocol::Rdp => 1,
        Protocol::Vnc => 2,
        Protocol::Telnet => 3,
        Protocol::Ftp => 4,
        Protocol::Smb => 5,
        Protocol::Serial => 6,
        Protocol::Local => 7,
    }
}

/// 连接编辑器「测试连接」表单关键字段指纹；用于丢弃字段变化后的迟到结果。
fn editor_test_signature(ui: &AppWindow, st: &Inner) -> String {
    let jump_sig: String = st
        .editor_jump_hosts
        .iter()
        .map(|j| {
            format!(
                "{}:{}:{}:{}:{}:{}",
                j.profile_ref, j.host, j.port, j.username, j.auth, j.secret
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    [
        ui.get_ed_protocol().to_string(),
        ui.get_ed_host().to_string(),
        ui.get_ed_port().to_string(),
        ui.get_ed_user().to_string(),
        ui.get_ed_password().to_string(),
        ui.get_ed_auth().to_string(),
        ui.get_ed_domain().to_string(),
        ui.get_ed_key_text().to_string(),
        ui.get_ed_key_passphrase().to_string(),
        ui.get_ed_proxy_kind().to_string(),
        ui.get_ed_proxy_host().to_string(),
        ui.get_ed_proxy_port().to_string(),
        ui.get_ed_proxy_user().to_string(),
        ui.get_ed_proxy_pass().to_string(),
        ui.get_ed_smb_share().to_string(),
        ui.get_ed_vnc_tls_policy().to_string(),
        ui.get_ed_vnc_tls_pinned_pem().to_string(),
        ui.get_ed_rdp_tls_cert_policy().to_string(),
        ui.get_ed_rdp_tls_min().to_string(),
        ui.get_ed_rdp_allow_standard_security().to_string(),
        ui.get_ed_rdp_allow_remote_clipboard_files().to_string(),
        ui.get_ed_vnc_username_auth().to_string(),
        ui.get_ed_legacy_algorithms().to_string(),
        ui.get_ed_ftps().to_string(),
        ui.get_ed_ftps_accept_invalid().to_string(),
        ui.get_ed_serial_baud().to_string(),
        ui.get_ed_serial_data_bits().to_string(),
        ui.get_ed_serial_stop_bits().to_string(),
        ui.get_ed_serial_parity().to_string(),
        ui.get_ed_serial_flow().to_string(),
        ui.get_ed_clear_jump_hosts().to_string(),
        ui.get_ed_login_cleanup().to_string(),
        jump_sig,
    ]
    .join("\u{1f}")
}

/// 按连接编辑表单当前字段构造「测试连接」入参（未保存也可测试）。
fn build_editor_test_input(ui: &AppWindow, st: &Inner) -> Result<TestConnectionInput, String> {
    let proto = editor_protocol(ui);
    let kind = editor_test_kind(proto);
    let host = ui.get_ed_host().trim().to_string();
    if proto != Protocol::Local && host.is_empty() {
        return Err(if proto == Protocol::Serial {
            "请先填写串口设备（如 COM3）".into()
        } else {
            "请先填写主机地址".into()
        });
    }
    let port_raw = ui.get_ed_port().trim().to_string();
    let port: u16 = if port_raw.is_empty() {
        proto.default_port().unwrap_or(0)
    } else {
        port_raw
            .parse::<u16>()
            .map_err(|_| "端口无效（应为 1-65535）".to_string())?
    };
    if proto != Protocol::Local && proto != Protocol::Serial && port == 0 {
        return Err("请填写有效端口".into());
    }
    let auth_form = ui.get_ed_auth().to_string();
    let auth_method = match (proto, auth_form.as_str()) {
        (Protocol::Ssh, "publickey") => Some("key".to_string()),
        (Protocol::Ssh, "agent") => Some("agent".to_string()),
        (Protocol::Ssh, "auto") => None,
        (Protocol::Rdp, "nthash") | (Protocol::Smb, "nthash") => Some("nthash".to_string()),
        (_, "password") => Some("password".to_string()),
        _ => None,
    };
    let key_text = ui.get_ed_key_text().trim().to_string();
    let passphrase = ui.get_ed_key_passphrase().to_string();
    let domain = ui.get_ed_domain().trim().to_string();
    let smb_share = ui.get_ed_smb_share().trim().to_string();
    let tls_policy = ui.get_ed_vnc_tls_policy().trim().to_string();
    let tls_pinned_pem = ui.get_ed_vnc_tls_pinned_pem().trim().to_string();
    let rdp_tls_cert_policy = if proto == Protocol::Rdp {
        let v = ui.get_ed_rdp_tls_cert_policy().trim().to_string();
        Some(if v == "acceptInvalid" {
            "acceptInvalid".to_string()
        } else {
            "systemRoots".to_string()
        })
    } else {
        None
    };
    let rdp_tls_min = if proto == Protocol::Rdp {
        let v = ui.get_ed_rdp_tls_min().trim().to_string();
        Some(match v.as_str() {
            "1.0" | "1.1" | "1.2" | "1.3" => v,
            _ => "1.2".to_string(),
        })
    } else {
        None
    };
    let px_kind = ui.get_ed_proxy_kind().trim().to_string();
    let disable_proxy = proto == Protocol::Ssh && px_kind.is_empty();
    let serial_port = if proto == Protocol::Serial {
        host.clone()
    } else {
        String::new()
    };
    let proxy = if px_kind.is_empty() {
        None
    } else {
        Some(ProxyInput {
            kind: px_kind,
            host: ui.get_ed_proxy_host().trim().to_string(),
            port: ui.get_ed_proxy_port().trim().to_string(),
            username: ui.get_ed_proxy_user().trim().to_string(),
            password: ui.get_ed_proxy_pass().to_string(),
        })
    };
    let jump_hosts = if proto == Protocol::Ssh {
        build_jump_host_inputs(st)?
    } else {
        Vec::new()
    };
    Ok(TestConnectionInput {
        kind,
        profile_id: st.editor_service_id.clone(),
        host,
        port,
        username: ui.get_ed_user().trim().to_string(),
        password: ui.get_ed_password().to_string(),
        auth_method,
        key_path: None,
        key_content: if key_text.is_empty() {
            None
        } else {
            Some(key_text)
        },
        passphrase: if passphrase.is_empty() {
            None
        } else {
            Some(passphrase)
        },
        domain: if domain.is_empty() {
            None
        } else {
            Some(domain)
        },
        smb_share: if smb_share.is_empty() {
            None
        } else {
            Some(smb_share)
        },
        vnc_username_auth: ui.get_ed_vnc_username_auth(),
        vnc_tls_policy: if tls_policy.is_empty() {
            None
        } else {
            Some(tls_policy.clone())
        },
        vnc_tls_pinned_pem: (proto == Protocol::Vnc && tls_policy == "pinned")
            .then(|| tls_pinned_pem.clone()),
        rdp_tls_cert_policy,
        rdp_tls_min,
        rdp_allow_standard_security: (proto == Protocol::Rdp)
            .then(|| ui.get_ed_rdp_allow_standard_security()),
        rdp_allow_remote_clipboard_files: (proto == Protocol::Rdp)
            .then(|| ui.get_ed_rdp_allow_remote_clipboard_files()),
        legacy_algorithms: ui.get_ed_legacy_algorithms(),
        proxy,
        disable_proxy,
        jump_hosts,
        clear_jump_hosts: proto == Protocol::Ssh && ui.get_ed_clear_jump_hosts(),
        ftps: ui.get_ed_ftps(),
        ftps_accept_invalid_certs: ui.get_ed_ftps_accept_invalid(),
        serial_port,
        login_cleanup: ui.get_ed_login_cleanup(),
    })
}

fn open_editor_new(ui: &AppWindow, st: &mut Inner) {
    terminal::clear_focus(st);
    ui.set_ed_serial_ports(model(Vec::<SharedString>::new()));
    st.editor_service_id = None;
    st.editor_original_fav = false;
    st.editor_original_auth = String::new();
    let proto = Protocol::from_tab(st.model.proto_tab).unwrap_or(Protocol::Ssh);
    let group = match &st.model.group_sel {
        crate::model::GroupSel::Custom(name) => name.clone(),
        _ => String::new(),
    };
    reset_editor_advanced_ui(ui);
    reset_editor_test_ui(ui);
    st.editor_extra_keys.clear();
    st.editor_jump_hosts.clear();
    push_editor_extra_keys_ui(ui, st);
    push_editor_jump_hosts_ui(ui, st);
    reset_editor_agent_ui(ui, st);
    ui.set_ed_key_certificate("".into());
    ui.set_ed_otp_text("".into());
    ui.set_ed_jump_note("".into());
    ui.set_ed_clear_jump_hosts(false);
    ui.set_ed_confirm_login_cleanup(false);
    st.editor_test_token = 0;
    st.editor_test_sig.clear();
    ui.set_editor_title("新建连接".into());
    ui.set_ed_name("".into());
    ui.set_ed_protocol(proto.as_str().into());
    ui.set_ed_host("".into());
    ui.set_ed_port(
        proto
            .default_port()
            .map(|p| p.to_string())
            .unwrap_or_default()
            .into(),
    );
    ui.set_ed_user("".into());
    // 与现版一致：SSH 新建默认「自动」认证；其余协议默认密码。
    ui.set_ed_auth(
        if proto == Protocol::Ssh {
            "auto"
        } else {
            "password"
        }
        .into(),
    );
    ui.set_ed_group(group.into());
    ui.set_ed_fav(false);
    ui.set_ed_password("".into());
    ui.set_ed_domain("".into());
    ui.set_ed_auth_note("".into());
    ui.set_ed_error("".into());
    ui.set_ed_save_label("保存并连接".into());
    ui.set_ed_groups(editor_groups_ui(st));
    ui.set_editor_open(true);
    st.editor_open = true;
    if proto == Protocol::Ssh {
        request_editor_agent_identities(ui, st);
    }
}

fn open_editor_edit(ui: &AppWindow, st: &mut Inner, id: i32) {
    let Some(p) = st.model.find(id).cloned() else {
        return;
    };
    ui.set_ed_serial_ports(model(Vec::<SharedString>::new()));
    reset_editor_advanced_ui(ui);
    reset_editor_test_ui(ui);
    st.editor_extra_keys.clear();
    st.editor_jump_hosts.clear();
    push_editor_extra_keys_ui(ui, st);
    push_editor_jump_hosts_ui(ui, st);
    reset_editor_agent_ui(ui, st);
    ui.set_ed_key_certificate("".into());
    ui.set_ed_otp_text("".into());
    ui.set_ed_jump_note("".into());
    ui.set_ed_clear_jump_hosts(false);
    ui.set_ed_confirm_login_cleanup(false);
    st.editor_test_token = 0;
    st.editor_test_sig.clear();
    let detail = st.backend.service().get_profile(&p.service_id).ok();
    terminal::clear_focus(st);
    st.editor_service_id = Some(p.service_id.clone());
    st.editor_original_fav = p.fav;
    st.editor_original_auth = match p.auth {
        AuthMethod::Password => "password".into(),
        AuthMethod::PublicKey => "publickey".into(),
        AuthMethod::Agent => "agent".into(),
        AuthMethod::NtHash => "nthash".into(),
    };
    let auth_for_form = match p.auth {
        AuthMethod::Agent if p.protocol == Protocol::Ssh => "agent",
        AuthMethod::PublicKey if p.protocol == Protocol::Ssh => "publickey",
        AuthMethod::NtHash if matches!(p.protocol, Protocol::Rdp | Protocol::Smb) => "nthash",
        _ => "password",
    };
    let note = match p.auth {
        AuthMethod::PublicKey => format!(
            "当前凭证：{}（原为私钥认证）。密码留空保存将保留原凭证；输入新密码则改为密码认证。",
            p.auth.summary(p.extra_keys)
        ),
        _ => String::new(),
    };
    ui.set_editor_title("编辑连接".into());
    ui.set_ed_name(p.name.clone().into());
    ui.set_ed_protocol(p.protocol.as_str().into());
    ui.set_ed_host(p.host.clone().into());
    ui.set_ed_port(p.port.map(|v| v.to_string()).unwrap_or_default().into());
    ui.set_ed_user(p.username.clone().into());
    ui.set_ed_auth(auth_for_form.into());
    ui.set_ed_group(p.group.clone().unwrap_or_default().into());
    ui.set_ed_fav(p.fav);
    ui.set_ed_password("".into());
    ui.set_ed_domain(p.domain.clone().unwrap_or_default().into());
    ui.set_ed_auth_note(note.into());
    ui.set_ed_error("".into());
    ui.set_ed_save_label("保存".into());
    ui.set_ed_groups(editor_groups_ui(st));
    if let Some(d) = detail {
        ui.set_ed_jump_note(
            if d.jump_host_count > 0 {
                format!(
                    "已保存 {} 级跳板机（不回显秘密）；留空保留原链，填写或勾选清除后生效",
                    d.jump_host_count
                )
            } else {
                String::new()
            }
            .into(),
        );
        ui.set_ed_privacy(d.privacy);
        ui.set_ed_login_cleanup(d.login_cleanup);
        ui.set_ed_legacy_algorithms(d.legacy_algorithms);
        ui.set_ed_client_banner(d.client_banner.clone().into());
        ui.set_ed_init_commands(d.init_commands.join("\n").into());
        ui.set_ed_color_depth(
            if d.color_depth == 0 {
                String::new()
            } else {
                d.color_depth.to_string()
            }
            .into(),
        );
        ui.set_ed_rdp_resolution(d.rdp_resolution.clone().unwrap_or_default().into());
        ui.set_ed_rdp_fps(d.rdp_fps.map(|v| v.to_string()).unwrap_or_default().into());
        ui.set_ed_rdp_tls_cert_policy(
            if d.rdp_tls_cert_policy.trim().is_empty() {
                "systemRoots".to_string()
            } else {
                d.rdp_tls_cert_policy.clone()
            }
            .into(),
        );
        ui.set_ed_rdp_tls_min(
            if d.rdp_tls_min.trim().is_empty() {
                "1.2".to_string()
            } else {
                d.rdp_tls_min.clone()
            }
            .into(),
        );
        ui.set_ed_rdp_allow_standard_security(d.rdp_allow_standard_security);
        ui.set_ed_rdp_allow_remote_clipboard_files(d.rdp_allow_remote_clipboard_files);
        ui.set_ed_auto_restricted_admin(d.auto_enable_restricted_admin);
        ui.set_ed_vnc_username_auth(d.vnc_username_auth);
        // 旧版 VNC profile 的空白 TLS 策略在运行时视为 acceptAny，编辑时如实回显，
        // 避免保存时被静默切换为严格校验。
        ui.set_ed_vnc_tls_policy(
            if d.vnc_tls_policy.trim().is_empty() {
                "acceptAny".to_string()
            } else {
                d.vnc_tls_policy.clone()
            }
            .into(),
        );
        ui.set_ed_vnc_tls_pinned_pem(d.vnc_tls_pinned_pem.clone().into());
        ui.set_ed_ftps(d.ftps);
        ui.set_ed_ftps_accept_invalid(d.ftps_accept_invalid_certs);
        ui.set_ed_smb_wmi(d.smb_wmi);
        ui.set_ed_smb_share(d.smb_share.clone().into());
        ui.set_ed_agent_fingerprints(d.agent_allowed_fingerprints.join(",").into());
        if let Some(px) = &d.proxy {
            ui.set_ed_proxy_kind(px.kind.clone().into());
            ui.set_ed_proxy_host(px.host.clone().into());
            ui.set_ed_proxy_port(px.port.to_string().into());
            ui.set_ed_proxy_user(px.username.clone().into());
        }
        if let Some(sr) = &d.serial {
            ui.set_ed_serial_baud(sr.baud_rate.to_string().into());
            ui.set_ed_serial_data_bits(sr.data_bits.to_string().into());
            ui.set_ed_serial_stop_bits(sr.stop_bits.to_string().into());
            ui.set_ed_serial_parity(sr.parity.clone().into());
            ui.set_ed_serial_flow(sr.flow_control.clone().into());
        }
    }
    ui.set_editor_open(true);
    st.editor_open = true;
    if p.protocol == Protocol::Serial {
        refresh_editor_serial_ports(ui, st);
    }
    if p.protocol == Protocol::Ssh {
        request_editor_agent_identities(ui, st);
    }
}

fn close_editor(ui: &AppWindow, st: &mut Inner) {
    st.editor_open = false;
    st.editor_service_id = None;
    st.editor_original_auth.clear();
    ui.set_editor_open(false);
    reset_editor_test_ui(ui);
    st.editor_extra_keys.clear();
    st.editor_jump_hosts.clear();
    push_editor_extra_keys_ui(ui, st);
    push_editor_jump_hosts_ui(ui, st);
    reset_editor_agent_ui(ui, st);
    ui.set_ed_key_certificate("".into());
    ui.set_ed_otp_text("".into());
    ui.set_ed_jump_note("".into());
    ui.set_ed_clear_jump_hosts(false);
    ui.set_ed_confirm_login_cleanup(false);
    st.editor_test_token = 0;
    st.editor_test_sig.clear();
    ui.set_ed_error("".into());
    ui.set_ed_password("".into());
    if st.page == 1
        && !st.settings_open
        && !st.prompt_open
        && !st.confirm_open
        && !st.file_editor_open
    {
        terminal::request_focus(st);
        terminal::tick(ui, st);
    }
}

fn editor_protocol(ui: &AppWindow) -> Protocol {
    Protocol::from_form(&ui.get_ed_protocol()).unwrap_or(Protocol::Ssh)
}

fn perform_editor_save(ui: &AppWindow, st: &mut Inner) {
    let proto = editor_protocol(ui);
    let is_edit = st.editor_service_id.is_some();
    let host_in = ui.get_ed_host().trim().to_string();
    // 名称留空默认命名（与旧版分协议规则一致；空白字符也视为留空）：
    // 串口 → 设备名 /「串口设备」；本地 →「本地终端」；其它 → 主机 /「localhost」。
    let name = {
        let raw = ui.get_ed_name();
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            trimmed.to_string()
        } else {
            match proto {
                Protocol::Serial => {
                    if host_in.is_empty() {
                        "串口设备".to_string()
                    } else {
                        host_in.clone()
                    }
                }
                Protocol::Local => "本地终端".to_string(),
                _ => {
                    if host_in.is_empty() {
                        "localhost".to_string()
                    } else {
                        host_in.clone()
                    }
                }
            }
        }
    };
    let port_in = ui.get_ed_port().to_string();
    let user_in = ui.get_ed_user().trim().to_string();
    let auth_form = ui.get_ed_auth().to_string();
    let mut password = ui.get_ed_password().to_string();
    let domain_in = ui.get_ed_domain().trim().to_string();
    let group_text = ui.get_ed_group().to_string();
    let fav = ui.get_ed_fav();
    let key_text = ui.get_ed_key_text().to_string();
    let key_passphrase = ui.get_ed_key_passphrase().to_string();
    let key_certificate = ui.get_ed_key_certificate().trim().to_string();
    let otp_text = ui.get_ed_otp_text().trim().to_string();
    let privacy = ui.get_ed_privacy();
    let login_cleanup = ui.get_ed_login_cleanup();
    let legacy_algorithms = ui.get_ed_legacy_algorithms();
    let client_banner = ui.get_ed_client_banner();
    let init_commands: Vec<String> = ui
        .get_ed_init_commands()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let color_depth: u8 = ui
        .get_ed_color_depth()
        .trim()
        .parse::<u8>()
        .ok()
        .filter(|v| matches!(v, 8 | 16 | 24 | 32))
        .unwrap_or(0);
    let rdp_resolution = ui.get_ed_rdp_resolution().trim().to_string();
    let rdp_fps = ui
        .get_ed_rdp_fps()
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|v| matches!(v, 30 | 60));
    let rdp_tls_cert_policy = if proto == Protocol::Rdp {
        let v = ui.get_ed_rdp_tls_cert_policy().trim().to_string();
        if v == "acceptInvalid" {
            "acceptInvalid".to_string()
        } else {
            "systemRoots".to_string()
        }
    } else {
        String::new()
    };
    let rdp_tls_min = if proto == Protocol::Rdp {
        let v = ui.get_ed_rdp_tls_min().trim().to_string();
        match v.as_str() {
            "1.0" | "1.1" | "1.2" | "1.3" => v,
            _ => "1.2".to_string(),
        }
    } else {
        String::new()
    };
    let rdp_allow_standard_security =
        proto == Protocol::Rdp && ui.get_ed_rdp_allow_standard_security();
    let rdp_allow_remote_clipboard_files =
        proto == Protocol::Rdp && ui.get_ed_rdp_allow_remote_clipboard_files();
    let auto_enable_restricted_admin = ui.get_ed_auto_restricted_admin();
    let vnc_username_auth = ui.get_ed_vnc_username_auth();
    let vnc_tls_policy = ui.get_ed_vnc_tls_policy().trim().to_string();
    let vnc_tls_pinned_pem = ui.get_ed_vnc_tls_pinned_pem().trim().to_string();
    if proto == Protocol::Vnc
        && vnc_tls_policy.eq_ignore_ascii_case("pinned")
        && vnc_tls_pinned_pem.is_empty()
    {
        ui.set_ed_error("VNC 固定证书模式需要填写 PEM 证书".into());
        return;
    }
    let ftps = ui.get_ed_ftps();
    let ftps_accept_invalid_certs = ui.get_ed_ftps_accept_invalid();
    let smb_wmi = ui.get_ed_smb_wmi();
    let smb_share = ui.get_ed_smb_share().trim().to_string();
    let agent_allowed_fingerprints = ui.get_ed_agent_fingerprints().trim().to_string();

    if !backend::auth_allowed(proto, &auth_form) {
        ui.set_ed_error("当前协议不支持所选的认证方式".into());
        return;
    }

    // Host / port validation (mirrors the previous demo editor).
    let host = if proto == Protocol::Local {
        if host_in.is_empty() {
            "127.0.0.1".to_string()
        } else {
            host_in
        }
    } else if host_in.is_empty() {
        ui.set_ed_error(
            if proto == Protocol::Serial {
                "串口连接需要填写串口设备（如 COM3）"
            } else {
                "主机 / 地址不能为空"
            }
            .into(),
        );
        return;
    } else {
        host_in
    };
    let port_text = match proto {
        Protocol::Local | Protocol::Serial => String::new(),
        _ => match parse_port(&port_in, proto) {
            Ok(Some(p)) => p.to_string(),
            Ok(None) => proto
                .default_port()
                .map(|p| p.to_string())
                .unwrap_or_default(),
            Err(e) => {
                ui.set_ed_error(e.into());
                return;
            }
        },
    };

    // 认证/凭证校验（与现版 editor 对齐的关键规则）。
    let requires_secret = matches!(
        proto,
        Protocol::Ssh
            | Protocol::Rdp
            | Protocol::Vnc
            | Protocol::Telnet
            | Protocol::Ftp
            | Protocol::Smb
    );
    if auth_form == "nthash" {
        if user_in.is_empty() {
            ui.set_ed_error("NT hash 认证需要填写用户名（RDP / SMB 用户名为必填）".into());
            return;
        }
        if !password.trim().is_empty() {
            match normalize_nt_hash(&password) {
                Ok(n) => password = n,
                Err(e) => {
                    ui.set_ed_error(e.into());
                    return;
                }
            }
        } else if !is_edit {
            ui.set_ed_error("NT hash 认证需要填写 NT hash（或改用密码认证）".into());
            return;
        }
    }
    let has_extra_key = st
        .editor_extra_keys
        .iter()
        .any(|k| !k.content.trim().is_empty());
    if auth_form == "publickey" && !is_edit && key_text.trim().is_empty() && !has_extra_key {
        ui.set_ed_error("私钥认证需要粘贴私钥内容（-----BEGIN ... PRIVATE KEY-----）".into());
        return;
    }
    for (i, k) in st.editor_extra_keys.iter().enumerate() {
        if !k.content.trim().is_empty() && !k.content.contains("PRIVATE KEY-----") {
            ui.set_ed_error(
                format!("私钥 #{} 格式无效：需为 PEM / OpenSSH 私钥全文", i + 2).into(),
            );
            return;
        }
    }
    if !key_text.trim().is_empty() && !key_text.contains("PRIVATE KEY-----") {
        ui.set_ed_error("私钥格式无效：需为 PEM / OpenSSH 私钥全文".into());
        return;
    }
    if !is_edit
        && requires_secret
        && matches!(auth_form.as_str(), "password" | "nthash")
        && password.is_empty()
    {
        ui.set_ed_error(
            if auth_form == "nthash" {
                "NT hash 认证需要填写 NT hash（或改用密码认证）"
            } else if proto == Protocol::Ssh {
                "请输入密码（SSH 也可选择自动 / Agent / 私钥认证）"
            } else {
                "请输入密码"
            }
            .into(),
        );
        return;
    }

    let username = if proto == Protocol::Local && user_in.is_empty() {
        "local".to_string()
    } else {
        user_in
    };
    let group = if group_text.trim().is_empty() {
        None
    } else {
        match validate_group_name(group_text.trim()) {
            Ok(n) => Some(n),
            Err(e) => {
                ui.set_ed_error(format!("分组名无效：{e}").into());
                return;
            }
        }
    };
    let auth_method = backend::auth_method_for(proto, &auth_form);
    let mut keys = Vec::new();
    if proto == Protocol::Ssh && auth_form == "publickey" {
        if !key_text.trim().is_empty() {
            keys.push(PrivateKeyInput {
                content: key_text,
                passphrase: key_passphrase,
                certificate: key_certificate,
            });
        }
        for k in &st.editor_extra_keys {
            if k.content.trim().is_empty() {
                continue;
            }
            keys.push(PrivateKeyInput {
                content: k.content.clone(),
                passphrase: k.passphrase.clone(),
                certificate: k.certificate.trim().to_string(),
            });
        }
    }
    let jump_hosts = if proto == Protocol::Ssh {
        match build_jump_host_inputs(st) {
            Ok(v) => v,
            Err(e) => {
                ui.set_ed_error(e.into());
                return;
            }
        }
    } else {
        Vec::new()
    };
    let clear_jump_hosts = proto == Protocol::Ssh && ui.get_ed_clear_jump_hosts();
    let proxy_kind = ui.get_ed_proxy_kind().trim().to_string();
    let proxy = if proto == Protocol::Ssh && !proxy_kind.is_empty() {
        let p_host = ui.get_ed_proxy_host().trim().to_string();
        if p_host.is_empty() {
            ui.set_ed_error("代理主机不能为空（或选择「直连」清除代理）".into());
            return;
        }
        let p_port_raw = ui.get_ed_proxy_port().trim().to_string();
        let p_port: u16 = if p_port_raw.is_empty() {
            if proxy_kind == "http" {
                8080
            } else {
                1080
            }
        } else {
            match p_port_raw.parse::<u16>() {
                Ok(v) if (1..=65535).contains(&v) => v,
                _ => {
                    ui.set_ed_error("代理端口必须为 1-65535 的数字".into());
                    return;
                }
            }
        };
        Some(ProxyInput {
            kind: proxy_kind,
            host: p_host,
            port: p_port.to_string(),
            username: ui.get_ed_proxy_user().trim().to_string(),
            password: ui.get_ed_proxy_pass().to_string(),
        })
    } else {
        None
    };
    let serial = if proto == Protocol::Serial {
        let baud = ui
            .get_ed_serial_baud()

            .trim()
            .parse::<u32>()
            .ok()
            .filter(|v| *v > 0)
            .unwrap_or(115_200);
        let data_bits = ui
            .get_ed_serial_data_bits()
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|v| matches!(v, 5..=8))
            .unwrap_or(8);
        let stop_bits = ui
            .get_ed_serial_stop_bits()
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|v| matches!(v, 1 | 2))
            .unwrap_or(1);
        let parity = {
            let p = ui.get_ed_serial_parity().trim().to_string();
            if matches!(p.as_str(), "none" | "even" | "odd") {
                p
            } else {
                "none".into()
            }
        };
        let flow = {
            let f = ui.get_ed_serial_flow().trim().to_string();
            if matches!(f.as_str(), "none" | "software" | "hardware") {
                f
            } else {
                "none".into()
            }
        };
        Some(SerialConfigJson {
            name: (!name.trim().is_empty()).then(|| name.trim().to_string()),
            port: host.clone(),
            baud_rate: baud,
            data_bits,
            stop_bits,
            parity,
            flow_control: flow,
        })
    } else {
        None
    };
    let conn = NewConnection {
        name,
        kind: backend::kind_for_protocol(proto),
        host,
        port: port_text,
        username,
        password,
        domain: if proto == Protocol::Rdp {
            domain_in
        } else {
            String::new()
        },
        vnc_username_auth,
        auth_method,
        keys,
        proxy,
        init_commands,
        client_banner: client_banner.trim().to_string(),
        privacy_mode: privacy,
        login_cleanup,
        color_depth,
        auto_enable_restricted_admin: proto == Protocol::Rdp
            && auth_method == 2
            && auto_enable_restricted_admin,
        ftps: proto == Protocol::Ftp && ftps,
        ftps_accept_invalid_certs: proto == Protocol::Ftp && ftps && ftps_accept_invalid_certs,
        group,
        legacy_algorithms: proto == Protocol::Ssh && legacy_algorithms,
        jump_hosts,
        clear_jump_hosts,
        vnc_tls_policy,
        vnc_tls_pinned_pem: if proto == Protocol::Vnc {
            vnc_tls_pinned_pem
        } else {
            String::new()
        },
        agent_allowed_fingerprints,
        rdp_resolution,
        rdp_fps,
        rdp_tls_cert_policy,
        rdp_tls_min,
        rdp_allow_standard_security,
        rdp_allow_remote_clipboard_files,
        smb_wmi: proto == Protocol::Smb && smb_wmi,
        serial,
        smb_share,
    };

    let service = st.backend.service();
    let result = match &st.editor_service_id {
        Some(id) => service.update_profile(id, conn).map(|p| (p, true)),
        None => service.create_profile(conn).map(|p| (p, false)),
    };
    match result {
        Ok((dto, was_edit)) => {
            // 一次性 OTP 仅在下一次 SSH 连接握手时由 jsh-ssh 读取并清除。
            if !was_edit && proto == Protocol::Ssh && !otp_text.is_empty() {
                if let Err(e) = st.backend.service().set_ssh_otp(&otp_text) {
                    ui.set_ed_error(format!("设置 OTP 失败：{e}").into());
                    return;
                }
            }
            // Favorites are managed through the tag toggle API.
            if fav != st.editor_original_fav || (!was_edit && fav) {
                let _ = service.toggle_fav(&dto.id);
            }
            let created_name = dto.name.clone();
            // 新建后若当前停留在自定义分组但新连接不在该分组，切到新连接所属分组（避免“保存后消失”）。
            if !was_edit {
                let cur_custom = match st.prefs.connections.group_sel.clone() {
                    GroupSelection::Custom(cur) => Some(cur),
                    _ => None,
                };
                if let Some(cur) = cur_custom {
                    if dto.group.as_deref() != Some(cur.as_str()) {
                        st.prefs.mark_scalar_explicit(ScalarField::GroupSel);
                        st.prefs.connections.group_sel = match &dto.group {
                            Some(g) => GroupSelection::Custom(g.clone()),
                            None => GroupSelection::All,
                        };
                        st.model
                            .set_group_sel(&st.prefs.connections.group_sel.as_storage_value());
                        mark_prefs_dirty(st);
                    }
                }
            }
            close_editor(ui, st);
            reload_home(ui, st);
            if was_edit {
                notify(ui, &st.toast_gen, format!("已保存连接：{created_name}"));
            } else {
                // 与现版「保存并连接」一致：新建保存成功后立即打开对应连接会话。
                notify(ui, &st.toast_gen, format!("已保存连接：{created_name}"));
                if !st.suppress_save_connect_for_test {
                    let model_id = st
                        .model
                        .connections
                        .iter()
                        .find(|c| c.service_id == dto.id)
                        .map(|c| c.id);
                    if let Some(model_id) = model_id {
                        open_profile_session(ui, st, model_id);
                    }
                }
            }
        }
        Err(e) => {
            ui.set_ed_error(e.into());
        }
    }
}

// ── prompts / confirms ────────────────────────────────────────────────────

/// 关闭通用确认框并归还焦点（Esc / 取消按钮共用）。
fn close_confirm(ui: &AppWindow, st: &mut Inner) {
    match st.confirm_action.take() {
        Some(ConfirmAction::SmbEnableRam { .. }) => {
            st.smb_ram_busy = false;
            st.smb_ram_label.clear();
            push_workspace(ui, st);
        }
        Some(ConfirmAction::McpCallTool { server, tool, .. }) => {
            st.extra_ui.mcp_calling = false;
            st.extra_ui.mcp_call_pending_args = None;
            st.extra_ui.mcp_call_result =
                format!("[Cancelled] {tool} @ {server}\n用户已取消调用");
            push_extra_ui(ui, st);
        }
        Some(ConfirmAction::QuitDiscardFileEdit) => {
            // 取消更新退出确认：清除待安装路径，不启动安装程序（保留已验证记录）。
            cancel_pending_update_install(ui, st);
        }
        _ => {}
    }
    st.confirm_open = false;
    st.confirm_action = None;
    ui.set_confirm_open(false);
    ui.set_confirm_third_label("".into());
    ui.set_confirm_third_primary(false);
    ui.set_confirm_check_label("".into());
    ui.set_confirm_checked(false);
    ui.set_confirm_danger(true);
    restore_focus_if_workspace(st);
    terminal::tick(ui, st);
}

fn show_prompt(
    ui: &AppWindow,
    st: &mut Inner,
    mode: PromptMode,
    title: &str,
    message: &str,
    placeholder: &str,
    confirm_label: &str,
    value: &str,
) {
    terminal::clear_focus(st);
    st.prompt_mode = Some(mode);
    st.prompt_open = true;
    ui.set_prompt_title(title.into());
    ui.set_prompt_message(message.into());
    ui.set_prompt_placeholder(placeholder.into());
    ui.set_prompt_confirm_label(confirm_label.into());
    ui.set_prompt_value(value.into());
    ui.set_prompt_error("".into());
    ui.set_prompt_password(false);
    ui.set_prompt_choices_label("".into());
    ui.set_prompt_choices(model(Vec::<SharedString>::new()));
    ui.set_prompt_open(true);
}

fn close_prompt(ui: &AppWindow, st: &mut Inner) {
    st.prompt_open = false;
    st.prompt_mode = None;
    ui.set_prompt_error("".into());
    ui.set_prompt_open(false);
    ui.set_prompt_value("".into());
    ui.set_prompt_password(false);
    restore_focus_if_workspace(st);
    terminal::tick(ui, st);
}

// ── app shutdown ──────────────────────────────────────────────────────────

fn collect_sids(st: &Inner) -> Vec<String> {
    let mut sids: Vec<String> = st
        .sessions
        .iter()
        .filter_map(|s| s.service_sid.clone())
        .collect();
    // 处于 8 秒撤销窗口的已关闭标签仍占用真实服务会话，退出/销毁窗口时一并关闭。
    for tab in &st.closed_tabs {
        if let Some(sid) = &tab.primary.service_sid {
            sids.push(sid.clone());
        }
        for sec in &tab.secondary {
            if let Some(sid) = &sec.service_sid {
                sids.push(sid.clone());
            }
        }
    }
    sids
}

/// Flush preferences, close live sessions and stop the service runtime.
/// Safe to call multiple times.
pub fn shutdown_app(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    crate::tray::shutdown();
    let (backend, mut sids, pref_err) = {
        let mut st = inner.borrow_mut();
        save_window_geometry_on_exit(ui, &mut st);
        let err = persist_prefs_now(&mut st);
        let sids = collect_sids(&st);
        if let Some(sid) = st.metrics_watched.take() {
            let _ = st.backend.service().set_metrics_watch(&sid, false);
        }
        terminal::shutdown(&mut st);
        (st.backend.clone(), sids, err)
    };
    sids.extend(shutdown_detached_sessions());
    // 事件循环退出后统一释放独立窗口强句柄。
    DETACHED_WINDOWS.with(|reg| reg.borrow_mut().clear());
    if let Some(e) = pref_err {
        eprintln!("[shutdown] {e}");
    }
    backend.shutdown(&sids);
    let _ = ui.hide();
}

