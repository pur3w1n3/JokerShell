//! Stateful terminal session wrapper: core, optional Slint binding, events, search and view data.

use crate::history::{
    find_matches_in_line, predict_plain_scroll, row_text, FeedSegmenter, HistoryStatus,
    SearchMatch, SearchOptions, SearchResults, ViewHighlight, ALACRITTY_CELL_BYTES,
    DEFAULT_HISTORY_LINES, FALLBACK_TOP_LINES, MAX_HISTORY_LINES, MIN_HISTORY_LINES,
    UPSTREAM_HISTORY_CAP,
};
use crate::theme::TerminalTheme;
use crate::{SearchHighlight, TerminalDemoWindow};
use slint::language::{KeyboardModifiers, PointerEvent, PointerEventButton, PointerEventKind};
use slint::{Image, ModelRc, VecModel};
use slint_term::core::{
    Button, CursorKind, HistoryPool, Key, Modifiers, MouseAction, Terminal,
    TerminalEvent as CoreTerminalEvent, TerminalSize,
};
use slint_term::{Action, ClipboardProvider, Shortcut, TerminalBinding};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

pub const DEFAULT_FONT_SIZE: f32 = 13.0;
pub const MIN_FONT_SIZE: f32 = 8.0;
pub const MAX_FONT_SIZE: f32 = 28.0;
/// Product line-height multiplier (matches `Settings.term_line_height / 100`).
pub const DEFAULT_LINE_HEIGHT: f32 = 1.25;
pub const MIN_LINE_HEIGHT: f32 = 1.0;
pub const MAX_LINE_HEIGHT: f32 = 2.0;

/// Product cursor style setting (`block` / `bar` / `underline`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorStyle {
    Block,
    Bar,
    Underline,
}

impl CursorStyle {
    pub fn from_id(id: &str) -> Self {
        match id.trim().to_ascii_lowercase().as_str() {
            "bar" | "beam" | "line" => Self::Bar,
            "underline" => Self::Underline,
            _ => Self::Block,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Bar => "bar",
            Self::Underline => "underline",
        }
    }

    fn kind(self) -> CursorKind {
        match self {
            Self::Block => CursorKind::Block,
            Self::Bar => CursorKind::Beam,
            Self::Underline => CursorKind::Underline,
        }
    }
}

/// Keyboard/pointer actions produced by the view that the host must act on.
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    /// Bytes to write to the PTY/SSH channel.
    Write(Vec<u8>),
    /// Viewport size changed; the host must resize the PTY/SSH channel.
    Resize { cols: u16, rows: u16 },
    /// A terminal shortcut not handled internally (history search, copy, paste, ...).
    Shortcut(Shortcut),
    /// Font size changed by zoom (Ctrl +/- or Ctrl+wheel).
    Zoom(f32),
    /// Right click; host may open its context menu.
    ContextMenu { x: f32, y: f32 },
    /// Clipboard or other action error.
    Error(String),
}

/// Unified event returned by [`TerminalSession::take_events`].
#[derive(Clone, Debug, PartialEq)]
pub enum HostEvent {
    /// Bytes to write to the PTY/SSH channel (keyboard, paste, mouse reports, DSR/DA replies).
    Write(Vec<u8>),
    /// Terminal viewport size changed; resize the PTY/SSH channel.
    Resize {
        cols: u16,
        rows: u16,
    },
    Shortcut(Shortcut),
    Zoom(f32),
    ContextMenu {
        x: f32,
        y: f32,
    },
    Title(String),
    Bell,
    /// OSC 52 remote clipboard write, only if `allow_remote_clipboard(true)` was enabled.
    ClipboardWrite(String),
    Osc {
        code: u16,
        payload: String,
    },
    Directory(String),
    Command(String),
    HistoryTruncated,
    Error(String),
}

impl HostEvent {
    /// Bytes that should be forwarded to the transport, if this event carries any.
    pub fn as_write(&self) -> Option<&[u8]> {
        match self {
            HostEvent::Write(bytes) => Some(bytes.as_slice()),
            _ => None,
        }
    }
}

/// Result of `fit`; `applied` is false for a headless session without a binding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FitOutcome {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: f32,
    pub cell_height: f32,
    pub resized: bool,
    pub dpi_changed: bool,
    pub applied: bool,
}

/// Snapshot for host UIs that define their own Slint Window around `TerminalView`.
#[derive(Clone)]
pub struct ViewSnapshot {
    pub rows: ModelRc<Image>,
    pub cell_width: f32,
    pub cell_height: f32,
    /// Scrollback lines renderable by upstream (used by the scrollbar).
    pub history_lines: usize,
    pub history_offset: usize,
    pub preedit: String,
    pub cursor_col: i32,
    pub cursor_row: i32,
    pub highlights: Vec<ViewHighlight>,
    pub text_color: u32,
    pub focused: bool,
}

/// In-memory clipboard provider for tests and hosts that manage clipboard themselves.
#[derive(Clone, Default)]
pub struct MemoryClipboard {
    text: Rc<RefCell<String>>,
}

impl MemoryClipboard {
    pub fn new(initial: &str) -> Self {
        Self {
            text: Rc::new(RefCell::new(initial.to_owned())),
        }
    }

    pub fn text(&self) -> String {
        self.text.borrow().clone()
    }

    pub fn set(&self, text: &str) {
        self.text.replace(text.to_owned());
    }

    pub fn shared(&self) -> Rc<RefCell<String>> {
        self.text.clone()
    }
}

impl ClipboardProvider for MemoryClipboard {
    fn read(&mut self) -> io::Result<String> {
        Ok(self.text.borrow().clone())
    }

    fn write(&mut self, text: String) -> io::Result<()> {
        self.text.replace(text);
        Ok(())
    }
}

struct SharedClipboard(Rc<RefCell<Box<dyn ClipboardProvider>>>);

impl ClipboardProvider for SharedClipboard {
    fn read(&mut self) -> io::Result<String> {
        self.0.borrow_mut().read()
    }

    fn write(&mut self, text: String) -> io::Result<()> {
        self.0.borrow_mut().write(text)
    }
}

struct SearchState {
    matches: Vec<SearchMatch>,
    index: Option<usize>,
    archive_lines: usize,
    upstream_history: usize,
    screen_rows: usize,
}

/// Wraps `slint_term::core::Terminal` and an optional `TerminalBinding`.
///
/// Only one binding is current for a session at a time. `attach` replaces any existing
/// binding (upstream bumps the view epoch so stale external handles become inert), and
/// `detach` hides the view, clears row images and drops the binding while keeping the
/// terminal core alive.
pub struct TerminalSession {
    terminal: Arc<Mutex<Terminal>>,
    history_limit: usize,
    archive: VecDeque<String>,
    archive_gap: bool,
    lost_segments: usize,
    segmenter: FeedSegmenter,
    binding: Option<Rc<RefCell<TerminalBinding>>>,
    actions: Rc<RefCell<Vec<Action>>>,
    clipboard: Option<Rc<RefCell<Box<dyn ClipboardProvider>>>>,
    theme: TerminalTheme,
    font_family: String,
    font_size: f32,
    line_height: f32,
    cursor_style: CursorStyle,
    cursor_blink: bool,
    scale: f32,
    last_layout: Option<(f32, f32, f32)>,
    presented: bool,
    pool_limit: Option<usize>,
    pool_cols: Option<usize>,
    search: Option<SearchState>,
}

/// Alias matching the view-centric naming used by UI integrations.
pub type TerminalViewState = TerminalSession;

impl TerminalSession {
    /// Create a headless session (no Slint binding until [`Self::attach`]).
    pub fn new(cols: u16, rows: u16, history_limit: usize) -> Self {
        let history_limit = history_limit.clamp(MIN_HISTORY_LINES, MAX_HISTORY_LINES);
        let terminal = Arc::new(Mutex::new(Terminal::new_with_history(
            TerminalSize::new(cols, rows),
            MAX_HISTORY_LINES,
        )));
        let mut session = Self {
            terminal,
            history_limit,
            archive: VecDeque::new(),
            archive_gap: false,
            lost_segments: 0,
            segmenter: FeedSegmenter::new(),
            binding: None,
            actions: Rc::new(RefCell::new(Vec::new())),
            clipboard: None,
            theme: TerminalTheme::joker_dark(),
            font_family: String::new(),
            font_size: DEFAULT_FONT_SIZE,
            line_height: DEFAULT_LINE_HEIGHT,
            cursor_style: CursorStyle::Block,
            cursor_blink: true,
            scale: 1.0,
            last_layout: None,
            presented: false,
            pool_limit: None,
            pool_cols: None,
            search: None,
        };
        session.sync_history_pool();
        session
    }

    /// Create a session with a Slint binding attached.
    pub fn new_with_binding(cols: u16, rows: u16, history_limit: usize) -> Self {
        let mut session = Self::new(cols, rows, history_limit);
        session.attach();
        session
    }

    /// Alias for [`Self::new_with_binding`].
    pub fn with_view(cols: u16, rows: u16, history_limit: usize) -> Self {
        Self::new_with_binding(cols, rows, history_limit)
    }

    /// Shared core handle; useful for advanced host integrations.
    pub fn terminal(&self) -> Arc<Mutex<Terminal>> {
        self.terminal.clone()
    }

    // ---------------------------------------------------------------------
    // Binding / unique view rules
    // ---------------------------------------------------------------------

    /// Attach a new `TerminalBinding`, replacing (detaching) any previous binding.
    /// The old binding's epoch becomes stale: its refresh returns 0 and it loses focus.
    pub fn attach(&mut self) -> bool {
        if let Some(old) = self.binding.take() {
            old.borrow_mut().set_attached(false);
        }
        let actions = Rc::new(RefCell::new(Vec::new()));
        let sink_actions = actions.clone();
        let mut binding = TerminalBinding::attach(self.terminal.clone(), move |action| {
            sink_actions.borrow_mut().push(action);
        });
        binding.shortcuts = product_shortcuts();
        binding.set_theme(self.theme.to_slint_theme());
        binding.set_font(&self.font_family, self.font_size);
        binding.set_line_height_ratio(self.native_line_height_ratio());
        if let Some(clipboard) = &self.clipboard {
            binding.set_clipboard(SharedClipboard(clipboard.clone()));
        }
        let rc = Rc::new(RefCell::new(binding));
        self.actions = actions;
        self.binding = Some(rc);
        self.presented = false;
        if let Some((w, h, scale)) = self.last_layout {
            let _ = self.fit(w, h, scale);
        }
        true
    }

    /// Hide the view, release row images/render caches, and drop the binding.
    /// The terminal core (screen, history, parser state) is retained for a later `attach`.
    pub fn detach(&mut self) -> bool {
        if let Some(binding) = self.binding.take() {
            binding.borrow_mut().set_attached(false);
            self.presented = false;
            self.actions = Rc::new(RefCell::new(Vec::new()));
            true
        } else {
            false
        }
    }

    pub fn is_view_attached(&self) -> bool {
        self.binding.is_some()
    }

    /// The current view binding, suitable for `slint_term::install_window_input`.
    /// Returns `None` when detached/headless.
    pub fn active_binding(&self) -> Option<Rc<RefCell<TerminalBinding>>> {
        self.binding.clone()
    }

    /// Alias for [`Self::active_binding`].
    pub fn binding(&self) -> Option<Rc<RefCell<TerminalBinding>>> {
        self.binding.clone()
    }

    /// Refresh the binding model from the core and return the number of updated rows.
    /// Returns 0 when detached or stale.
    pub fn refresh(&mut self) -> usize {
        let Some(binding) = self.binding.clone() else {
            return 0;
        };
        let mut b = binding.borrow_mut();
        let changed = b.refresh();
        self.presented = true;
        changed
    }

    /// Advance a redraw for the binding; kept as an explicit alias for hosts.
    pub fn redraw(&mut self) -> usize {
        self.refresh()
    }

    // ---------------------------------------------------------------------
    // Feed / history / archive
    // ---------------------------------------------------------------------

    /// Feed raw terminal bytes. slint-term-core is byte-stream incremental (handles split
    /// UTF-8 scalars and partial escape sequences across calls), so bytes are passed through
    /// directly. Above upstream's 10_000-line cap, feed is split into segments so lines
    /// evicted from upstream are mirrored into the host archive.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.invalidate_search();
        if self.history_limit <= UPSTREAM_HISTORY_CAP {
            self.terminal.lock().unwrap().feed(bytes);
            return;
        }
        let cols = self.terminal.lock().unwrap().size().cols() as usize;
        let segments = self.segmenter.split(bytes, cols);
        for segment in segments {
            self.feed_archive_segment(segment.bytes, segment.complex);
        }
    }

    /// Convenience wrapper for feeding text.
    pub fn feed_str(&mut self, text: &str) {
        self.feed(text.as_bytes());
    }

    fn feed_archive_segment(&mut self, bytes: &[u8], complex: bool) {
        let (cols, rows, history, alternate, cursor_col, cursor_row) = {
            let t = self.terminal.lock().unwrap();
            let (cc, cr) = t.screen_cursor();
            (
                t.size().cols() as usize,
                t.size().rows() as usize,
                t.history_lines(),
                t.alternate(),
                cc,
                cr,
            )
        };
        if alternate {
            self.terminal.lock().unwrap().feed(bytes);
            return;
        }
        if !complex {
            if history >= UPSTREAM_HISTORY_CAP {
                let scrolls = predict_plain_scroll(bytes, cols, rows, cursor_col, cursor_row);
                if scrolls > 0 {
                    if scrolls <= rows {
                        let captured = self.read_top_history_lines(scrolls);
                        self.terminal.lock().unwrap().feed(bytes);
                        self.append_archive(captured);
                    } else {
                        self.archive_gap = true;
                        self.lost_segments += 1;
                        self.terminal.lock().unwrap().feed(bytes);
                    }
                    return;
                }
            }
            self.terminal.lock().unwrap().feed(bytes);
            return;
        }

        // Escape-heavy segment (cursor moves, OSC, etc.): conservative snapshot diff near
        // the upstream cap. Input is still split per line by the segmenter, so ordinary
        // output with title/OSC around it is captured reliably.
        let near_cap = history + FALLBACK_TOP_LINES >= UPSTREAM_HISTORY_CAP;
        if !near_cap {
            self.terminal.lock().unwrap().feed(bytes);
            return;
        }
        let old = self.read_top_history_lines(FALLBACK_TOP_LINES);
        self.terminal.lock().unwrap().feed(bytes);
        let now_history = self.terminal.lock().unwrap().history_lines();
        if now_history >= UPSTREAM_HISTORY_CAP && old.len() == FALLBACK_TOP_LINES {
            let new = self.read_top_history_lines(FALLBACK_TOP_LINES);
            if new.len() == FALLBACK_TOP_LINES {
                match detect_shift(&old, &new) {
                    Some(shift) => {
                        if shift > 0 {
                            self.append_archive(old[..shift].to_vec());
                        }
                    }
                    None => {
                        self.archive_gap = true;
                        self.lost_segments += 1;
                    }
                }
            }
        }
    }

    fn append_archive(&mut self, lines: Vec<String>) {
        let capacity = self.history_limit.saturating_sub(UPSTREAM_HISTORY_CAP);
        if capacity == 0 {
            return;
        }
        for line in lines {
            self.archive.push_back(line);
        }
        while self.archive.len() > capacity {
            self.archive.pop_front();
        }
    }

    /// Read the oldest `count` upstream history lines without leaving the display scrolled.
    fn read_top_history_lines(&self, count: usize) -> Vec<String> {
        let mut t = self.terminal.lock().unwrap();
        let history = t.history_lines();
        let n = count.min(history);
        if n == 0 {
            return Vec::new();
        }
        let saved_offset = t.offset();
        let to_top = history as i64 - saved_offset as i64;
        if to_top != 0 {
            t.scroll(to_top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
        }
        let mut lines = Vec::with_capacity(n);
        for y in 0..n {
            lines.push(row_text(&t, y));
        }
        if to_top != 0 {
            let back = saved_offset as i64 - history as i64;
            t.scroll(back.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
        }
        lines
    }

    fn sync_history_pool(&mut self) {
        let cols = self.terminal.lock().unwrap().size().cols() as usize;
        let cols = cols.max(1);
        let budget = self
            .history_limit
            .saturating_mul(cols)
            .saturating_mul(ALACRITTY_CELL_BYTES)
            .max(cols * ALACRITTY_CELL_BYTES * MIN_HISTORY_LINES);
        let mut t = self.terminal.lock().unwrap();
        t.set_history_pool(HistoryPool::new(budget, budget));
        self.pool_limit = Some(self.history_limit);
        self.pool_cols = Some(cols);
    }

    fn relax_history_pool(&mut self) {
        let budget = usize::MAX / 4;
        let mut t = self.terminal.lock().unwrap();
        t.set_history_pool(HistoryPool::new(budget, budget));
        self.pool_limit = None;
        self.pool_cols = None;
    }

    /// Configured scrollback limit (clamped to 100..=100_000).
    pub fn history_limit(&self) -> usize {
        self.history_limit
    }

    /// Change the scrollback limit. Returns the clamped value.
    pub fn set_history_limit(&mut self, limit: usize) -> usize {
        let limit = limit.clamp(MIN_HISTORY_LINES, MAX_HISTORY_LINES);
        if limit == self.history_limit {
            return limit;
        }
        self.history_limit = limit;
        if limit <= UPSTREAM_HISTORY_CAP {
            self.archive.clear();
        } else {
            let capacity = limit - UPSTREAM_HISTORY_CAP;
            while self.archive.len() > capacity {
                self.archive.pop_front();
            }
        }
        self.sync_history_pool();
        self.invalidate_search();
        limit
    }

    /// Effective history lines, including the host archive and capped by `history_limit`.
    pub fn history_lines(&self) -> usize {
        let upstream = self.terminal.lock().unwrap().history_lines();
        self.archive
            .len()
            .saturating_add(upstream)
            .min(self.history_limit)
    }

    /// Raw upstream scrollback lines (what the Slint terminal can scroll/render).
    pub fn upstream_history_lines(&self) -> usize {
        self.terminal.lock().unwrap().history_lines()
    }

    /// Lines currently held in the host-side archive beyond upstream's 10_000 cap.
    pub fn archived_lines(&self) -> usize {
        self.archive.len()
    }

    /// Detailed boundary/truncation status for the history limit and host archive.
    pub fn history_status(&self) -> HistoryStatus {
        let upstream = self.terminal.lock().unwrap().history_lines();
        let archive_capacity = self.history_limit.saturating_sub(UPSTREAM_HISTORY_CAP);
        let total = self
            .archive
            .len()
            .saturating_add(upstream)
            .min(self.history_limit);
        HistoryStatus {
            requested_limit: self.history_limit,
            upstream_capacity: UPSTREAM_HISTORY_CAP,
            upstream_lines: upstream,
            archived_lines: self.archive.len(),
            archive_capacity,
            total_lines: total,
            beyond_upstream: self.history_limit > UPSTREAM_HISTORY_CAP,
            archive_gap: self.archive_gap,
            lost_segments: self.lost_segments,
        }
    }

    /// The text of the currently visible viewport rows (respects scroll offset).
    pub fn visible_text(&self) -> String {
        let t = self.terminal.lock().unwrap();
        let rows = t.size().rows() as usize;
        let mut lines = Vec::with_capacity(rows);
        for y in 0..rows {
            lines.push(row_text(&t, y));
        }
        lines.join("\n").trim_end().to_owned()
    }

    /// Visible viewport rows as individual lines.
    pub fn visible_lines(&self) -> Vec<String> {
        let t = self.terminal.lock().unwrap();
        let rows = t.size().rows() as usize;
        (0..rows).map(|y| row_text(&t, y)).collect()
    }

    /// Current terminal grid size.
    pub fn size(&self) -> (u16, u16) {
        let t = self.terminal.lock().unwrap();
        (t.size().cols(), t.size().rows())
    }

    /// 导出完整终端缓冲文本（含归档历史、回滚缓冲与当前视口，裁掉末尾空行）。
    pub fn export_full_text(&mut self) -> String {
        let (lines, _, _, _) = self.buffer_lines();
        lines.join("\n").trim_end().to_owned()
    }

    /// 重置残留的 DEC/TUI 终端模式（用于 SSH 就地重连：避免在 vim/htop/tmux 中断线后
    /// 重连仍停留在备用屏幕、鼠标捕获、隐藏光标或括号粘贴模式导致界面卡死）。
    pub fn reset_stale_modes(&mut self) {
        const RESET_SEQ: &[u8] =
            b"\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1l\x1b[?25h\x1b[0m";
        self.feed(RESET_SEQ);
    }

    /// Clear screen and scrollback, including the host archive beyond 10_000 lines
    /// (product context-menu "清除").
    pub fn clear(&mut self) {
        self.invalidate_search();
        self.archive.clear();
        self.archive_gap = false;
        self.lost_segments = 0;
        self.terminal.lock().unwrap().clear();
        if let Some(binding) = self.binding.clone() {
            let mut b = binding.borrow_mut();
            let _ = b.refresh();
        }
    }

    // ---------------------------------------------------------------------
    // Events / input
    // ---------------------------------------------------------------------

    /// Drain bytes for the transport plus terminal/UI events.
    ///
    /// Core `TerminalEvent::Write` replies (DSR/DA/OSC queries) and binding `Action::Write`
    /// bytes (keyboard/paste/mouse) are merged. A binding write identical to a core reply
    /// drained in the same call is deduplicated so the same bytes are not sent twice;
    /// repeated user key presses are preserved.
    pub fn take_events(&mut self) -> Vec<HostEvent> {
        let mut out = Vec::new();
        let mut reply_writes: Vec<Vec<u8>> = Vec::new();
        let core_events: Vec<CoreTerminalEvent> = {
            let mut t = self.terminal.lock().unwrap();
            t.drain_events().collect()
        };
        for event in core_events {
            match event {
                CoreTerminalEvent::Write(bytes) => {
                    reply_writes.push(bytes.clone());
                    out.push(HostEvent::Write(bytes));
                }
                CoreTerminalEvent::Title(title) => out.push(HostEvent::Title(title)),
                CoreTerminalEvent::Bell => out.push(HostEvent::Bell),
                CoreTerminalEvent::ClipboardWrite(text) => {
                    out.push(HostEvent::ClipboardWrite(text));
                }
                CoreTerminalEvent::Osc(code, payload) => {
                    out.push(HostEvent::Osc { code, payload });
                }
                CoreTerminalEvent::Directory(path) => out.push(HostEvent::Directory(path)),
                CoreTerminalEvent::Command(cmd) => out.push(HostEvent::Command(cmd)),
                CoreTerminalEvent::HistoryTruncated => out.push(HostEvent::HistoryTruncated),
                CoreTerminalEvent::HighlightUnavailable => {
                    out.push(HostEvent::Error("syntax highlight unavailable".into()));
                }
                CoreTerminalEvent::LocalHistory(_) => {}
            }
        }
        out.extend(self.drain_action_events(&mut reply_writes));
        out
    }

    fn drain_action_events(&mut self, reply_writes: &mut Vec<Vec<u8>>) -> Vec<HostEvent> {
        let mut out = Vec::new();
        for _ in 0..8 {
            let batch = std::mem::take(&mut *self.actions.borrow_mut());
            if batch.is_empty() {
                break;
            }
            for action in batch {
                if let Action::Write(bytes) = &action {
                    if let Some(pos) = reply_writes.iter().position(|reply| reply == bytes) {
                        reply_writes.remove(pos);
                        continue;
                    }
                }
                if let Some(input) = self.handle_action(action) {
                    out.push(input_to_host(input));
                }
            }
        }
        out
    }

    /// Translate one `slint_term::Action` into a host `InputEvent`.
    /// Zoom shortcuts are applied immediately; other shortcuts are passed to the caller.
    pub fn handle_action(&mut self, action: Action) -> Option<InputEvent> {
        match action {
            Action::Write(bytes) => Some(InputEvent::Write(bytes)),
            Action::Resize(size) => Some(InputEvent::Resize {
                cols: size.cols(),
                rows: size.rows(),
            }),
            Action::Shortcut(Shortcut::Larger) => Some(InputEvent::Zoom(self.zoom_in())),
            Action::Shortcut(Shortcut::Smaller) => Some(InputEvent::Zoom(self.zoom_out())),
            Action::Shortcut(shortcut) => Some(InputEvent::Shortcut(shortcut)),
            Action::ContextMenu(x, y) => Some(InputEvent::ContextMenu { x, y }),
            Action::Error(error) => Some(InputEvent::Error(error)),
        }
    }

    /// Feed a key through the active binding and return resulting input events directly.
    /// Without a binding, key bytes are encoded from the core (headless use).
    pub fn handle_key(&mut self, key: Key, modifiers: Modifiers) -> Vec<InputEvent> {
        let Some(binding) = self.binding.clone() else {
            let bytes = self.terminal.lock().unwrap().key(key, modifiers);
            return if bytes.is_empty() {
                Vec::new()
            } else {
                vec![InputEvent::Write(bytes)]
            };
        };
        binding.borrow_mut().key(key, modifiers);
        let mut reply_writes = Vec::new();
        self.drain_action_events(&mut reply_writes)
            .into_iter()
            .filter_map(host_to_input)
            .collect()
    }

    /// Convenience for typing a UTF-8 string through the binding (keyboard text events).
    pub fn type_text(&mut self, text: &str) -> Vec<InputEvent> {
        self.handle_key(Key::Text(text.to_owned()), Modifiers::default())
    }

    // ---------------------------------------------------------------------
    // Clipboard / selection / mouse
    // ---------------------------------------------------------------------

    /// Replace the clipboard provider used by the active binding and future bindings.
    pub fn set_clipboard(&mut self, provider: impl ClipboardProvider + 'static) {
        let shared: Rc<RefCell<Box<dyn ClipboardProvider>>> =
            Rc::new(RefCell::new(Box::new(provider)));
        self.clipboard = Some(shared.clone());
        if let Some(binding) = self.binding.clone() {
            binding.borrow_mut().set_clipboard(SharedClipboard(shared));
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        self.terminal.lock().unwrap().selection()
    }

    pub fn select_all(&mut self) {
        self.terminal.lock().unwrap().select_all();
        if let Some(binding) = self.binding.clone() {
            let _ = binding.borrow_mut().refresh();
        }
    }

    pub fn clear_selection(&mut self) {
        self.terminal.lock().unwrap().clear_selection();
        if let Some(binding) = self.binding.clone() {
            let _ = binding.borrow_mut().refresh();
        }
    }

    /// Copy the current selection to the binding clipboard (if a binding exists) and
    /// return the selected text so a host without system clipboard support can copy it.
    pub fn copy_selection(&mut self) -> Option<String> {
        let text = self.terminal.lock().unwrap().selection()?;
        if let Some(binding) = self.binding.clone() {
            let ok = binding.borrow_mut().copy_text(text.clone());
            if ok {
                self.terminal.lock().unwrap().clear_selection();
                let _ = binding.borrow_mut().refresh();
            }
        }
        Some(text)
    }

    /// Encode a clipboard paste with bracketed-paste mode applied, without changing state.
    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        self.terminal.lock().unwrap().paste(text)
    }

    /// Paste explicit text into the terminal (bracketed paste aware) and return the bytes
    /// to send. This is the hook for host-side multiline paste confirmation.
    pub fn paste_text(&mut self, text: &str) -> Vec<InputEvent> {
        if text.is_empty() {
            return Vec::new();
        }
        let data = {
            let mut t = self.terminal.lock().unwrap();
            t.clear_selection();
            let data = t.paste(text);
            if !data.is_empty() {
                t.scroll_bottom();
            }
            data
        };
        if let Some(binding) = self.binding.clone() {
            let _ = binding.borrow_mut().refresh();
        }
        if data.is_empty() {
            Vec::new()
        } else {
            vec![InputEvent::Write(data)]
        }
    }

    /// Trigger the binding's Paste shortcut (reads the configured clipboard provider).
    pub fn paste_from_clipboard(&mut self) -> Vec<InputEvent> {
        let Some(binding) = self.binding.clone() else {
            return Vec::new();
        };
        binding.borrow_mut().action(Shortcut::Paste);
        let mut reply_writes = Vec::new();
        self.drain_action_events(&mut reply_writes)
            .into_iter()
            .filter_map(host_to_input)
            .collect()
    }

    pub fn pointer(
        &mut self,
        x: f32,
        y: f32,
        action: MouseAction,
        button: Button,
        modifiers: Modifiers,
    ) {
        if let Some(binding) = self.binding.clone() {
            binding
                .borrow_mut()
                .pointer(x, y, action, button, modifiers);
        }
    }

    pub fn motion(&mut self, x: f32, y: f32) {
        if let Some(binding) = self.binding.clone() {
            binding.borrow_mut().motion(x, y);
        }
    }

    pub fn wheel(&mut self, x: f32, y: f32, delta: f32, modifiers: Modifiers) {
        if let Some(binding) = self.binding.clone() {
            binding.borrow_mut().wheel(x, y, delta, modifiers);
        }
    }

    pub fn scroll_to(&mut self, fraction: f32) {
        if let Some(binding) = self.binding.clone() {
            binding.borrow_mut().scroll_to(fraction);
        }
    }

    /// Slint `TerminalView` pointer callback helper.
    pub fn on_pointer(&mut self, x: f32, y: f32, event: &PointerEvent) {
        let modifiers = core_modifiers(&event.modifiers);
        let button = core_button(&event.button);
        match event.kind {
            PointerEventKind::Down => {
                self.pointer(x, y, MouseAction::Press, button, modifiers);
            }
            PointerEventKind::Up => {
                self.pointer(x, y, MouseAction::Release, button, modifiers);
            }
            PointerEventKind::Move => {
                self.motion(x, y);
            }
            _ => {}
        }
    }

    /// Slint `TerminalView` wheel callback helper.
    pub fn on_wheel(&mut self, x: f32, y: f32, delta_y: f32, modifiers: &KeyboardModifiers) {
        self.wheel(x, y, delta_y, core_modifiers(modifiers));
    }

    // ---------------------------------------------------------------------
    // Focus / IME
    // ---------------------------------------------------------------------

    pub fn focus(&mut self, focused: bool) {
        if let Some(binding) = self.binding.clone() {
            binding.borrow_mut().focus(focused);
        }
    }

    /// Alias for [`Self::focus`].
    pub fn set_focused(&mut self, focused: bool) {
        self.focus(focused);
    }

    pub fn window_focus(&mut self, active: bool) {
        if let Some(binding) = self.binding.clone() {
            binding.borrow_mut().window_focus(active);
        }
    }

    pub fn is_focused(&self) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|binding| binding.borrow().is_focused())
    }

    /// Update IME preedit (composition) text; ignored while unfocused.
    pub fn update_preedit(&mut self, text: &str) {
        if let Some(binding) = self.binding.clone() {
            binding.borrow_mut().update_preedit(text);
        }
    }

    /// Commit IME text; produces `Action::Write` bytes through `take_events()`.
    pub fn commit_ime(&mut self, text: &str) {
        if let Some(binding) = self.binding.clone() {
            binding.borrow_mut().commit_ime(text);
        }
    }

    pub fn preedit(&self) -> String {
        self.binding
            .as_ref()
            .map(|binding| binding.borrow().preedit.clone())
            .unwrap_or_default()
    }

    /// Position the OS IME candidate window at the terminal cursor.
    pub fn position_ime(&self, window: &slint::Window, origin: (f32, f32)) {
        if let Some(binding) = &self.binding {
            slint_term::position_ime(window, &binding.borrow(), origin);
        }
    }

    // ---------------------------------------------------------------------
    // Theme / font / fit / DPI
    // ---------------------------------------------------------------------

    pub fn theme(&self) -> &TerminalTheme {
        &self.theme
    }

    pub fn set_theme(&mut self, theme: TerminalTheme) {
        self.theme = theme;
        if let Some(binding) = self.binding.clone() {
            let mut b = binding.borrow_mut();
            b.set_theme(self.theme.to_slint_theme());
            let _ = b.refresh();
            self.presented = true;
        }
    }

    pub fn set_theme_by_id(&mut self, id: &str) {
        let theme = TerminalTheme::get_or_default(id);
        self.set_theme(theme);
    }

    pub fn font_size(&self) -> f32 {
        self.font_size
    }

    pub fn font_family(&self) -> &str {
        &self.font_family
    }

    /// Product line-height multiplier (1.0..=2.0, default 1.25).
    pub fn line_height(&self) -> f32 {
        self.line_height
    }

    /// Change cell line-height and immediately refit/redraw attached views.
    /// The product setting maps 1.25 to the upstream native cell height, so the
    /// default appearance is preserved while 1.0..2.0 scales cell geometry linearly.
    pub fn set_line_height(&mut self, line_height: f32) -> f32 {
        let line_height = if line_height.is_finite() {
            line_height.clamp(MIN_LINE_HEIGHT, MAX_LINE_HEIGHT)
        } else {
            DEFAULT_LINE_HEIGHT
        };
        if (line_height - self.line_height).abs() > 0.001 {
            self.line_height = line_height;
            if let Some(binding) = self.binding.clone() {
                binding
                    .borrow_mut()
                    .set_line_height_ratio(self.native_line_height_ratio());
                if let Some((w, h, scale)) = self.last_layout {
                    let _ = self.fit(w, h, scale);
                } else {
                    let _ = binding.borrow_mut().refresh();
                    self.presented = true;
                }
            }
        }
        self.line_height
    }

    fn native_line_height_ratio(&self) -> f32 {
        self.line_height / DEFAULT_LINE_HEIGHT
    }

    pub fn cursor_style(&self) -> CursorStyle {
        self.cursor_style
    }

    pub fn cursor_blink(&self) -> bool {
        self.cursor_blink
    }

    pub fn set_cursor_style(&mut self, style: CursorStyle) {
        if self.cursor_style != style {
            self.cursor_style = style;
            self.apply_cursor_style();
        }
    }

    pub fn set_cursor_style_id(&mut self, id: &str) {
        self.set_cursor_style(CursorStyle::from_id(id));
    }

    fn apply_cursor_style(&mut self) {
        let kind = self.cursor_style.kind();
        let blinking = self.cursor_blink;
        {
            let mut t = self.terminal.lock().unwrap();
            t.set_default_cursor_style(kind, blinking);
        }
        if let Some(binding) = self.binding.clone() {
            let _ = binding.borrow_mut().refresh();
            self.presented = true;
        }
    }

    pub fn set_font_size(&mut self, size: f32) -> f32 {
        let size = if size.is_finite() {
            size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
        } else {
            DEFAULT_FONT_SIZE
        };
        if (size - self.font_size).abs() > 0.001 {
            self.font_size = size;
            self.apply_font();
        }
        self.font_size
    }

    pub fn set_font_family(&mut self, family: &str) {
        if family != self.font_family {
            self.font_family = family.to_owned();
            self.apply_font();
        }
    }

    fn apply_font(&mut self) {
        if let Some(binding) = self.binding.clone() {
            binding
                .borrow_mut()
                .set_font(&self.font_family, self.font_size);
            if let Some((w, h, scale)) = self.last_layout {
                let _ = self.fit(w, h, scale);
            } else {
                let mut b = binding.borrow_mut();
                let _ = b.refresh();
                self.presented = true;
            }
        }
    }

    pub fn zoom_in(&mut self) -> f32 {
        self.set_font_size(self.font_size + 1.0)
    }

    pub fn zoom_out(&mut self) -> f32 {
        self.set_font_size(self.font_size - 1.0)
    }

    pub fn reset_zoom(&mut self) -> f32 {
        self.set_font_size(DEFAULT_FONT_SIZE)
    }

    pub fn scale_factor(&self) -> f32 {
        self.scale
    }

    /// Fit the view to a logical pixel rectangle at the given DPI scale.
    /// Rebuilds row images when DPI changes (renderer reconfiguration + refresh) and
    /// queues `Action::Resize` for `take_events()` when the terminal grid size changes.
    pub fn fit(&mut self, width: f32, height: f32, scale: f32) -> FitOutcome {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let dpi_changed = (self.scale - scale).abs() > 0.001;
        self.scale = scale;
        self.last_layout = Some((width, height, scale));
        let before = {
            let t = self.terminal.lock().unwrap();
            (t.size().cols(), t.size().rows())
        };
        let Some(binding) = self.binding.clone() else {
            return FitOutcome {
                cols: before.0,
                rows: before.1,
                cell_width: 0.0,
                cell_height: 0.0,
                resized: false,
                dpi_changed,
                applied: false,
            };
        };

        // If the new viewport will have more columns, relax the byte-budget pool before
        // upstream resize reflows rows; otherwise wider rows could over-trim history.
        let mut relaxed = false;
        if self.history_limit <= UPSTREAM_HISTORY_CAP {
            let predicted_cols = {
                let b = binding.borrow();
                let (cw, _) = b.cell_size();
                if cw > 0.0 {
                    (((width - 8.0) / cw).floor() as i64).clamp(2, 2048) as u16
                } else {
                    before.0
                }
            };
            if predicted_cols > before.0 {
                self.relax_history_pool();
                relaxed = true;
            }
        }

        {
            let mut b = binding.borrow_mut();
            if !self.presented {
                let _ = b.refresh();
                self.presented = true;
            }
            b.fit(width, height, scale);
            let _ = b.refresh();
            // Retry once for the rare case where the first refresh was deferred by the
            // synchronized-output hold and `fit` returned before applying geometry.
            b.fit(width, height, scale);
            let _ = b.refresh();
        }

        let after = {
            let t = self.terminal.lock().unwrap();
            (t.size().cols(), t.size().rows())
        };
        let resized = after != before;
        if resized
            || relaxed
            || self.pool_cols != Some(after.0 as usize)
            || self.pool_limit != Some(self.history_limit)
        {
            self.sync_history_pool();
        }
        if resized {
            self.invalidate_search();
        }
        let (cell_width, cell_height) = binding.borrow().cell_size();
        FitOutcome {
            cols: after.0,
            rows: after.1,
            cell_width,
            cell_height,
            resized,
            dpi_changed,
            applied: true,
        }
    }

    /// Update the DPI scale using the last known layout (no-op if `fit` was never called).
    pub fn set_scale_factor(&mut self, scale: f32) -> Option<FitOutcome> {
        let (w, h, _) = self.last_layout?;
        Some(self.fit(w, h, scale))
    }

    // ---------------------------------------------------------------------
    // Search
    // ---------------------------------------------------------------------

    fn invalidate_search(&mut self) {
        self.search = None;
    }

    /// Snapshot the host buffer: archive lines + upstream history lines + screen lines.
    fn buffer_lines(&mut self) -> (Vec<String>, usize, usize, usize) {
        let archive_lines: Vec<String> = self.archive.iter().cloned().collect();
        let archive_len = archive_lines.len();
        let (upstream_history, screen_rows) = {
            let t = self.terminal.lock().unwrap();
            (t.history_lines(), t.size().rows() as usize)
        };
        let mut t = self.terminal.lock().unwrap();
        let saved_offset = t.offset();
        let mut history_lines = Vec::with_capacity(upstream_history);
        let mut start = 0usize;
        while start < upstream_history {
            let take = screen_rows.min(upstream_history - start);
            let desired = upstream_history - start;
            let current = t.offset();
            if desired != current {
                let delta = desired as i64 - current as i64;
                t.scroll(delta.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
            }
            for y in 0..take {
                history_lines.push(row_text(&t, y));
            }
            start += take;
        }
        let current = t.offset();
        if current != 0 {
            t.scroll_bottom();
        }
        let mut screen = Vec::with_capacity(screen_rows);
        for y in 0..screen_rows {
            screen.push(row_text(&t, y));
        }
        if saved_offset != 0 {
            t.scroll(saved_offset as i32);
        }
        drop(t);
        let mut lines = archive_lines;
        lines.extend(history_lines);
        lines.extend(screen);
        (lines, archive_len, upstream_history, screen_rows)
    }

    /// Search the host buffer (archive + upstream scrollback + visible screen rows).
    /// Populates the match list for `next_match`/`prev_match` and highlights.
    pub fn search(&mut self, query: &str, opts: SearchOptions) -> SearchResults {
        if query.is_empty() {
            self.search = None;
            let upstream = self.terminal.lock().unwrap().history_lines();
            let screen_rows = self.terminal.lock().unwrap().size().rows() as usize;
            return SearchResults {
                query: String::new(),
                matches: Vec::new(),
                truncated: false,
                history_lines: self.archive.len() + upstream,
                archived_lines: self.archive.len(),
                screen_rows,
            };
        }
        let (lines, archive_len, upstream_history, screen_rows) = self.buffer_lines();
        let history_total = archive_len + upstream_history;
        let max_results = opts.max_results.unwrap_or(usize::MAX);
        let mut matches = Vec::new();
        let mut truncated = false;
        'outer: for (idx, line) in lines.iter().enumerate() {
            let in_archive = idx < archive_len;
            if in_archive && !opts.include_archive {
                continue;
            }
            let in_screen = idx >= history_total;
            if in_screen && !opts.include_screen {
                continue;
            }
            for (byte_start, byte_len, col, width) in find_matches_in_line(line, query, &opts) {
                if matches.len() >= max_results {
                    truncated = true;
                    break 'outer;
                }
                matches.push(SearchMatch {
                    line: idx,
                    col,
                    width,
                    byte_start,
                    byte_len,
                    in_archive,
                    in_scrollback: !in_screen,
                });
            }
        }
        let results = SearchResults {
            query: query.to_owned(),
            matches: matches.clone(),
            truncated,
            history_lines: history_total,
            archived_lines: archive_len,
            screen_rows,
        };
        self.search = Some(SearchState {
            matches,
            index: None,
            archive_lines: archive_len,
            upstream_history,
            screen_rows,
        });
        results
    }

    fn step_match(&mut self, forward: bool) -> Option<SearchMatch> {
        let state = self.search.as_mut()?;
        if state.matches.is_empty() {
            return None;
        }
        let len = state.matches.len();
        let next = match (state.index, forward) {
            (None, true) => 0,
            (None, false) => len - 1,
            (Some(i), true) => (i + 1) % len,
            (Some(i), false) => (i + len - 1) % len,
        };
        state.index = Some(next);
        let matched = state.matches[next].clone();
        let (archive_lines, upstream_history) = (state.archive_lines, state.upstream_history);
        if !matched.in_archive {
            let desired = if matched.line < archive_lines + upstream_history {
                let upstream_index = matched.line - archive_lines;
                upstream_history.saturating_sub(upstream_index)
            } else {
                0
            };
            let mut t = self.terminal.lock().unwrap();
            let current = t.offset();
            if desired != current {
                let delta = desired as i64 - current as i64;
                t.scroll(delta.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
            }
        }
        Some(matched)
    }

    /// Jump to the next match (wraps around), scrolling upstream history into view when
    /// possible. Matches flagged `in_archive` are returned but cannot be displayed by
    /// upstream rendering (older than its 10_000-line window).
    pub fn next_match(&mut self) -> Option<SearchMatch> {
        self.step_match(true)
    }

    /// Jump to the previous match (wraps around).
    pub fn prev_match(&mut self) -> Option<SearchMatch> {
        self.step_match(false)
    }

    /// 调试/自测：返回宿主缓冲中包含 `needle` 的行（含历史与屏幕）。
    pub fn buffer_lines_containing(&mut self, needle: &str) -> Vec<String> {
        let (lines, _, _, _) = self.buffer_lines();
        lines
            .into_iter()
            .filter(|l| l.contains(needle))
            .take(5)
            .collect()
    }

    pub fn search_match_count(&self) -> usize {
        self.search.as_ref().map_or(0, |s| s.matches.len())
    }

    pub fn active_match_index(&self) -> Option<usize> {
        self.search.as_ref().and_then(|s| s.index)
    }

    pub fn active_match(&self) -> Option<SearchMatch> {
        let state = self.search.as_ref()?;
        let index = state.index?;
        state.matches.get(index).cloned()
    }

    pub fn clear_search(&mut self) {
        self.search = None;
    }

    /// Highlights for matches visible in the current viewport (fed to the Slint component).
    pub fn search_highlights(&self) -> Vec<ViewHighlight> {
        let Some(state) = &self.search else {
            return Vec::new();
        };
        let (offset, screen_rows) = {
            let t = self.terminal.lock().unwrap();
            (t.offset(), t.size().rows() as usize)
        };
        let base = state.archive_lines + state.upstream_history;
        let mut out = Vec::new();
        for (i, matched) in state.matches.iter().enumerate() {
            if matched.in_archive {
                continue;
            }
            let row = matched.line as isize - base as isize + offset as isize;
            if row >= 0 && (row as usize) < screen_rows {
                out.push(ViewHighlight {
                    row: row as usize,
                    col: matched.col,
                    width: matched.width,
                    active: state.index == Some(i),
                });
            }
        }
        let _ = state.screen_rows;
        out
    }

    // ---------------------------------------------------------------------
    // Presenting to Slint
    // ---------------------------------------------------------------------

    /// Snapshot all view properties for a host-defined Slint Window.
    pub fn snapshot(&self) -> ViewSnapshot {
        let highlights = self.search_highlights();
        let Some(binding) = &self.binding else {
            return ViewSnapshot {
                rows: ModelRc::default(),
                cell_width: 0.0,
                cell_height: 0.0,
                history_lines: 0,
                history_offset: 0,
                preedit: String::new(),
                cursor_col: 0,
                cursor_row: 0,
                highlights,
                text_color: self.theme.foreground,
                focused: false,
            };
        };
        let b = binding.borrow();
        let (cell_width, cell_height) = b.cell_size();
        let (history_lines, history_offset) = b.history();
        let (cursor_col, cursor_row) = b.cursor_position();
        ViewSnapshot {
            rows: b.model(),
            cell_width,
            cell_height,
            history_lines,
            history_offset,
            preedit: b.preedit.clone(),
            cursor_col,
            cursor_row,
            highlights,
            text_color: self.theme.foreground,
            focused: b.is_focused(),
        }
    }

    /// Refresh and sync the bundled demo window component.
    pub fn present_demo(&mut self, ui: &TerminalDemoWindow) -> usize {
        let changed = self.refresh();
        let snap = self.snapshot();
        ui.set_rows(snap.rows);
        ui.set_cell_width(snap.cell_width);
        ui.set_cell_height(snap.cell_height);
        ui.set_history_lines(snap.history_lines as i32);
        ui.set_history_offset(snap.history_offset as i32);
        ui.set_preedit(snap.preedit.as_str().into());
        ui.set_cursor_col(snap.cursor_col);
        ui.set_cursor_row(snap.cursor_row);
        ui.set_text_color(color_from_u32(snap.text_color));
        let highlights: Vec<SearchHighlight> = snap
            .highlights
            .into_iter()
            .map(|h| SearchHighlight {
                row: h.row as i32,
                col: h.col as i32,
                len: h.width as i32,
                active: h.active,
            })
            .collect();
        ui.set_search_highlights(ModelRc::new(VecModel::from(highlights)));
        changed
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if let Some(binding) = self.binding.take() {
            binding.borrow_mut().set_attached(false);
        }
    }
}

fn product_shortcuts() -> Vec<(Key, Modifiers, Shortcut)> {
    let ctrl = Modifiers {
        ctrl: true,
        ..Default::default()
    };
    let ctrl_shift = Modifiers {
        ctrl: true,
        shift: true,
        ..Default::default()
    };
    let shift = Modifiers {
        shift: true,
        ..Default::default()
    };
    vec![
        // 默认 Ctrl+C / Ctrl+V：有选区时 Ctrl+C 复制并清除选区，无选区时透传 SIGINT (\x03)；
        // 同时保留 Ctrl+Shift+C / Ctrl+Insert / Ctrl+Shift+V / Shift+Insert 兼容习惯。
        (Key::Text("c".into()), ctrl, Shortcut::Copy),
        (Key::Text("c".into()), ctrl_shift, Shortcut::Copy),
        (Key::Text("v".into()), ctrl, Shortcut::Paste),
        (Key::Text("v".into()), ctrl_shift, Shortcut::Paste),
        (Key::Insert, ctrl, Shortcut::Copy),
        (Key::Insert, shift, Shortcut::Paste),
        (Key::Text("f".into()), ctrl, Shortcut::HistorySearch),
        (Key::Text("h".into()), ctrl_shift, Shortcut::History),
        (Key::Text("=".into()), ctrl, Shortcut::Larger),
        (Key::Text("+".into()), ctrl, Shortcut::Larger),
        (Key::Text("-".into()), ctrl, Shortcut::Smaller),
    ]
}

fn detect_shift(old: &[String], new: &[String]) -> Option<usize> {
    let k = old.len().min(new.len());
    if k == 0 {
        return Some(0);
    }
    (0..k).find(|&shift| new[..k - shift] == old[shift..k])
}

fn core_modifiers(m: &KeyboardModifiers) -> Modifiers {
    Modifiers {
        shift: m.shift,
        alt: m.alt,
        ctrl: m.control,
    }
}

fn core_button(button: &PointerEventButton) -> Button {
    match button {
        PointerEventButton::Left => Button::Left,
        PointerEventButton::Right => Button::Right,
        PointerEventButton::Middle => Button::Middle,
        _ => Button::None,
    }
}

fn input_to_host(input: InputEvent) -> HostEvent {
    match input {
        InputEvent::Write(bytes) => HostEvent::Write(bytes),
        InputEvent::Resize { cols, rows } => HostEvent::Resize { cols, rows },
        InputEvent::Shortcut(shortcut) => HostEvent::Shortcut(shortcut),
        InputEvent::Zoom(size) => HostEvent::Zoom(size),
        InputEvent::ContextMenu { x, y } => HostEvent::ContextMenu { x, y },
        InputEvent::Error(error) => HostEvent::Error(error),
    }
}

fn host_to_input(event: HostEvent) -> Option<InputEvent> {
    match event {
        HostEvent::Write(bytes) => Some(InputEvent::Write(bytes)),
        HostEvent::Resize { cols, rows } => Some(InputEvent::Resize { cols, rows }),
        HostEvent::Shortcut(shortcut) => Some(InputEvent::Shortcut(shortcut)),
        HostEvent::Zoom(size) => Some(InputEvent::Zoom(size)),
        HostEvent::ContextMenu { x, y } => Some(InputEvent::ContextMenu { x, y }),
        HostEvent::Error(error) => Some(InputEvent::Error(error)),
        _ => None,
    }
}

fn color_from_u32(color: u32) -> slint::Color {
    slint::Color::from_rgb_u8(
        ((color >> 16) & 0xff) as u8,
        ((color >> 8) & 0xff) as u8,
        (color & 0xff) as u8,
    )
}

/// Number of logical lines in a paste payload after normalizing CRLF/CR to LF
/// (matches the product's multiline-paste confirmation heuristic).
pub fn paste_line_count(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    normalized.split('\n').count()
}

/// True when the payload spans more than one line and the host should ask for confirmation.
pub fn needs_multiline_paste_confirm(text: &str) -> bool {
    text.contains('\r') || text.contains('\n')
}

/// Install `slint_term` window keyboard/IME/focus input backed by the session's current
/// binding. Call once per Slint window.
pub fn install_window_input(window: &slint::Window, session: Rc<RefCell<TerminalSession>>) {
    slint_term::install_window_input(window, move || session.borrow().active_binding());
}

/// Default history limit from the product settings (5000 lines).
pub const DEFAULT_HISTORY_LIMIT: usize = DEFAULT_HISTORY_LINES;
