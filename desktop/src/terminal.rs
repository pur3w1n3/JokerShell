//! UI-thread terminal manager: one `TerminalSession` per real service session.
//!
//! `TerminalSession` objects live exclusively on the Slint UI thread. Background
//! tabs/panes keep feeding their headless core (detached binding, no row images);
//! every visible pane of the active tab (primary + optional split pane) stays
//! attached, refreshed and fitted independently, and keyboard/IME input routes
//! to the focused pane only.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::rc::Rc;

use jsh_core::SessionId;
use jsh_protocol::Command;
use jsh_terminal_view::{
    ClipboardProvider, HostEvent, InputEvent, Key, MemoryClipboard, Modifiers, SearchOptions,
    Shortcut, TerminalBinding, TerminalSession, TerminalTheme,
};
use slint::language::PointerEvent;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::{Inner, Phase};
use crate::presets::{get_background, resolve_term_theme, Settings};
use crate::{AppWindow, SearchHighlight};

/// Bridge between terminal copy/paste and the native clipboard crate, with in-process
/// fallback when the system clipboard is unavailable or busy.
#[derive(Clone)]
pub struct DesktopClipboard {
    fallback: MemoryClipboard,
    prefer_fallback: Rc<Cell<bool>>,
}

impl DesktopClipboard {
    fn new(fallback: MemoryClipboard) -> Self {
        Self {
            fallback,
            prefer_fallback: Rc::new(Cell::new(false)),
        }
    }
}

impl ClipboardProvider for DesktopClipboard {
    fn read(&mut self) -> io::Result<String> {
        // 每次粘贴优先读取真实系统剪贴板（不在偶发写失败后永久锁定到内存回退），
        // 仅当系统剪贴板不可用或为空时回退到最近一次应用内复制内容。
        match jsh_clipboard::read_text() {
            Ok(Some(text)) if !text.is_empty() => {
                self.prefer_fallback.set(false);
                Ok(text)
            }
            Ok(_) | Err(_) => Ok(self.fallback.text()),
        }
    }

    fn write(&mut self, text: String) -> io::Result<()> {
        self.fallback.set(&text);
        match jsh_clipboard::write_text(&text) {
            Ok(()) => {
                self.prefer_fallback.set(false);
                Ok(())
            }
            Err(error) => {
                self.prefer_fallback.set(true);
                Err(io::Error::other(error))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    width: f32,
    height: f32,
    origin_x: f32,
    origin_y: f32,
}

#[derive(Clone, PartialEq)]
struct FitStamp {
    session_id: i32,
    width: f32,
    height: f32,
    scale: f32,
    font_size: u32,
    font_family: String,
    line_height: u32,
}

#[derive(Clone, Default)]
struct PaneSearchState {
    open: bool,
    text: String,
    result: String,
    focus: i32,
}

pub struct TerminalManager {
    /// Per visible pane slot (0 = primary/left/top, 1 = secondary/right/bottom).
    geometries: [Option<Geometry>; 4],
    fit_stamps: [Option<FitStamp>; 4],
    scale: f32,
    /// Search state is kept per live session (so each pane owns independent state).
    searches: HashMap<i32, PaneSearchState>,
    focus_request_seq: [i32; 4],
    focus_request_pending: [bool; 4],
    terminal_focus: bool,
    /// Session id whose TerminalBinding currently has focus.
    focused_session: Option<i32>,
    /// 上一次向 OS 上报 IME 坐标的签名（(session_id, origin_x*10, origin_y*10)），
    /// 避免在终端静止时以 50 Hz 频率重复触发系统 IME 重定位 syscall。
    last_ime_stamp: Option<(i32, i32, i32)>,
    last_preedit: HashMap<i32, String>,
    /// Last PTY dimensions sent per session to dedupe repeated Resize calls.
    last_pty_size: HashMap<i32, (u16, u16)>,
    /// Number of PTY resize commands actually sent per session (diagnostics).
    resize_sent: HashMap<i32, u32>,
    pub(crate) dirty: bool,
    pub(crate) copy_on_select: bool,
    clipboard: DesktopClipboard,
}

impl TerminalManager {
    pub fn new() -> Self {
        let clipboard = DesktopClipboard::new(MemoryClipboard::new(""));
        Self {
            geometries: [None, None, None, None],
            fit_stamps: [None, None, None, None],
            scale: 1.0,
            searches: HashMap::new(),
            focus_request_seq: [0, 0, 0, 0],
            focus_request_pending: [false, false, false, false],
            terminal_focus: false,
            focused_session: None,
            last_ime_stamp: None,
            last_preedit: HashMap::new(),
            last_pty_size: HashMap::new(),
            resize_sent: HashMap::new(),
            dirty: false,
            copy_on_select: false,
            clipboard,
        }
    }
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new()
    }
}

pub struct TerminalDebugInfo {
    pub attached: bool,
    pub visible_text: String,
    pub history_limit: usize,
    pub history_lines: usize,
    pub upstream_history_lines: usize,
    pub archived_lines: usize,
    pub archive_gap: bool,
    pub font_size: f32,
    pub font_family: String,
    pub theme_id: String,
    pub search_count: usize,
    pub cols: u16,
    pub rows: u16,
    pub resize_count: u32,
}

fn current_settings(st: &Inner) -> Settings {
    if st.settings_open {
        st.settings_draft.clone()
    } else {
        st.settings_saved.clone()
    }
}

/// 终端实际使用的等宽字体：用户留空时回退到与原版一致的 Cascadia Code 默认栈。
fn effective_term_font(settings: &Settings) -> &str {
    let custom = settings.term_font.trim();
    if custom.is_empty() {
        crate::app::DEFAULT_TERM_FONT
    } else {
        custom
    }
}

fn apply_terminal_settings(term: &mut TerminalSession, settings: &Settings) {
    let light = get_background(&settings.background).light;
    let resolved = resolve_term_theme(&settings.term_theme, light);
    let palette = TerminalTheme::from_id(resolved.id).unwrap_or_else(TerminalTheme::joker_dark);
    if term.theme().id != palette.id {
        term.set_theme(palette);
    }
    let family = effective_term_font(settings);
    if term.font_family() != family {
        term.set_font_family(family);
    }
    let font_size = settings.term_font_size.clamp(9, 24) as f32;
    if (term.font_size() - font_size).abs() > 0.001 {
        term.set_font_size(font_size);
    }
    let line_height = settings.term_line_height as f32 / 100.0;
    if (term.line_height() - line_height).abs() > 0.001 {
        term.set_line_height(line_height);
    }
    term.set_cursor_style_id(&settings.term_cursor);
    let limit = settings.term_scrollback.clamp(100, 100_000) as usize;
    if term.history_limit() != limit {
        term.set_history_limit(limit);
    }
}

/// Update theme/font/line-height/cursor/scrollback on every live terminal session
/// (preview, cancel, save, reset and theme-preset paths all end up here); every visible
/// pane refits so cols/rows and the PTY size follow the new cell geometry.
pub fn apply_settings(st: &mut Inner, settings: &Settings) {
    for session in &mut st.sessions {
        if let Some(term) = &session.terminal {
            apply_terminal_settings(&mut term.borrow_mut(), settings);
        }
    }
    st.terminal_mgr.fit_stamps = [None, None, None, None];
    st.terminal_mgr.dirty = true;
}

/// Create the terminal session for a newly ready real service session and feed any output
/// bytes cached before `SessionReady`.
pub fn ensure_terminal(st: &mut Inner, idx: usize, cached_output: Option<Vec<u8>>) {
    if st.sessions[idx].terminal.is_none() {
        let settings = current_settings(st);
        let limit = settings.term_scrollback.clamp(100, 100_000) as usize;
        let mut term = TerminalSession::new(80, 24, limit);
        term.set_clipboard(st.terminal_mgr.clipboard.clone());
        apply_terminal_settings(&mut term, &settings);
        if let Some(bytes) = &cached_output {
            if !bytes.is_empty() {
                term.feed(bytes);
            }
        }
        st.sessions[idx].terminal = Some(Rc::new(RefCell::new(term)));
        st.terminal_mgr.fit_stamps = [None, None, None, None];
        st.terminal_mgr.last_pty_size.remove(&st.sessions[idx].id);
        st.terminal_mgr.dirty = true;
    } else if let Some(bytes) = cached_output {
        if !bytes.is_empty() {
            if let Some(term) = &st.sessions[idx].terminal {
                term.borrow_mut().feed(&bytes);
                st.terminal_mgr.dirty = true;
            }
        }
    }
}

/// Zmodem / trzsz 输出检测器（与旧版前端 zmodemDetect.ts、后端 jsh-pty 语义一致）：
/// 只观察输出字节并给出一次提示，绝不拦截或改写字节流。
#[derive(Default)]
pub(crate) struct ZmodemDetector {
    tail: String,
    seen_sz: bool,
    seen_trz: bool,
    seen_tsz: bool,
    reported: std::collections::HashSet<&'static str>,
}

impl ZmodemDetector {
    const MAX_TAIL: usize = 64 * 1024;

    /// 喂入一段输出字节，返回本次新产生的信号（rz / sz / trz / tsz）。
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<&'static str> {
        if bytes.is_empty() {
            return Vec::new();
        }
        self.tail.push_str(&String::from_utf8_lossy(bytes));
        let mut out = Vec::new();
        if !self.reported.contains("rz") && has_command_token(&self.tail, "rz") {
            self.reported.insert("rz");
            out.push("rz");
        }
        if !self.seen_sz && has_command_token(&self.tail, "sz") {
            self.seen_sz = true;
        }
        if !self.reported.contains("sz") && self.seen_sz && has_zmodem_header(&self.tail) {
            self.reported.insert("sz");
            out.push("sz");
        }
        if !self.seen_trz && has_command_token(&self.tail, "trz") {
            self.seen_trz = true;
        }
        if !self.seen_tsz && has_command_token(&self.tail, "tsz") {
            self.seen_tsz = true;
        }
        let has_marker = self.tail.contains('\u{1e}') || has_ts_prefix(&self.tail);
        if !self.reported.contains("trz")
            && self.seen_trz
            && (has_marker || has_command_token(&self.tail, "trz"))
        {
            self.reported.insert("trz");
            out.push("trz");
        }
        if !self.reported.contains("tsz")
            && self.seen_tsz
            && (has_marker || has_command_token(&self.tail, "tsz"))
        {
            self.reported.insert("tsz");
            out.push("tsz");
        }
        if self.tail.len() > Self::MAX_TAIL {
            let mut cut = self.tail.len() - Self::MAX_TAIL;
            while cut < self.tail.len() && !self.tail.is_char_boundary(cut) {
                cut += 1;
            }
            self.tail.drain(..cut);
        }
        out
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

fn is_boundary(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(c) => c.is_whitespace() || c == '\u{1e}',
    }
}

fn has_command_token(haystack: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    for (idx, _) in haystack.match_indices(token) {
        let before = haystack[..idx].chars().next_back();
        let after = haystack[idx + token.len()..].chars().next();
        if is_boundary(before) && is_boundary(after) {
            return true;
        }
    }
    false
}

fn has_zmodem_header(haystack: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if &bytes[i..i + 2] == b"**" && bytes[i + 2] == b'B' {
            let hex = bytes[i + 3..]
                .iter()
                .take_while(|b| b.is_ascii_hexdigit())
                .count();
            if hex >= 4 {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn has_ts_prefix(haystack: &str) -> bool {
    for (idx, _) in haystack.match_indices("TS") {
        let before = haystack[..idx].chars().next_back();
        if is_boundary(before) {
            return true;
        }
    }
    false
}

/// 面向用户的 Zmodem 提示文案（明确说明不是完整传输）。
pub(crate) fn zmodem_notice(signal: &str) -> String {
    let kind = if signal == "rz" || signal == "sz" {
        "Zmodem"
    } else {
        "trzsz"
    };
    format!(
        "检测到 {kind} 传输（{signal}；rz/sz/trz/tsz），请在弹出的对话框中选择本地文件（当前原生终端只提示，不接管传输）。传文件可改用文件面板的 SFTP 上传/下载或压缩传输。"
    )
}

/// Feed live terminal output into the session core (active or background, any pane).
/// 返回 true 表示后台会话首次收到未查看输出（标签需要显示圆点）。
pub fn feed_output(st: &mut Inner, service_sid: &str, bytes: &[u8]) -> bool {
    let Some(idx) = st
        .sessions
        .iter()
        .position(|s| s.service_sid.as_deref() == Some(service_sid))
    else {
        return false;
    };
    crate::app::append_output(&mut st.sessions[idx].output, bytes);
    // 显示用字节可做保守的纯文本着色；原始字节仍完整保留给会话/检测器。
    let display = st.sessions[idx].colorizer.feed(bytes);
    if let Some(term) = st.sessions[idx].terminal.clone() {
        term.borrow_mut().feed(&display);
    }
    let active = st.active_index() == Some(idx);
    let became_background_output = !active && !st.sessions[idx].has_output;
    if !active {
        st.sessions[idx].has_output = true;
    }
    let signals = st.sessions[idx].zmodem.feed(bytes);
    let had_signal = !signals.is_empty();
    for sig in signals {
        st.pending_zmodem_notices.push(zmodem_notice(sig));
    }
    if became_background_output || had_signal {
        st.tabs_dirty = true;
    }
    st.terminal_mgr.dirty = true;
    became_background_output
}

fn visible_slot_indices(st: &Inner) -> [Option<usize>; 4] {
    let mut out = [None; 4];
    for (slot, (_, idx)) in st.visible_leaf_bindings().into_iter().take(4).enumerate() {
        out[slot] = idx;
    }
    out
}

fn session_index_for_slot(st: &Inner, slot: usize) -> Option<usize> {
    visible_slot_indices(st).get(slot).copied().flatten()
}

fn terminal_for_slot(st: &Inner, slot: usize) -> Option<Rc<RefCell<TerminalSession>>> {
    let idx = session_index_for_slot(st, slot)?;
    st.sessions[idx].terminal.clone()
}

fn active_terminal(st: &Inner) -> Option<Rc<RefCell<TerminalSession>>> {
    terminal_for_slot(st, st.active_pane_slot())
}

fn term_by_tab(st: &Inner, tab_id: i32) -> Option<Rc<RefCell<TerminalSession>>> {
    st.sessions
        .iter()
        .find(|s| s.id == tab_id)
        .and_then(|s| s.terminal.clone())
}

fn modal_open(st: &Inner) -> bool {
    st.settings_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
        || st.command_open
        || st.picker_open
        || st.shortcuts_help_open
        || st.server_mod_open
        || st.update_modal_open
        || st.vault_mode_is_uninitialized()
        || st.right_panel_input_focused
        || st.file_panel_input_focused
        || st.file_path_input_focused
}

fn search_open_in_slot(st: &Inner, slot: usize) -> bool {
    let Some(idx) = session_index_for_slot(st, slot) else {
        return false;
    };
    let id = st.sessions[idx].id;
    st.terminal_mgr.searches.get(&id).is_some_and(|s| s.open)
}

/// 当前是否存在终端搜索输入框占用焦点（打开搜索条即视为输入态）。
pub fn active_search_open(st: &Inner) -> bool {
    search_open_in_slot(st, st.active_pane_slot())
}

/// 终端视图当前是否持有键盘焦点（用于全局快捷键的终端内/外分档）。
pub fn has_terminal_focus(st: &Inner) -> bool {
    st.terminal_mgr.terminal_focus
}

/// 当前焦点窗格绑定的真实终端会话（供右键菜单操作）。
pub fn active_session_terminal(st: &Inner) -> Option<Rc<RefCell<TerminalSession>>> {
    active_terminal(st)
}

/// 读取终端剪贴板桥的当前文本。
pub fn clipboard_read_text(st: &mut Inner) -> String {
    st.terminal_mgr.clipboard.read().unwrap_or_default()
}

/// 重置当前焦点终端字号（右键菜单 / Ctrl+0 共用）。
pub fn reset_active_zoom(ui: &AppWindow, st: &mut Inner) {
    let Some(term) = active_terminal(st) else {
        return;
    };
    term.borrow_mut().reset_zoom();
    st.terminal_mgr.fit_stamps = [None, None, None, None];
    st.terminal_mgr.dirty = true;
    request_focus(st);
    tick(ui, st);
}

/// 当前焦点窗格对应的会话索引；无 pane 树时回退到活动标签。
pub(crate) fn focused_terminal_session_index(st: &Inner) -> Option<usize> {
    let has_panes = st
        .active_index()
        .and_then(|i| st.sessions.get(i))
        .and_then(|s| s.panes.as_ref())
        .is_some();
    if has_panes {
        st.active_pane_index()
    } else {
        st.active_index()
    }
}

/// 向当前焦点终端逐字符输入一行文本并回车（文件面板「在终端进入此目录」等）。
pub fn send_line_to_active(ui: &AppWindow, st: &mut Inner, line: &str) {
    let Some(idx) = focused_terminal_session_index(st) else {
        return;
    };
    let Some(term) = st.sessions.get(idx).and_then(|s| s.terminal.clone()) else {
        return;
    };
    let mut events: Vec<InputEvent> = Vec::new();
    {
        let mut t = term.borrow_mut();
        for ch in line.chars() {
            events.extend(t.handle_key(Key::Text(ch.to_string()), Modifiers::default()));
        }
        events.extend(t.handle_key(Key::Enter, Modifiers::default()));
    }
    dispatch_input_events(st, &events);
    request_focus(st);
    st.terminal_mgr.dirty = true;
    tick(ui, st);
}

/// 仅当焦点窗格终端属于 `expected_tab_id` 对应会话时才发送命令，防止分屏/多标签下
/// 把当前文件面板的 `cd /d` / POSIX 路径错误发给另一协议或另一主机的终端。
pub fn send_line_to_active_session(
    ui: &AppWindow,
    st: &mut Inner,
    expected_tab_id: i32,
    line: &str,
) -> Result<(), String> {
    let Some(focused_idx) = focused_terminal_session_index(st) else {
        return Err("当前焦点窗格没有可用的终端".into());
    };
    let Some(session) = st.sessions.get(focused_idx) else {
        return Err("当前焦点窗格没有可用的终端".into());
    };
    if session.id != expected_tab_id {
        return Err(
            "当前焦点窗格属于其它会话，已阻止发送当前文件面板的路径；请先聚焦当前标签的终端窗格"
                .into(),
        );
    }
    if session.graphics() || session.terminal.is_none() {
        return Err("当前焦点窗格没有可用的终端".into());
    }
    send_line_to_active(ui, st, line);
    Ok(())
}

/// 把文本粘贴进当前焦点终端（右键菜单/粘贴快捷键/多行粘贴确认框共用）。
pub fn paste_text_into_active(ui: &AppWindow, st: &mut Inner, text: &str) {
    let idx = st.active_pane_index().or_else(|| st.active_index());
    let Some(idx) = idx else {
        return;
    };
    let Some(term) = st.sessions[idx].terminal.clone() else {
        return;
    };
    let events = term.borrow_mut().paste_text(text);
    if let Some(sid) = st.sessions[idx].service_sid.clone() {
        for ev in &events {
            if let InputEvent::Write(bytes) = ev {
                send_pty_bytes(st, &sid, bytes.clone());
            }
        }
    }
    request_focus(st);
    st.terminal_mgr.dirty = true;
    tick(ui, st);
}

/// Raw binding for `slint_term::install_window_input_with_host`: only the focused
/// visible terminal pane when workspace input is allowed (not search input, modal
/// dialog or settings). Returns `None` for an empty focused pane or graphics.
pub fn active_binding(st: &Inner) -> Option<Rc<RefCell<TerminalBinding>>> {
    if st.page != 1 || modal_open(st) || search_open_in_slot(st, st.active_pane_slot()) {
        return None;
    }
    let slot = st.active_pane_slot();
    let idx = session_index_for_slot(st, slot)?;
    let session = &st.sessions[idx];
    if session.graphics() || session.phase != Phase::Ready {
        return None;
    }
    let term = session.terminal.as_ref()?;
    term.borrow().active_binding()
}

/// Ask the Slint UI to focus the focused pane's terminal OR graphics surface on the
/// next present (and mark Rust-side focus so the winit keyboard bridge routes keys).
pub fn request_focus(st: &mut Inner) {
    st.terminal_mgr.terminal_focus = true;
    let slot = st.active_pane_slot();
    st.terminal_mgr.focus_request_pending[slot] = true;
    st.terminal_mgr.dirty = true;
    crate::graphics::request_focus(st);
}

/// Remove terminal/graphics focus (e.g. opening a modal or the search input).
pub fn clear_focus(st: &mut Inner) {
    st.terminal_mgr.terminal_focus = false;
    st.terminal_mgr.focus_request_pending = [false, false, false, false];
    st.terminal_mgr.dirty = true;
    crate::graphics::clear_focus(st);
}

/// Called when the active tab or focused pane changes: close old search overlays,
/// release stale focus markers and force both pane projections to refresh.
pub fn on_active_pane_switched(st: &mut Inner) {
    let active_id = st.active_pane_index().map(|idx| st.sessions[idx].id);
    let ids: Vec<i32> = st.terminal_mgr.searches.keys().copied().collect();
    for id in ids {
        if Some(id) != active_id {
            if let Some(term) = term_by_tab(st, id) {
                term.borrow_mut().clear_search();
            }
            if let Some(state) = st.terminal_mgr.searches.get_mut(&id) {
                state.open = false;
                state.result.clear();
            }
        }
    }
    if let Some(old) = st.terminal_mgr.focused_session {
        if Some(old) != active_id {
            if let Some(term) = term_by_tab(st, old) {
                if term.borrow().is_view_attached() {
                    term.borrow_mut().focus(false);
                }
            }
            st.terminal_mgr.focused_session = None;
        }
    }
    st.terminal_mgr.terminal_focus = false;
    st.terminal_mgr.fit_stamps = [None, None, None, None];
    st.terminal_mgr.dirty = true;
}

fn sync_bindings(ui: &AppWindow, st: &mut Inner) {
    let scale = ui.window().scale_factor();
    if (st.terminal_mgr.scale - scale).abs() > 0.0001 {
        st.terminal_mgr.scale = scale;
        st.terminal_mgr.fit_stamps = [None, None, None, None];
        st.terminal_mgr.dirty = true;
    }

    let panes = if st.page == 1 {
        visible_slot_indices(st)
    } else {
        [None, None, None, None]
    };
    let mut visible_ids: Vec<i32> = Vec::new();
    for idx in panes.into_iter().flatten() {
        let session = &st.sessions[idx];
        if session.phase == Phase::Ready && !session.graphics() && session.terminal.is_some() {
            visible_ids.push(session.id);
        }
    }
    let active_slot = st.active_pane_slot();
    let active_sid = panes
        .get(active_slot)
        .copied()
        .flatten()
        .filter(|&idx| {
            let s = &st.sessions[idx];
            st.page == 1 && s.phase == Phase::Ready && !s.graphics() && s.terminal.is_some()
        })
        .map(|idx| st.sessions[idx].id);
    let active_search = active_sid
        .and_then(|id| st.terminal_mgr.searches.get(&id))
        .is_some_and(|s| s.open);
    let want_focus = if active_sid.is_some()
        && !modal_open(st)
        && !active_search
        && st.terminal_mgr.terminal_focus
    {
        active_sid
    } else {
        None
    };

    let mut dirty = false;
    let mut layout_changed = false;
    let mut detached_ids: Vec<i32> = Vec::new();
    for session in &mut st.sessions {
        let Some(term) = &session.terminal else {
            continue;
        };
        if session.detached_window.is_some() {
            // Detached windows own attach/fit/focus of their transferred session.
            continue;
        }
        let should_attach = visible_ids.contains(&session.id);
        let attached = term.borrow().is_view_attached();
        if should_attach && !attached {
            term.borrow_mut().attach();
            dirty = true;
            layout_changed = true;
        } else if !should_attach && attached {
            term.borrow_mut().detach();
            dirty = true;
            layout_changed = true;
            detached_ids.push(session.id);
        }
    }
    for id in detached_ids {
        st.terminal_mgr.last_preedit.remove(&id);
        st.terminal_mgr.last_pty_size.remove(&id);
    }
    if layout_changed {
        st.terminal_mgr.fit_stamps = [None, None, None, None];
    }
    if st.terminal_mgr.focused_session != want_focus {
        if let Some(old) = st.terminal_mgr.focused_session {
            if let Some(term) = term_by_tab(st, old) {
                if term.borrow().is_view_attached() {
                    term.borrow_mut().focus(false);
                }
            }
        }
        if let Some(new) = want_focus {
            if let Some(term) = term_by_tab(st, new) {
                if term.borrow().is_view_attached() {
                    term.borrow_mut().focus(true);
                }
            }
        }
        st.terminal_mgr.focused_session = want_focus;
        dirty = true;
    }
    if dirty {
        st.terminal_mgr.dirty = true;
    }
}

fn fit_panes(st: &mut Inner) {
    let panes = if st.page == 1 {
        visible_slot_indices(st)
    } else {
        [None, None, None, None]
    };
    let settings = current_settings(st);
    let scale = st.terminal_mgr.scale;
    for slot in 0..4 {
        let Some(idx) = panes[slot] else {
            continue;
        };
        let Some(term) = st.sessions[idx].terminal.clone() else {
            continue;
        };
        if !term.borrow().is_view_attached() {
            continue;
        }
        let Some(geometry) = st.terminal_mgr.geometries[slot] else {
            continue;
        };
        let session_id = st.sessions[idx].id;
        let stamp = FitStamp {
            session_id,
            width: geometry.width,
            height: geometry.height,
            scale,
            font_size: settings.term_font_size,
            font_family: effective_term_font(&settings).to_string(),
            line_height: settings.term_line_height,
        };
        if st.terminal_mgr.fit_stamps[slot].as_ref() == Some(&stamp) {
            continue;
        }
        let outcome = term
            .borrow_mut()
            .fit(geometry.width, geometry.height, scale);
        st.terminal_mgr.fit_stamps[slot] = Some(stamp);
        if outcome.resized || outcome.dpi_changed {
            st.terminal_mgr.dirty = true;
        }
    }
}

fn send_pty_bytes(st: &Inner, sid: &str, bytes: Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    let Ok(id) = sid.parse::<u64>() else {
        return;
    };
    let command = Command::WritePty {
        session_id: SessionId(id),
        data: bytes.clone(),
    };
    if st
        .backend
        .service()
        .event_bus()
        .try_send_command(command)
        .is_none()
    {
        // Command queue full: fall back to the async service entry point. Ordering is
        // preserved for normal operation by the synchronous try_send path above.
        let service = st.backend.service().clone();
        let sid = sid.to_owned();
        st.backend.handle().spawn(async move {
            let _ = service.terminal_input_bytes(&sid, &bytes).await;
        });
    }
}

fn send_resize_for_session(st: &mut Inner, session_id: i32, sid: &str, cols: u16, rows: u16) {
    if st.terminal_mgr.last_pty_size.get(&session_id) == Some(&(cols, rows)) {
        return;
    }
    st.terminal_mgr
        .last_pty_size
        .insert(session_id, (cols, rows));
    *st.terminal_mgr.resize_sent.entry(session_id).or_insert(0) += 1;
    st.backend.service().resize_terminal(sid, cols, rows);
}

fn dispatch_input_events(st: &mut Inner, events: &[InputEvent]) -> usize {
    let Some(idx) = st.active_pane_index() else {
        return 0;
    };
    let Some(sid) = st.sessions[idx].service_sid.clone() else {
        return 0;
    };
    let session_id = st.sessions[idx].id;
    let slot = st.active_pane_slot();
    let mut handled = 0usize;
    for event in events {
        match event {
            InputEvent::Write(bytes) => {
                if !bytes.is_empty() {
                    send_pty_bytes(st, &sid, bytes.clone());
                    handled += 1;
                }
            }
            InputEvent::Resize { cols, rows } => {
                send_resize_for_session(st, session_id, &sid, *cols, *rows);
                handled += 1;
            }
            InputEvent::Zoom(_) => {
                st.terminal_mgr.fit_stamps = [None, None, None, None];
                st.terminal_mgr.dirty = true;
                handled += 1;
            }
            InputEvent::Error(error) => {
                eprintln!("[terminal] {error}");
            }
            InputEvent::Shortcut(Shortcut::HistorySearch) => {
                open_search_internal(st, slot);
                handled += 1;
            }
            InputEvent::Shortcut(_) | InputEvent::ContextMenu { .. } => {}
        }
    }
    handled
}

fn drain_all_events(st: &mut Inner) -> bool {
    let mut any = false;
    for _ in 0..4 {
        let mut produced = false;
        let indices: Vec<usize> = (0..st.sessions.len())
            .filter(|&i| st.sessions[i].terminal.is_some())
            .collect();
        for idx in indices {
            let Some(sid) = st.sessions[idx].service_sid.clone() else {
                continue;
            };
            let Some(term) = st.sessions[idx].terminal.clone() else {
                continue;
            };
            let session_id = st.sessions[idx].id;
            let events = {
                let mut borrowed = term.borrow_mut();
                borrowed.take_events()
            };
            if events.is_empty() {
                continue;
            }
            produced = true;
            any = true;
            let is_focused_pane = st.active_pane_index() == Some(idx);
            let focused_slot = st.active_pane_slot();
            for event in events {
                match event {
                    HostEvent::Write(bytes) => send_pty_bytes(st, &sid, bytes),
                    HostEvent::Resize { cols, rows } => {
                        send_resize_for_session(st, session_id, &sid, cols, rows);
                    }
                    HostEvent::Shortcut(Shortcut::HistorySearch) if is_focused_pane => {
                        open_search_internal(st, focused_slot);
                    }
                    HostEvent::Zoom(_) => {
                        st.terminal_mgr.fit_stamps = [None, None, None, None];
                        st.terminal_mgr.dirty = true;
                    }
                    HostEvent::Shortcut(Shortcut::Larger | Shortcut::Smaller) => {
                        st.terminal_mgr.fit_stamps = [None, None, None, None];
                        st.terminal_mgr.dirty = true;
                    }
                    HostEvent::Error(error) => eprintln!("[terminal] {error}"),
                    HostEvent::ContextMenu { x, y } if is_focused_pane => {
                        st.pending_term_ctx_menu = Some((x, y));
                    }
                    HostEvent::ClipboardWrite(text) => {
                        let _ = jsh_clipboard::write_text(&text);
                    }
                    HostEvent::Osc { code, payload } if code == 133 || code == 633 => {
                        let c = payload.split(';').next().unwrap_or("");
                        let waiting = if c == "B" {
                            Some(true)
                        } else if c == "A" || c == "C" || c == "D" {
                            Some(false)
                        } else {
                            None
                        };
                        if let Some(w) = waiting {
                            if st.sessions[idx].waiting_input != w {
                                st.sessions[idx].waiting_input = w;
                                st.tabs_dirty = true;
                                st.terminal_mgr.dirty = true;
                            }
                        }
                    }
                    HostEvent::Bell
                    | HostEvent::Title(_)
                    | HostEvent::Osc { .. }
                    | HostEvent::Directory(_)
                    | HostEvent::Command(_)
                    | HostEvent::HistoryTruncated
                    | HostEvent::ContextMenu { .. }
                    | HostEvent::Shortcut(_) => {}
                }
            }
        }
        if !produced {
            break;
        }
    }
    any
}

fn set_pane_terminal_props(
    ui: &AppWindow,
    slot: usize,
    term: Option<&Rc<RefCell<TerminalSession>>>,
    session_id: Option<i32>,
    searches: &HashMap<i32, PaneSearchState>,
) {
    let mut ready = false;
    let mut highlights: Vec<SearchHighlight> = Vec::new();
    if let Some(term) = term {
        let borrowed = term.borrow();
        if borrowed.is_view_attached() {
            ready = true;
            let snap = borrowed.snapshot();
            highlights = borrowed
                .search_highlights()
                .into_iter()
                .map(|h| SearchHighlight {
                    row: h.row as i32,
                    col: h.col as i32,
                    len: h.width as i32,
                    active: h.active,
                })
                .collect();
            match slot {
                0 => {
                    ui.set_term_ready(true);
                    ui.set_term_rows(snap.rows);
                    ui.set_term_cell_width(snap.cell_width);
                    ui.set_term_cell_height(snap.cell_height);
                    ui.set_term_history_lines(snap.history_lines as i32);
                    ui.set_term_history_offset(snap.history_offset as i32);
                    ui.set_term_preedit(snap.preedit.as_str().into());
                    ui.set_term_cursor_col(snap.cursor_col);
                    ui.set_term_cursor_row(snap.cursor_row);
                }
                1 => {
                    ui.set_term2_ready(true);
                    ui.set_term2_rows(snap.rows);
                    ui.set_term2_cell_width(snap.cell_width);
                    ui.set_term2_cell_height(snap.cell_height);
                    ui.set_term2_history_lines(snap.history_lines as i32);
                    ui.set_term2_history_offset(snap.history_offset as i32);
                    ui.set_term2_preedit(snap.preedit.as_str().into());
                    ui.set_term2_cursor_col(snap.cursor_col);
                    ui.set_term2_cursor_row(snap.cursor_row);
                }
                2 => {
                    ui.set_term3_ready(true);
                    ui.set_term3_rows(snap.rows);
                    ui.set_term3_cell_width(snap.cell_width);
                    ui.set_term3_cell_height(snap.cell_height);
                    ui.set_term3_history_lines(snap.history_lines as i32);
                    ui.set_term3_history_offset(snap.history_offset as i32);
                    ui.set_term3_preedit(snap.preedit.as_str().into());
                    ui.set_term3_cursor_col(snap.cursor_col);
                    ui.set_term3_cursor_row(snap.cursor_row);
                }
                _ => {
                    ui.set_term4_ready(true);
                    ui.set_term4_rows(snap.rows);
                    ui.set_term4_cell_width(snap.cell_width);
                    ui.set_term4_cell_height(snap.cell_height);
                    ui.set_term4_history_lines(snap.history_lines as i32);
                    ui.set_term4_history_offset(snap.history_offset as i32);
                    ui.set_term4_preedit(snap.preedit.as_str().into());
                    ui.set_term4_cursor_col(snap.cursor_col);
                    ui.set_term4_cursor_row(snap.cursor_row);
                }
            }
        }
    }
    if !ready {
        let empty_rows: ModelRc<slint::Image> = ModelRc::new(VecModel::from(Vec::new()));
        match slot {
            0 => {
                ui.set_term_ready(false);
                ui.set_term_rows(empty_rows);
                ui.set_term_preedit("".into());
            }
            1 => {
                ui.set_term2_ready(false);
                ui.set_term2_rows(empty_rows);
                ui.set_term2_preedit("".into());
            }
            2 => {
                ui.set_term3_ready(false);
                ui.set_term3_rows(empty_rows);
                ui.set_term3_preedit("".into());
            }
            _ => {
                ui.set_term4_ready(false);
                ui.set_term4_rows(empty_rows);
                ui.set_term4_preedit("".into());
            }
        }
    }
    let search = session_id
        .and_then(|id| searches.get(&id))
        .cloned()
        .unwrap_or_default();
    let hl_model = ModelRc::new(VecModel::from(highlights));
    match slot {
        0 => {
            ui.set_term_search_highlights(hl_model);
            ui.set_term_search_open(search.open && ready);
            ui.set_term_search_text(search.text.into());
            ui.set_term_search_result(search.result.into());
            ui.set_term_search_focus_request(search.focus);
        }
        1 => {
            ui.set_term2_search_highlights(hl_model);
            ui.set_term2_search_open(search.open && ready);
            ui.set_term2_search_text(search.text.into());
            ui.set_term2_search_result(search.result.into());
            ui.set_term2_search_focus_request(search.focus);
        }
        2 => {
            ui.set_term3_search_highlights(hl_model);
            ui.set_term3_search_open(search.open && ready);
            ui.set_term3_search_text(search.text.into());
            ui.set_term3_search_result(search.result.into());
            ui.set_term3_search_focus_request(search.focus);
        }
        _ => {
            ui.set_term4_search_highlights(hl_model);
            ui.set_term4_search_open(search.open && ready);
            ui.set_term4_search_text(search.text.into());
            ui.set_term4_search_result(search.result.into());
            ui.set_term4_search_focus_request(search.focus);
        }
    }
}

fn set_terminal_props(ui: &AppWindow, st: &mut Inner) {
    let panes = visible_slot_indices(st);
    for (slot, idx) in panes.into_iter().enumerate() {
        let session_id = idx.map(|i| st.sessions[i].id);
        let term = idx.and_then(|i| st.sessions[i].terminal.clone());
        set_pane_terminal_props(
            ui,
            slot,
            term.as_ref(),
            session_id,
            &st.terminal_mgr.searches,
        );
    }
    for slot in 0..4 {
        if st.terminal_mgr.focus_request_pending[slot] && st.active_pane_slot() == slot {
            st.terminal_mgr.focus_request_pending[slot] = false;
            st.terminal_mgr.focus_request_seq[slot] =
                st.terminal_mgr.focus_request_seq[slot].wrapping_add(1);
        }
    }
    ui.set_term_focus_request(st.terminal_mgr.focus_request_seq[0]);
    ui.set_term2_focus_request(st.terminal_mgr.focus_request_seq[1]);
    ui.set_term3_focus_request(st.terminal_mgr.focus_request_seq[2]);
    ui.set_term4_focus_request(st.terminal_mgr.focus_request_seq[3]);
}

/// One UI-thread tick: sync visible pane bindings/DPI/layout, fit each visible pane
/// independently, drain terminal events, refresh all attached panes at most once and
/// present changed props. Called by the 20 ms UI pump and by layout/input callbacks.
pub fn tick(ui: &AppWindow, st: &mut Inner) {
    sync_bindings(ui, st);
    fit_panes(st);
    if drain_all_events(st) {
        st.terminal_mgr.dirty = true;
    }
    // 终端右键：宿主事件只报相对坐标，交由 app 侧打开通用 ContextMenu。
    if let Some((ctx_x, ctx_y)) = st.pending_term_ctx_menu.take() {
        crate::app::open_terminal_ctx_menu(ui, st, ctx_x, ctx_y);
    }

    let panes = visible_slot_indices(st);
    let active_slot = st.active_pane_slot();
    for (slot, idx) in panes
        .iter()
        .enumerate()
        .filter_map(|(slot, idx)| idx.map(|i| (slot, i)))
    {
        let session_id = st.sessions[idx].id;
        let Some(term) = st.sessions[idx].terminal.clone() else {
            continue;
        };
        if slot == active_slot {
            let label = term
                .borrow()
                .selected_text()
                .map(|t| {
                    let lines = t.lines().filter(|l| !l.is_empty()).count().max(1);
                    format!("已选 {lines} 行 · {} 字符", t.chars().count())
                })
                .unwrap_or_default();
            if ui.get_term_selection_label() != label.as_str() {
                ui.set_term_selection_label(label.into());
            }
        }
        let attached = term.borrow().is_view_attached();
        if attached {
            let (changed_rows, preedit) = {
                let mut borrowed = term.borrow_mut();
                let changed = borrowed.refresh();
                (changed, borrowed.preedit())
            };
            let prev = st
                .terminal_mgr
                .last_preedit
                .get(&session_id)
                .cloned()
                .unwrap_or_default();
            if preedit != prev {
                st.terminal_mgr.last_preedit.insert(session_id, preedit);
                st.terminal_mgr.dirty = true;
            }
            if changed_rows > 0 {
                st.terminal_mgr.dirty = true;
            }
        }
    }

    let had_dirty = st.terminal_mgr.dirty;
    if st.terminal_mgr.dirty {
        set_terminal_props(ui, st);
        st.terminal_mgr.dirty = false;
    }

    if let Some(focus_id) = st.terminal_mgr.focused_session.or_else(|| {
        if st.terminal_mgr.terminal_focus {
            st.active_pane_index().map(|i| st.sessions[i].id)
        } else {
            None
        }
    }) {
        let slot = (0..4).find(|&s| panes[s].map(|i| st.sessions[i].id) == Some(focus_id));
        if let (Some(slot), Some(term)) = (slot, term_by_tab(st, focus_id)) {
            if let Some(geometry) = st.terminal_mgr.geometries[slot] {
                let stamp = (
                    focus_id,
                    (geometry.origin_x * 10.0) as i32,
                    (geometry.origin_y * 10.0) as i32,
                );
                if had_dirty || st.terminal_mgr.last_ime_stamp != Some(stamp) {
                    let borrowed = term.borrow();
                    if borrowed.is_view_attached() {
                        borrowed.position_ime(ui.window(), (geometry.origin_x, geometry.origin_y));
                        st.terminal_mgr.last_ime_stamp = Some(stamp);
                    }
                }
            }
        }
    } else {
        st.terminal_mgr.last_ime_stamp = None;
    }
}

/// Update one visible pane's terminal view geometry (from `TerminalHost.term-geometry`).
pub fn active_pane_origin(st: &Inner) -> Option<(f32, f32)> {
    let slot = st.active_pane_slot();
    st.terminal_mgr
        .geometries
        .get(slot)
        .and_then(|g| g.map(|geo| (geo.origin_x, geo.origin_y)))
}

pub fn on_pane_geometry(
    ui: &AppWindow,
    st: &mut Inner,
    slot: usize,
    width: f32,
    height: f32,
    origin_x: f32,
    origin_y: f32,
) {
    if slot > 3 || !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return;
    }
    let geometry = Geometry {
        width,
        height,
        origin_x,
        origin_y,
    };
    if st.terminal_mgr.geometries[slot].is_some_and(|old| {
        (old.width - geometry.width).abs() < 0.5
            && (old.height - geometry.height).abs() < 0.5
            && (old.origin_x - geometry.origin_x).abs() < 0.5
            && (old.origin_y - geometry.origin_y).abs() < 0.5
    }) {
        return;
    }
    st.terminal_mgr.geometries[slot] = Some(geometry);
    st.terminal_mgr.fit_stamps[slot] = None;
    st.terminal_mgr.dirty = true;
    tick(ui, st);
}

/// Backward-compatible single-pane geometry callback (maps to pane slot 0).
pub fn on_geometry(
    ui: &AppWindow,
    st: &mut Inner,
    width: f32,
    height: f32,
    origin_x: f32,
    origin_y: f32,
) {
    on_pane_geometry(ui, st, 0, width, height, origin_x, origin_y);
}

pub fn on_pane_focus_changed(ui: &AppWindow, st: &mut Inner, slot: usize, focused: bool) {
    if focused {
        st.file_panel_focused = false;
    }
    // Ignore focus-loss notifications from the other pane while switching focus;
    // only the currently active pane slot owns the terminal focus flag.
    if slot != st.active_pane_slot() {
        tick(ui, st);
        return;
    }
    let allowed = st.page == 1
        && !modal_open(st)
        && !st.right_panel_input_focused
        && !search_open_in_slot(st, slot);
    let new_focus = focused && allowed;
    if st.terminal_mgr.terminal_focus != new_focus {
        st.terminal_mgr.terminal_focus = new_focus;
        st.terminal_mgr.dirty = true;
    }
    tick(ui, st);
}

pub fn on_focus_changed(ui: &AppWindow, st: &mut Inner, focused: bool) {
    let slot = st.active_pane_slot();
    on_pane_focus_changed(ui, st, slot, focused);
}

/// 从终端可见行中提取覆盖指定字符列的 http(s):// 链接（自动剥离末尾标点）。
fn extract_url_at_col(line: &str, col: usize) -> Option<String> {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    if chars.is_empty() {
        return None;
    }
    let idx = col.min(chars.len().saturating_sub(1));
    let is_ws = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`');
    if is_ws(chars[idx].1) {
        return None;
    }
    let mut start = idx;
    while start > 0 && !is_ws(chars[start - 1].1) {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < chars.len() && !is_ws(chars[end].1) {
        end += 1;
    }
    let byte_start = chars[start].0;
    let byte_end = if end < chars.len() {
        chars[end].0
    } else {
        line.len()
    };
    let raw = &line[byte_start..byte_end];
    let url_start = raw
        .find("https://")
        .or_else(|| raw.find("http://"))?;
    let trimmed = raw[url_start..].trim_end_matches(|c: char| {
        matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '"')
    });
    if trimmed.len() > "http://".len() {
        Some(trimmed.to_string())
    } else {
        None
    }
}

pub fn on_pointer(ui: &AppWindow, st: &mut Inner, x: f32, y: f32, event: &PointerEvent) {
    st.file_panel_focused = false;
    let slot = st.active_pane_slot();
    if search_open_in_slot(st, slot) {
        close_search_internal(st, slot, false);
    }
    // Clicking the terminal dismisses right-panel input focus even if Slint
    // has not emitted the corresponding focus-changed(false) yet.
    st.right_panel_input_focused = false;
    if st.page == 1 && !modal_open(st) {
        st.terminal_mgr.terminal_focus = true;
        st.terminal_mgr.focus_request_pending[slot] = true;
    }
    let mut opened_url: Option<String> = None;
    let mut auto_copied = false;
    if let Some(term) = terminal_for_slot(st, slot) {
        term.borrow_mut().on_pointer(x, y, event);
        if event.kind == slint::language::PointerEventKind::Up
            && event.button == slint::language::PointerEventButton::Left
        {
            if event.modifiers.control || event.modifiers.meta {
                if let Some(geom) = st.terminal_mgr.geometries[slot] {
                    let (cols, rows) = term.borrow().size();
                    if cols > 0 && rows > 0 && geom.width > 1.0 && geom.height > 1.0 {
                        let col = ((x / (geom.width / cols as f32)).floor().max(0.0) as usize)
                            .min(cols.saturating_sub(1) as usize);
                        let row = ((y / (geom.height / rows as f32)).floor().max(0.0) as usize)
                            .min(rows.saturating_sub(1) as usize);
                        let lines = term.borrow().visible_lines();
                        if let Some(line) = lines.get(row) {
                            if let Some(url) = extract_url_at_col(line, col) {
                                opened_url = Some(url);
                            }
                        }
                    }
                }
            } else if st.terminal_mgr.copy_on_select {
                if let Some(text) = term.borrow_mut().copy_selection() {
                    if !text.is_empty() {
                        let _ = st.terminal_mgr.clipboard.write(text);
                        auto_copied = true;
                    }
                }
            }
        }
    }
    if let Some(url) = opened_url {
        let _ = crate::updater::open_external_url(&url);
    }
    let _ = auto_copied;
    st.terminal_mgr.dirty = true;
    tick(ui, st);
}

pub fn on_motion_in_slot(ui: &AppWindow, st: &mut Inner, slot: usize, x: f32, y: f32) {
    if let Some(term) = terminal_for_slot(st, slot) {
        let attached = term.borrow().is_view_attached();
        if attached {
            term.borrow_mut().motion(x, y);
            if slot == st.active_pane_slot() {
                st.terminal_mgr.dirty = true;
            }
        }
    }
    tick(ui, st);
}

pub fn on_motion(ui: &AppWindow, st: &mut Inner, x: f32, y: f32) {
    let slot = st.active_pane_slot();
    on_motion_in_slot(ui, st, slot, x, y);
}

pub fn on_wheel_in_slot(
    ui: &AppWindow,
    st: &mut Inner,
    slot: usize,
    x: f32,
    y: f32,
    delta_y: f32,
    modifiers: &slint::language::KeyboardModifiers,
) {
    if let Some(term) = terminal_for_slot(st, slot) {
        let attached = term.borrow().is_view_attached();
        if attached {
            term.borrow_mut().on_wheel(x, y, delta_y, modifiers);
            if slot == st.active_pane_slot() {
                st.terminal_mgr.dirty = true;
            }
        }
    }
    tick(ui, st);
}

pub fn on_wheel(
    ui: &AppWindow,
    st: &mut Inner,
    x: f32,
    y: f32,
    delta_y: f32,
    modifiers: &slint::language::KeyboardModifiers,
) {
    let slot = st.active_pane_slot();
    on_wheel_in_slot(ui, st, slot, x, y, delta_y, modifiers);
}

pub fn on_scroll_to_in_slot(ui: &AppWindow, st: &mut Inner, slot: usize, fraction: f32) {
    if let Some(term) = terminal_for_slot(st, slot) {
        let attached = term.borrow().is_view_attached();
        if attached {
            term.borrow_mut().scroll_to(fraction);
            if slot == st.active_pane_slot() {
                st.terminal_mgr.dirty = true;
            }
        }
    }
    tick(ui, st);
}

pub fn on_scroll_to(ui: &AppWindow, st: &mut Inner, fraction: f32) {
    let slot = st.active_pane_slot();
    on_scroll_to_in_slot(ui, st, slot, fraction);
}

fn update_search_result_for_slot(st: &mut Inner, slot: usize) {
    let Some(idx) = session_index_for_slot(st, slot) else {
        return;
    };
    let session_id = st.sessions[idx].id;
    let Some(term) = st.sessions[idx].terminal.clone() else {
        return;
    };
    let text = {
        let borrowed = term.borrow();
        let total = borrowed.search_match_count();
        if total == 0 {
            "无匹配".to_owned()
        } else if let Some(index) = borrowed.active_match_index() {
            let archive = borrowed
                .active_match()
                .is_some_and(|matched| matched.in_archive);
            if archive {
                format!("{}/{} 归档", index + 1, total)
            } else {
                format!("{}/{}", index + 1, total)
            }
        } else {
            format!("0/{total}")
        }
    };
    let state = st.terminal_mgr.searches.entry(session_id).or_default();
    state.result = text;
}

fn open_search_internal(st: &mut Inner, slot: usize) {
    if st.page != 1 {
        return;
    }
    let Some(idx) = session_index_for_slot(st, slot) else {
        return;
    };
    if st.sessions[idx].phase != Phase::Ready || st.sessions[idx].terminal.is_none() {
        return;
    }
    let session_id = st.sessions[idx].id;
    let Some(term) = st.sessions[idx].terminal.clone() else {
        return;
    };
    let (query, focus) = {
        let state = st.terminal_mgr.searches.entry(session_id).or_default();
        state.open = true;
        state.focus = state.focus.wrapping_add(1);
        (state.text.clone(), state.focus)
    };
    let _ = focus;
    st.terminal_mgr.terminal_focus = false;
    st.terminal_mgr.focus_request_pending[slot] = false;
    st.terminal_mgr.dirty = true;
    {
        let mut borrowed = term.borrow_mut();
        if query.is_empty() {
            borrowed.clear_search();
        } else {
            let _ = borrowed.search(&query, SearchOptions::default());
        }
    }
    update_search_result_for_slot(st, slot);
}

fn close_search_internal(st: &mut Inner, slot: usize, refocus: bool) {
    if let Some(idx) = session_index_for_slot(st, slot) {
        let session_id = st.sessions[idx].id;
        if let Some(state) = st.terminal_mgr.searches.get_mut(&session_id) {
            state.open = false;
            state.result.clear();
        }
        if let Some(term) = term_by_tab(st, session_id) {
            term.borrow_mut().clear_search();
        }
    }
    st.terminal_mgr.dirty = true;
    if refocus {
        request_focus(st);
    }
}

pub fn open_search_in_slot(ui: &AppWindow, st: &mut Inner, slot: usize) {
    open_search_internal(st, slot);
    tick(ui, st);
}

pub fn open_search(ui: &AppWindow, st: &mut Inner) {
    let slot = st.active_pane_slot();
    open_search_in_slot(ui, st, slot);
}

pub fn close_search_in_slot(ui: &AppWindow, st: &mut Inner, slot: usize) {
    let refocus = slot == st.active_pane_slot();
    close_search_internal(st, slot, refocus);
    tick(ui, st);
}

pub fn close_search(ui: &AppWindow, st: &mut Inner) {
    let slot = st.active_pane_slot();
    close_search_in_slot(ui, st, slot);
}

pub fn search_changed_in_slot(ui: &AppWindow, st: &mut Inner, slot: usize, text: String) {
    let Some(idx) = session_index_for_slot(st, slot) else {
        return;
    };
    let session_id = st.sessions[idx].id;
    let Some(term) = st.sessions[idx].terminal.clone() else {
        return;
    };
    {
        let state = st.terminal_mgr.searches.entry(session_id).or_default();
        state.text = text.clone();
        state.open = true;
    }
    st.terminal_mgr.terminal_focus = false;
    {
        let mut borrowed = term.borrow_mut();
        if text.is_empty() {
            borrowed.clear_search();
        } else {
            let _ = borrowed.search(&text, SearchOptions::default());
        }
    }
    update_search_result_for_slot(st, slot);
    st.terminal_mgr.dirty = true;
    tick(ui, st);
}

pub fn search_changed(ui: &AppWindow, st: &mut Inner, text: String) {
    let slot = st.active_pane_slot();
    search_changed_in_slot(ui, st, slot, text);
}

fn step_search_in_slot(ui: &AppWindow, st: &mut Inner, slot: usize, forward: bool) {
    if let Some(term) = terminal_for_slot(st, slot) {
        let mut borrowed = term.borrow_mut();
        let _ = if forward {
            borrowed.next_match()
        } else {
            borrowed.prev_match()
        };
    }
    update_search_result_for_slot(st, slot);
    st.terminal_mgr.dirty = true;
    tick(ui, st);
}

pub fn search_next_in_slot(ui: &AppWindow, st: &mut Inner, slot: usize) {
    step_search_in_slot(ui, st, slot, true);
}

pub fn search_prev_in_slot(ui: &AppWindow, st: &mut Inner, slot: usize) {
    step_search_in_slot(ui, st, slot, false);
}

pub fn search_next(ui: &AppWindow, st: &mut Inner) {
    let slot = st.active_pane_slot();
    search_next_in_slot(ui, st, slot);
}

pub fn search_prev(ui: &AppWindow, st: &mut Inner) {
    let slot = st.active_pane_slot();
    search_prev_in_slot(ui, st, slot);
}

/// Handle host-level shortcuts before Slint/terminal encoding (Ctrl+F, Ctrl+0, Esc).
pub fn handle_host_input(
    ui: &AppWindow,
    st: &mut Inner,
    event: &jsh_terminal_view::HostInputEvent,
) -> bool {
    let jsh_terminal_view::HostInputEvent::Key {
        key,
        modifiers,
        meta,
        composing,
        ..
    } = event
    else {
        return false;
    };
    if *composing {
        return false;
    }
    if crate::app::handle_global_host_key(ui, st, key, modifiers, *meta) {
        return true;
    }
    if st.picker_open {
        match key {
            Key::Escape => {
                crate::app::close_connection_picker(ui, st, true);
                return true;
            }
            Key::Up => {
                crate::app::move_picker_selection(ui, st, -1);
                return true;
            }
            Key::Down => {
                crate::app::move_picker_selection(ui, st, 1);
                return true;
            }
            Key::Enter => {
                let sel = st.picker_selected as i32;
                crate::app::connect_picker_at(ui, st, sel);
                return true;
            }
            _ => return false,
        }
    }
    if st.command_open {
        match key {
            Key::Escape => {
                crate::app::close_command_palette(ui, st, true);
                return true;
            }
            Key::Up => {
                crate::app::move_command_selection(ui, st, -1);
                return true;
            }
            Key::Down => {
                crate::app::move_command_selection(ui, st, 1);
                return true;
            }
            Key::Enter => {
                crate::app::execute_selected_command(ui, st);
                return true;
            }
            _ => return false,
        }
    }
    // Graphics sessions (RDP/VNC) own every remaining key: Ctrl+0 等必须发给远端。
    if st.page == 1
        && st
            .active_index()
            .is_some_and(|idx| st.sessions[idx].graphics())
    {
        return false;
    }
    let slot = st.active_pane_slot();
    if let Key::Text(text) = key {
        let lower = text.to_ascii_lowercase();
        if modifiers.ctrl
            && !modifiers.alt
            && !modifiers.shift
            && lower == "0"
            && st.page == 1
            && !modal_open(st)
        {
            if let Some(term) = active_terminal(st) {
                term.borrow_mut().reset_zoom();
                st.terminal_mgr.fit_stamps = [None, None, None, None];
                st.terminal_mgr.dirty = true;
                tick(ui, st);
                return true;
            }
        }
    }
    if matches!(key, Key::Escape) && search_open_in_slot(st, slot) {
        close_search(ui, st);
        return true;
    }
    false
}

/// 把移入/合并进来的会话剪贴板桥重新指向本窗口的管理器。
pub fn adopt_session_clipboard(st: &Inner, term: &Rc<RefCell<TerminalSession>>) {
    term.borrow_mut()
        .set_clipboard(st.terminal_mgr.clipboard.clone());
}

/// Called when a leaf is removed from the active tab's pane tree: drop stale
/// slot geometry/fit caches so the remaining leaves refit to their new slots.
pub fn on_leaf_removed(st: &mut Inner, _leaf_id: i32) {
    st.terminal_mgr.geometries = [None, None, None, None];
    st.terminal_mgr.fit_stamps = [None, None, None, None];
    st.terminal_mgr.dirty = true;
}

/// Reconnect created a fresh PTY for the same SID: force a resize/fit on the next
/// tick so the new PTY receives the current view dimensions.
pub fn reset_session_pty_state(st: &mut Inner, tab_id: i32) {
    st.terminal_mgr.last_pty_size.remove(&tab_id);
    st.terminal_mgr.fit_stamps = [None, None, None, None];
    st.terminal_mgr.dirty = true;
}

/// Remove per-session terminal manager caches when a real session is closed.
pub fn on_session_removed(st: &mut Inner, session_id: i32) {
    st.terminal_mgr.searches.remove(&session_id);
    st.terminal_mgr.last_preedit.remove(&session_id);
    st.terminal_mgr.last_pty_size.remove(&session_id);
    if st.terminal_mgr.focused_session == Some(session_id) {
        st.terminal_mgr.focused_session = None;
    }
    st.terminal_mgr.dirty = true;
}

/// Called when a real session tab is closed/removed.
pub fn on_tab_closed(st: &mut Inner, old_tab_id: i32, active_closed: bool) {
    on_session_removed(st, old_tab_id);
    if active_closed {
        st.terminal_mgr.terminal_focus = false;
        st.terminal_mgr.focus_request_pending = [false, false, false, false];
        st.terminal_mgr.fit_stamps = [None, None, None, None];
        st.terminal_mgr.dirty = true;
    }
}

/// Release every terminal binding before backend shutdown.
pub fn shutdown(st: &mut Inner) {
    for session in &mut st.sessions {
        if let Some(term) = session.terminal.take() {
            term.borrow_mut().detach();
        }
    }
    crate::graphics::shutdown(st);
    st.terminal_mgr.searches.clear();
    st.terminal_mgr.last_preedit.clear();
    st.terminal_mgr.last_pty_size.clear();
    st.terminal_mgr.resize_sent.clear();
    st.terminal_mgr.fit_stamps = [None, None, None, None];
    st.terminal_mgr.focused_session = None;
    st.terminal_mgr.terminal_focus = false;
    st.terminal_mgr.focus_request_pending = [false, false, false, false];
    st.terminal_mgr.dirty = true;
}

// ── selftest / diagnostics helpers ────────────────────────────────────────

pub fn debug_info(st: &Inner, tab_id: i32) -> Option<TerminalDebugInfo> {
    let term = term_by_tab(st, tab_id)?;
    let borrowed = term.borrow();
    let (cols, rows) = borrowed.size();
    Some(TerminalDebugInfo {
        attached: borrowed.is_view_attached(),
        visible_text: borrowed.visible_text(),
        history_limit: borrowed.history_limit(),
        history_lines: borrowed.history_lines(),
        upstream_history_lines: borrowed.upstream_history_lines(),
        archived_lines: borrowed.archived_lines(),
        archive_gap: borrowed.history_status().archive_gap,
        font_size: borrowed.font_size(),
        font_family: borrowed.font_family().to_owned(),
        theme_id: borrowed.theme().id.clone(),
        search_count: borrowed.search_match_count(),
        cols,
        rows,
        resize_count: st
            .terminal_mgr
            .resize_sent
            .get(&tab_id)
            .copied()
            .unwrap_or(0),
    })
}

pub fn attached_tabs(st: &Inner) -> Vec<(i32, bool)> {
    st.sessions
        .iter()
        .filter_map(|s| {
            s.terminal
                .as_ref()
                .map(|t| (s.id, t.borrow().is_view_attached()))
        })
        .collect()
}

pub fn terminal_session_count(st: &Inner) -> usize {
    st.sessions.iter().filter(|s| s.terminal.is_some()).count()
}

/// Simulate keyboard text/Enter through the focused pane's real key path and forward
/// `InputEvent::Write` to the backend transport (used by selftest without a window loop).
pub fn test_type_text(ui: &AppWindow, st: &mut Inner, text: &str, enter: bool) -> usize {
    request_focus(st);
    tick(ui, st);
    let Some(term) = active_terminal(st) else {
        return 0;
    };
    let events = {
        let mut borrowed = term.borrow_mut();
        let mut events = Vec::new();
        if !text.is_empty() {
            events.extend(borrowed.type_text(text));
        }
        if enter {
            events.extend(borrowed.handle_key(Key::Enter, Modifiers::default()));
        }
        events
    };
    let handled = dispatch_input_events(st, &events);
    st.terminal_mgr.dirty = true;
    tick(ui, st);
    handled
}

/// Feed synthetic bytes into a terminal session (selftest archive coverage).
pub fn feed_for_test(st: &mut Inner, tab_id: i32, bytes: &[u8]) -> bool {
    let Some(term) = term_by_tab(st, tab_id) else {
        return false;
    };
    term.borrow_mut().feed(bytes);
    st.terminal_mgr.dirty = true;
    true
}

#[cfg(test)]
mod zmodem_tests {
    use super::*;

    #[test]
    fn zmodem_detects_and_dedupes_signals() {
        let mut d = ZmodemDetector::default();
        assert!(d.feed(b"hello\r\n").is_empty());
        assert_eq!(d.feed(b"rz\r\n"), vec!["rz"]);
        assert!(d.feed(b"rz\r\n").is_empty(), "同一信号只提示一次");
        let mut d = ZmodemDetector::default();
        assert!(d.feed(b"sz file.bin\r\n").is_empty());
        assert_eq!(d.feed(b"**B00000000000000\r\n"), vec!["sz"]);
        let mut d = ZmodemDetector::default();
        assert_eq!(d.feed(b"trz\x1e"), vec!["trz"]);
        let mut d = ZmodemDetector::default();
        assert_eq!(d.feed(b"tsz TS"), vec!["tsz"]);
        d.reset();
        assert_eq!(d.feed(b"rz"), vec!["rz"], "reset 后可再次提示");
    }

    #[test]
    fn zmodem_token_requires_word_boundary() {
        let mut d = ZmodemDetector::default();
        assert!(d.feed(b"prize\r\n").is_empty());
        assert_eq!(d.feed(b" \r\n"), Vec::<&str>::new());
    }
}

#[cfg(test)]
mod terminal_settings_tests {
    use super::*;
    use crate::presets::Settings;

    #[test]
    fn apply_terminal_settings_forwards_font_line_height_and_cursor() {
        let mut settings = Settings::default();
        settings.term_font_size = 18;
        settings.term_line_height = 200;
        settings.term_cursor = "bar".into();
        settings.term_scrollback = 5000;
        let mut term = TerminalSession::new(80, 24, 5000);
        apply_terminal_settings(&mut term, &settings);
        assert_eq!(term.font_size(), 18.0);
        assert!((term.line_height() - 2.0).abs() < 0.001);
        assert_eq!(term.cursor_style(), jsh_terminal_view::CursorStyle::Bar);
        assert_eq!(term.history_limit(), 5000);
        {
            let t = term.terminal();
            let t = t.lock().unwrap();
            assert_eq!(
                t.cursor().unwrap().kind,
                jsh_terminal_view::CursorKind::Beam
            );
        }

        settings.term_line_height = 100;
        settings.term_cursor = "underline".into();
        apply_terminal_settings(&mut term, &settings);
        assert!((term.line_height() - 1.0).abs() < 0.001);
        assert_eq!(
            term.cursor_style(),
            jsh_terminal_view::CursorStyle::Underline
        );
        {
            let t = term.terminal();
            let t = t.lock().unwrap();
            assert_eq!(
                t.cursor().unwrap().kind,
                jsh_terminal_view::CursorKind::Underline
            );
        }

        settings.term_cursor = "block".into();
        apply_terminal_settings(&mut term, &settings);
        assert_eq!(term.cursor_style(), jsh_terminal_view::CursorStyle::Block);
    }

    #[test]
    fn extract_url_at_col_finds_and_trims_urls() {
        let line = "  See https://ubuntu.com/workshop, or http://127.0.0.1:8080/api.";
        assert_eq!(
            extract_url_at_col(line, 12).as_deref(),
            Some("https://ubuntu.com/workshop")
        );
        assert_eq!(
            extract_url_at_col(line, 45).as_deref(),
            Some("http://127.0.0.1:8080/api")
        );
        assert_eq!(extract_url_at_col(line, 3), None);
    }
}
