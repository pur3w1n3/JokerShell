//! Headless, byte-oriented terminal emulator. Keep a Terminal alive independently of its views.
mod decoration;
mod history;
mod input;
mod protocol;
pub use decoration::LineMarker;
pub use history::HistoryPool;
pub mod fstty;
use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    grid::{Dimensions, Scroll},
    index::{Column, Direction, Line, Point},
    selection::{Selection, SelectionType},
    term::{Config, Osc52, Term, TermDamage, TermMode, cell::Flags},
    vte::ansi::{Color, CursorShape, CursorStyle, Handler, NamedColor, Processor},
};
use base64::{Engine, engine::general_purpose::STANDARD};
pub use input::*;
use protocol::{Frame, Framer, MAX_CLIPBOARD};
use std::sync::mpsc;

/// 上游默认原生回滚行上限（保持 `Terminal::new` 与上游行为一致）。
pub const DEFAULT_SCROLLING_HISTORY: usize = 10_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalSize {
    columns: u16,
    rows: u16,
}
impl TerminalSize {
    pub fn new(columns: u16, rows: u16) -> Self {
        Self {
            columns: columns.clamp(2, 2048),
            rows: rows.clamp(1, 1024),
        }
    }
    pub fn cols(self) -> u16 {
        self.columns
    }
    pub fn rows(self) -> u16 {
        self.rows
    }
}
impl Dimensions for TerminalSize {
    fn columns(&self) -> usize {
        self.columns as usize
    }
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    Write(Vec<u8>),
    Title(String),
    Bell,
    ClipboardWrite(String),
    Osc(u16, String),
    Directory(String),
    Command(String),
    HistoryTruncated,
    HighlightUnavailable,
    LocalHistory(fstty::LocalHistory),
}
struct Listener(mpsc::Sender<Event>);
impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let _ = self.0.send(event);
    }
}

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
pub enum Ink {
    Foreground,
    Background,
    Indexed(u8),
    Rgb(u8, u8, u8),
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cell {
    pub text: String,
    pub width: u8,
    pub fg: Ink,
    pub bg: Ink,
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
    pub underline: bool,
    pub strike: bool,
    pub inverse: bool,
    pub hidden: bool,
    pub selected: bool,
    pub wrapped: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorKind {
    Block,
    Beam,
    Underline,
    Hollow,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cursor {
    pub col: usize,
    pub row: usize,
    pub kind: CursorKind,
    pub blinking: bool,
}

pub struct Terminal {
    term: Term<Listener>,
    processor: Processor,
    framer: Framer,
    upstream: mpsc::Receiver<Event>,
    size: TerminalSize,
    events: Vec<TerminalEvent>,
    mouse: MouseMode,
    remote_clipboard: bool,
    active: bool,
    full_damage: bool,
    cell_pixels: (u16, u16),
    integration: fstty::Integration,
    revision: u64,
    lease: Option<history::Lease>,
    persistent_history_budget: bool,
    reported_truncation: bool,
    /// 原生回滚行上限（宿主补丁：原上游硬编码 10_000，现可由宿主在 1..=100_000 间配置）。
    scrolling_history: usize,
    /// 默认光标形状/闪烁；DECSCUSR 可在会话内临时覆盖，设置变更时清除覆盖立即生效。
    default_cursor_style: CursorStyle,
    primary_rows: history::HistoryRows,
    primary_layout: Option<history::PrimaryLayout>,
    view_epoch: u64,
    decorations: decoration::Decorations,
    subscribed_osc: std::collections::BTreeSet<u16>,
    palette: Option<[u32; 19]>,
    sync_until: Option<std::time::Instant>,
    sync_bytes: usize,
}
impl Terminal {
    pub fn new(size: TerminalSize) -> Self {
        Self::new_with_history(size, DEFAULT_SCROLLING_HISTORY)
    }
    /// 创建可配置原生回滚行上限的终端（JokerShell 宿主补丁）。
    /// `history` 为 0 时按 1 处理；字节预算仍由 `set_history_pool` 的 `HistoryPool` 约束。
    pub fn new_with_history(size: TerminalSize, history: usize) -> Self {
        let history = history.max(1);
        let (tx, rx) = mpsc::channel();
        let default_cursor_style = CursorStyle {
            blinking: true,
            ..Default::default()
        };
        let config = Self::config(history, default_cursor_style);
        Self {
            term: Term::new(config, &size, Listener(tx)),
            processor: Processor::new(),
            framer: Framer::default(),
            upstream: rx,
            size,
            events: Vec::new(),
            mouse: MouseMode::None,
            remote_clipboard: false,
            active: false,
            full_damage: true,
            cell_pixels: (8, 18),
            integration: Default::default(),
            revision: 0,
            lease: None,
            persistent_history_budget: false,
            reported_truncation: false,
            scrolling_history: history,
            default_cursor_style,
            decorations: Default::default(),
            primary_rows: Default::default(),
            primary_layout: None,
            view_epoch: 0,
            subscribed_osc: Default::default(),
            palette: None,
            sync_until: None,
            sync_bytes: 0,
        }
    }
    /// 读取当前原生回滚行上限。
    pub fn scrolling_history(&self) -> usize {
        self.scrolling_history
    }
    /// 调整原生回滚行上限：原上游在每次预算回收后都会把上限重置回 10_000，
    /// 这里改为沿用调用方配置的上限，从而让 >10000 行仍由原生终端滚动渲染。
    pub fn set_scrolling_history(&mut self, history: usize) {
        let history = history.max(1);
        if self.scrolling_history == history {
            return;
        }
        self.scrolling_history = history;
        self.term.set_options(Self::config(history, self.default_cursor_style));
        self.enforce_history_budget(None);
    }
    fn config(history: usize, cursor: CursorStyle) -> Config {
        Config {
            scrolling_history: history,
            osc52: Osc52::Disabled,
            default_cursor_style: cursor,
            ..Default::default()
        }
    }
    /// 设置默认光标样式（产品设置项 block/bar/underline + 闪烁），并清除当前 DECSCUSR 覆盖，
    /// 让设置修改立即反映到真实终端渲染；之后应用仍可发送 DECSCUSR 临时覆盖。
    pub fn set_default_cursor_style(&mut self, kind: CursorKind, blinking: bool) {
        let shape = match kind {
            CursorKind::Block => CursorShape::Block,
            CursorKind::Beam => CursorShape::Beam,
            CursorKind::Underline => CursorShape::Underline,
            CursorKind::Hollow => CursorShape::HollowBlock,
        };
        let style = CursorStyle { shape, blinking };
        if self.default_cursor_style == style {
            return;
        }
        self.default_cursor_style = style;
        self.term
            .set_options(Self::config(self.scrolling_history, style));
        // Handler::set_cursor_style 是 alacritty 的公开 trait 方法；清空覆盖后使用新的默认样式。
        Handler::set_cursor_style(&mut self.term, None);
        self.full_damage = true;
        self.revision = self.revision.wrapping_add(1);
    }
    /// Read the integration parser state without exposing its tokens or parsing output twice.
    pub fn shell_state(&self) -> fstty::ShellState {
        self.integration.state()
    }
    pub fn size(&self) -> TerminalSize {
        self.size
    }
    pub fn set_active(&mut self, active: bool) {
        self.active = active;
    }
    /// Budget scrollback for the entire terminal lifetime, including attached views.
    /// Attach/detach retains this pool; calling this method again replaces it.
    /// The accounting is conservative history payload, not renderer, queue or process memory.
    pub fn set_history_pool(&mut self, pool: HistoryPool) {
        self.lease = Some(history::Lease::new(pool));
        self.persistent_history_budget = true;
        self.enforce_history_budget(None);
    }
    /// Reserved history payload bytes. Visible grids and renderer resources are excluded.
    pub fn history_bytes(&self) -> usize {
        self.lease
            .as_ref()
            .map_or(0, history::Lease::reserved_bytes)
    }
    /// Release only renderer resources on detach; retain the parser, both grids and hook tokens.
    pub fn detach(&mut self, pool: HistoryPool) {
        self.active = false;
        if !self.persistent_history_budget {
            self.lease = Some(history::Lease::new(pool));
            self.reported_truncation = false;
        }
        self.enforce_history_budget(None);
    }
    pub fn attach(&mut self) -> u64 {
        if !self.persistent_history_budget {
            self.lease = None;
        }
        self.full_damage = true;
        self.active = false;
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.view_epoch
    }
    pub fn view_epoch(&self) -> u64 {
        self.view_epoch
    }
    fn enforce_history_budget(&mut self, max_new: Option<usize>) {
        let alternate = self.alternate();
        let Some(lease) = &mut self.lease else {
            return;
        };
        if let Some(layout) = &mut self.primary_layout {
            layout.capture_costs(&mut self.primary_rows);
        } else if !alternate {
            self.primary_rows.capture(self.term.grid(), max_new);
        }
        let rows = self.primary_rows.len();
        let max = lease.reserve_rows(&mut self.primary_rows);
        if rows > max {
            if alternate {
                // set_options 同时会更新 TUI 占用屏幕期间的非活动主网格。
                self.term
                    .set_options(Self::config(max, self.default_cursor_style));
                self.term.set_options(Self::config(
                    self.scrolling_history,
                    self.default_cursor_style,
                ));
                if let Some(layout) = &mut self.primary_layout {
                    layout.trim(max);
                }
            } else {
                self.term.grid_mut().update_history(max);
                self.term.grid_mut().update_history(self.scrolling_history);
            }
            if !self.reported_truncation {
                self.events.push(TerminalEvent::HistoryTruncated);
                self.reported_truncation = true;
            }
            self.full_damage = true;
        }
    }
    pub fn allow_remote_clipboard(&mut self, allowed: bool) {
        self.remote_clipboard = allowed;
    }
    pub fn integration(&mut self) -> &mut fstty::Integration {
        &mut self.integration
    }
    pub fn set_cell_pixels(&mut self, width: u16, height: u16) {
        self.cell_pixels = (width, height);
    }
    /// Subscribe to additional OSC identifiers while retaining their normal terminal semantics.
    /// OSC 52 always uses the clipboard policy path. Shell integration identifiers are always emitted.
    pub fn observe_osc(&mut self, id: u16, enabled: bool) {
        if enabled {
            self.subscribed_osc.insert(id);
        } else {
            self.subscribed_osc.remove(&id);
        }
    }
    pub fn set_palette(&mut self, ansi: [u32; 16], foreground: u32, background: u32, cursor: u32) {
        let mut colors = [0; 19];
        colors[..16].copy_from_slice(&ansi);
        colors[16..].copy_from_slice(&[foreground, background, cursor]);
        self.palette = Some(colors);
    }
    fn base_color(&self, index: usize) -> alacritty_terminal::vte::ansi::Rgb {
        let slot = match index {
            0..=15 => Some(index),
            256..=258 => Some(index - 240),
            _ => None,
        };
        if let Some(color) = slot.and_then(|s| self.palette.map(|p| p[s])) {
            let [_, r, g, b] = color.to_be_bytes();
            alacritty_terminal::vte::ansi::Rgb { r, g, b }
        } else {
            fstty::default_rgb(index)
        }
    }
    pub fn feed(&mut self, bytes: &[u8]) {
        self.revision = self.revision.wrapping_add(1);
        let mut framer = std::mem::take(&mut self.framer);
        // Bound every fully emitted frame, not the final packet of a split sequence.
        // Text, ordinary titles and numeric SGR can be mixed; other controls recount.
        let mut history_bound = Some(0usize);
        framer.advance(bytes, |frame| {
            history_bound = history_bound.and_then(|sum| {
                let bytes = match &frame {
                    Frame::Vt(data) if !data.contains(&0x1b) => data.len(),
                    Frame::Osc(data, _)
                        if (data.starts_with(b"0;") || data.starts_with(b"2;"))
                            && std::str::from_utf8(data)
                                .is_ok_and(|s| !s.chars().any(char::is_control)) =>
                    {
                        data.len() + 4
                    }
                    Frame::Csi(data)
                        if data.split_last().is_some_and(|(&last, parameters)| {
                            last == b'm'
                                && parameters.iter().all(|b| b.is_ascii_digit() || *b == b';')
                        }) =>
                    {
                        data.len() + 2
                    }
                    _ => return None,
                };
                // Count the entire envelope even for metadata/attributes: pending parser
                // state must never turn a presumed zero-cost frame into unbounded text.
                sum.checked_add(bytes)
            });
            // Synchronized output delays presentation, not parsing. This keeps OSC hooks,
            // decorations and inactive-grid bookkeeping in the same byte-stream order.
            if self.sync_until.is_some() {
                self.sync_bytes += match &frame {
                    Frame::Vt(data) => data.len(),
                    Frame::Csi(data) => data.len() + 2,
                    Frame::Osc(data, _) => data.len() + 4,
                };
                if self.sync_bytes >= 2 << 20 {
                    self.end_sync();
                }
            }
            match frame {
                Frame::Vt(data) => self.text_frame(data),
                Frame::Osc(data, bell) => self.osc(data, bell),
                Frame::Csi(data) => self.csi(data),
            }
        });
        self.framer = framer;
        self.enforce_history_budget(history_bound);
        if !self.alternate() {
            self.decorations.reconcile(self.term.grid());
        }
    }
    fn text_frame(&mut self, bytes: &[u8]) {
        if bytes == b"\x1bc" {
            self.mouse = MouseMode::None;
            self.decorations.clear();
            self.primary_layout = None;
            self.end_sync();
        }
        if !self.integration.highlighting || self.alternate() {
            self.advance(bytes);
            return;
        }
        let mut start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            if !matches!(b, 8 | 10 | 13) {
                continue;
            }
            if start < i {
                self.decorations.text();
                self.advance(&bytes[start..i]);
            }
            match b {
                13 => self.decorations.cr(),
                10 => self
                    .decorations
                    .complete(self.term.grid(), self.term.grid().cursor.point.line),
                _ => self.decorations.overwrite(),
            }
            self.advance(&bytes[i..=i]);
            start = i + 1;
        }
        if start < bytes.len() {
            self.decorations.text();
            self.advance(&bytes[start..]);
        }
    }
    /// Decorate a byte range in the logical line under the given viewport row.
    pub fn decorate(
        &mut self,
        row: u16,
        range: std::ops::Range<usize>,
        ink: Ink,
    ) -> Option<LineMarker> {
        if row >= self.size.rows() || self.alternate() {
            return None;
        }
        self.full_damage = true;
        self.decorations.mark(
            self.term.grid(),
            Line(i32::from(row) - self.offset() as i32),
            range,
            ink,
        )
    }
    pub fn remove_decoration(&mut self, marker: LineMarker) {
        self.decorations.remove(marker);
        self.full_damage = true;
    }
    fn advance(&mut self, mut remaining: &[u8]) {
        // A byte can scroll at most one row. Reconcile before any history slot can cycle.
        while !remaining.is_empty() {
            let tracked = !self.alternate() && !self.decorations.is_empty();
            let batch = if tracked {
                (self.term.grid().total_lines() / 2).clamp(1, 1024)
            } else {
                remaining.len()
            };
            let (bytes, rest) = remaining.split_at(batch.min(remaining.len()));
            remaining = rest;
            // vte 0.15 can consume the ASCII character following a split UTF-8 scalar when
            // completing its four-byte lookahead. Deliver stray continuation bytes separately.
            for chunk in bytes.utf8_chunks() {
                if !chunk.valid().is_empty() {
                    self.processor
                        .advance(&mut self.term, chunk.valid().as_bytes());
                }
                for b in chunk.invalid() {
                    self.processor
                        .advance(&mut self.term, std::slice::from_ref(b));
                }
            }
            if tracked && !self.alternate() {
                self.decorations.reconcile(self.term.grid());
            }
        }
        for event in self.upstream.try_iter() {
            let mapped = match event {
                Event::PtyWrite(text) => TerminalEvent::Write(text.into_bytes()),
                Event::Title(text) => TerminalEvent::Title(text),
                Event::ResetTitle => TerminalEvent::Title(String::new()),
                Event::Bell => TerminalEvent::Bell,
                Event::TextAreaSizeRequest(reply) => TerminalEvent::Write(
                    reply(WindowSize {
                        num_cols: self.size.cols(),
                        num_lines: self.size.rows(),
                        cell_width: self.cell_pixels.0,
                        cell_height: self.cell_pixels.1,
                    })
                    .into_bytes(),
                ),
                Event::ColorRequest(index, reply) => {
                    let rgb = self.term.colors()[index].unwrap_or_else(|| self.base_color(index));
                    TerminalEvent::Write(reply(rgb).into_bytes())
                }
                _ => continue,
            };
            self.events.push(mapped);
        }
    }
    fn csi(&mut self, data: &[u8]) {
        let mode_number = |p: &[u8]| {
            std::str::from_utf8(p)
                .ok()
                .and_then(|p| p.parse::<u16>().ok())
        };
        if data
            .strip_prefix(b"?")
            .and_then(|p| p.strip_suffix(b"$p"))
            .is_some_and(|p| mode_number(p) == Some(2026))
        {
            self.events
                .push(TerminalEvent::Write(if self.sync_until.is_some() {
                    b"\x1b[?2026;1$y".to_vec()
                } else {
                    b"\x1b[?2026;2$y".to_vec()
                }));
            return;
        }
        if let Some((&op, params)) = data.split_last()
            && matches!(op, b'h' | b'l')
            && params.starts_with(b"?")
            && params[1..]
                .split(|&b| b == b';')
                .any(|p| mode_number(p) == Some(2026))
        {
            if op == b'h' {
                self.sync_until =
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(150));
                self.sync_bytes = 0;
            } else {
                self.end_sync();
            }
            let modes: Vec<_> = params[1..]
                .split(|&b| b == b';')
                .filter(|p| mode_number(p) != Some(2026))
                .collect();
            if !modes.is_empty() {
                let mut ordinary = vec![b'?'];
                for (i, mode) in modes.iter().enumerate() {
                    if i != 0 {
                        ordinary.push(b';');
                    }
                    ordinary.extend_from_slice(mode);
                }
                ordinary.push(op);
                self.csi(&ordinary);
            }
            return;
        }
        if self.integration.highlighting
            && !self.alternate()
            && let Some((&op, params)) = data.split_last()
        {
            match op {
                b'H' | b'f' => {
                    let mut p = std::str::from_utf8(params)
                        .unwrap_or("")
                        .split(';')
                        .map(|s| s.parse::<i32>().unwrap_or(1).max(1));
                    let target = p.next().unwrap_or(1);
                    let col = p.next().unwrap_or(1);
                    let cursor = self.term.grid().cursor.point;
                    if target > cursor.line.0 + 1 && col == 1 {
                        self.decorations.complete(self.term.grid(), cursor.line);
                    } else if target != cursor.line.0 + 1 || col != cursor.column.0 as i32 + 1 {
                        self.decorations.overwrite();
                    }
                }
                b'A' | b'D' | b'J' | b'K' | b'P' | b'M' => self.decorations.overwrite(),
                _ => {}
            }
        }
        if !self.alternate()
            && data
                .strip_prefix(b"?")
                .and_then(|d| d.strip_suffix(b"h"))
                .is_some_and(|modes| {
                    modes
                        .split(|&c| c == b';')
                        .any(|m| matches!(mode_number(m), Some(1049 | 1047 | 47)))
                })
        {
            self.primary_layout = Some(history::PrimaryLayout::capture(self.term.grid()));
        }
        let reply = match data {
            b"c" | b"0c" => Some(b"\x1b[?1;2c".as_slice()),
            b">c" | b">0c" => Some(b"\x1b[>0;276;0c".as_slice()),
            _ => None,
        };
        if let Some(reply) = reply {
            self.events.push(TerminalEvent::Write(reply.to_vec()));
            return;
        }
        if let Some((&op, params)) = data.split_last()
            && matches!(op, b'h' | b'l')
            && params.starts_with(b"?")
        {
            for p in params[1..].split(|&c| c == b';') {
                let mode = match mode_number(p) {
                    Some(9) => MouseMode::X10,
                    Some(1000) => MouseMode::Click,
                    Some(1002) => MouseMode::Drag,
                    Some(1003) => MouseMode::Motion,
                    _ => continue,
                };
                self.mouse = if op == b'h' { mode } else { MouseMode::None };
            }
        }
        self.advance(b"\x1b[");
        self.advance(data);
        if !self.alternate()
            && let Some(layout) = self.primary_layout.take()
        {
            self.decorations.remap(self.term.grid(), &layout.origins());
        }
    }
    fn osc(&mut self, data: &[u8], bell: bool) {
        if let Some(split) = data.iter().position(|&b| b == b';') {
            let number = std::str::from_utf8(&data[..split])
                .ok()
                .and_then(|s| s.parse::<u16>().ok());
            let payload = &data[split + 1..];
            match number {
                Some(52) => {
                    if let Some(i) = payload.iter().position(|&b| b == b';') {
                        let target = &payload[..i];
                        let value = &payload[i + 1..];
                        if value == b"?" {
                            let mut reply = b"\x1b]52;".to_vec();
                            reply.extend(target);
                            reply.extend(b";\x07");
                            self.events.push(TerminalEvent::Write(reply));
                        } else if self.remote_clipboard
                            && self.active
                            && matches!(target, b"" | b"c")
                            && !value.is_empty()
                            && value.len() <= MAX_CLIPBOARD.div_ceil(3) * 4
                            && let Ok(raw) = STANDARD.decode(value)
                            && raw.len() <= MAX_CLIPBOARD
                            && let Ok(text) = String::from_utf8(raw)
                        {
                            self.events.push(TerminalEvent::ClipboardWrite(text));
                        }
                    }
                    return;
                }
                Some(id @ (7 | 133 | 633 | 777)) => {
                    if let Ok(text) = std::str::from_utf8(payload) {
                        self.events.push(TerminalEvent::Osc(id, text.into()));
                        let was_highlighting = self.integration.highlighting;
                        self.integration.osc(id, text, &mut self.events);
                        if !was_highlighting && self.integration.highlighting {
                            self.decorations.begin();
                        }
                        if was_highlighting && !self.integration.highlighting && !self.alternate() {
                            self.decorations
                                .complete(self.term.grid(), self.term.grid().cursor.point.line);
                            self.full_damage = true;
                        }
                    }
                    return;
                }
                Some(id) if self.subscribed_osc.contains(&id) => {
                    if let Ok(text) = std::str::from_utf8(payload) {
                        self.events.push(TerminalEvent::Osc(id, text.into()));
                    }
                }
                _ => {}
            }
        }
        self.advance(b"\x1b]");
        self.advance(data);
        self.advance(if bell { b"\x07" } else { b"\x1b\\" });
    }
    pub fn drain_events(&mut self) -> impl Iterator<Item = TerminalEvent> + '_ {
        self.events.drain(..)
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn is_dirty(&self, revision: u64) -> bool {
        self.sync_until.is_none() && (self.full_damage || self.revision != revision)
    }
    pub fn sync_deadline(&self) -> Option<std::time::Instant> {
        self.sync_until
    }
    pub fn flush_expired_sync(&mut self) {
        if self
            .sync_until
            .is_some_and(|t| t <= std::time::Instant::now())
        {
            self.end_sync();
        }
    }
    fn end_sync(&mut self) {
        if self.sync_until.take().is_some() {
            self.full_damage = true;
        }
        self.sync_bytes = 0;
    }
    pub fn reset(&mut self) {
        self.term.reset_state();
        self.processor = Processor::new();
        self.framer = Framer::default();
        self.mouse = MouseMode::None;
        self.integration = Default::default();
        self.events.clear();
        self.decorations.clear();
        self.primary_layout = None;
        self.end_sync();
        self.enforce_history_budget(None);
        self.full_damage = true;
    }
    pub fn resize(&mut self, size: TerminalSize) {
        if size != self.size {
            let anchors = self.decorations.anchors(self.term.grid());
            let old_history = self.history_lines();
            let mut wrap_offsets = Vec::new();
            // xterm's default reflowCursorLine=false leaves repainting the active input line to the shell.
            if size.cols() != self.size.cols() && !self.alternate() {
                let grid = self.term.grid_mut();
                let cursor = grid.cursor.point.line;
                let old_last = grid.last_column();
                let mut first = cursor;
                while first > grid.topmost_line()
                    && grid[Line(first.0 - 1)][old_last]
                        .flags
                        .contains(Flags::WRAPLINE)
                {
                    first.0 -= 1;
                }
                for y in first.0..=grid.bottommost_line().0 {
                    let row = &mut grid[Line(y)];
                    let wraps = row[old_last].flags.contains(Flags::WRAPLINE);
                    row[old_last].flags.remove(Flags::WRAPLINE);
                    for x in size.columns()..self.size.columns() {
                        row[Column(x)] = Default::default();
                    }
                    if size.columns() < self.size.columns()
                        && row[size.last_column()].flags.contains(Flags::WIDE_CHAR)
                    {
                        row[size.last_column()] = Default::default();
                    }
                    if !wraps {
                        break;
                    }
                    wrap_offsets.push(y - cursor.0);
                }
                grid.cursor.point.column = grid.cursor.point.column.min(size.last_column());
                grid.cursor.input_needs_wrap = false;
            }
            self.term.resize(size);
            if let Some(layout) = &mut self.primary_layout {
                layout.resize(size);
            }
            if size.cols() < self.size.cols() && old_history == 0 && !self.alternate() {
                let grid = self.term.grid_mut();
                let available = (grid.bottommost_line().0 - grid.cursor.point.line.0) as usize;
                let pull = grid.history_size().min(available);
                if pull > 0 {
                    // Pull newly wrapped rows into the unused space below the cursor.
                    grid.resize(false, size.screen_lines() + pull, size.columns());
                    grid.resize(false, size.screen_lines(), size.columns());
                }
            }
            let grid = self.term.grid_mut();
            for delta in wrap_offsets {
                let line = Line(grid.cursor.point.line.0 + delta);
                if line >= grid.topmost_line() && line <= grid.bottommost_line() {
                    grid[line][size.last_column()].flags.insert(Flags::WRAPLINE);
                }
            }
            if !self.alternate() {
                self.decorations.reflow(self.term.grid(), &anchors);
            }
            self.size = size;
            self.full_damage = true;
            self.enforce_history_budget(None);
        }
    }
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
        self.full_damage = true;
    }
    pub fn scroll_bottom(&mut self) {
        if self.offset() == 0 {
            return;
        }
        self.term.scroll_display(Scroll::Bottom);
        self.full_damage = true;
    }
    pub fn offset(&self) -> usize {
        self.term.grid().display_offset()
    }
    pub fn history_lines(&self) -> usize {
        self.term.history_size()
    }
    pub fn alternate(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }
    pub fn mouse_mode(&self) -> MouseMode {
        self.mouse
    }
    pub fn row_is_wrapped(&self, row: usize) -> bool {
        let prev = Line(row as i32 - self.offset() as i32 - 1);
        prev >= self.term.topmost_line()
            && prev < self.term.bottommost_line()
            && self.term.grid()[prev][self.term.last_column()]
                .flags
                .contains(Flags::WRAPLINE)
    }
    pub fn key(&self, key: Key, modifiers: Modifiers) -> Vec<u8> {
        encode_key(key, modifiers, *self.term.mode())
    }
    pub fn mouse_input(&self, event: MouseInput) -> Option<Vec<u8>> {
        encode_mouse(event, self.mouse, *self.term.mode())
    }
    pub fn paste(&self, text: &str) -> Vec<u8> {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
            format!("\x1b[200~{text}\x1b[201~").into_bytes()
        } else {
            text.into_bytes()
        }
    }
    pub fn clear(&mut self) {
        let grid = self.term.grid_mut();
        if grid.history_size() == 0 && grid.cursor.point.line == Line(0) {
            return;
        }
        let prompt = grid[grid.cursor.point.line].clone();
        grid.reset_region::<Color, _>(..);
        grid[Line(0)] = prompt;
        grid.cursor.point.line = Line(0);
        grid.scroll_display(Scroll::Bottom);
        grid.clear_history();
        self.clear_selection();
        self.decorations.clear();
        self.full_damage = true;
    }
    pub fn select(&mut self, start: (u16, u16), end: (u16, u16)) {
        let point = |(x, y): (u16, u16)| {
            Point::new(
                Line(i32::from(y.min(self.size.rows() - 1)) - self.offset() as i32),
                Column(usize::from(x.min(self.size.cols() - 1))),
            )
        };
        let (a, b) = (point(start), point(end));
        let (first, last) = if a <= b { (a, b) } else { (b, a) };
        self.select_points(first, last);
    }
    fn select_points(&mut self, a: Point, b: Point) {
        let mut s = Selection::new(SelectionType::Simple, a, Direction::Left);
        s.update(b, Direction::Right);
        self.term.selection = Some(s);
        self.full_damage = true;
    }
    pub fn select_all(&mut self) {
        self.select_points(
            Point::new(self.term.topmost_line(), Column(0)),
            Point::new(self.term.bottommost_line(), self.term.last_column()),
        );
    }
    pub fn selection(&self) -> Option<String> {
        self.term.selection_to_string()
    }
    pub fn clear_selection(&mut self) {
        self.term.selection = None;
        self.full_damage = true;
    }
    pub fn cursor(&self) -> Option<Cursor> {
        let c = self.term.renderable_content().cursor;
        let row = c.point.line.0 + self.offset() as i32;
        if row < 0 || row >= i32::from(self.size.rows()) {
            return None;
        }
        let kind = match c.shape {
            CursorShape::Hidden => return None,
            CursorShape::Block => CursorKind::Block,
            CursorShape::Beam => CursorKind::Beam,
            CursorShape::Underline => CursorKind::Underline,
            CursorShape::HollowBlock => CursorKind::Hollow,
        };
        Some(Cursor {
            col: c.point.column.0,
            row: row as usize,
            kind,
            blinking: self.term.cursor_style().blinking,
        })
    }
    /// Cursor in screen coordinates (including xterm's pending-wrap column), even when scrolled away.
    pub fn screen_cursor(&self) -> (usize, usize) {
        let c = &self.term.grid().cursor;
        (
            c.point.column.0 + usize::from(c.input_needs_wrap),
            c.point.line.0 as usize,
        )
    }
    pub fn row(&self, row: usize) -> Vec<Cell> {
        if row >= self.size.screen_lines() {
            return Vec::new();
        }
        let y = Line(row as i32 - self.offset() as i32);
        let selection = self
            .term
            .selection
            .as_ref()
            .and_then(|s| s.to_range(&self.term));
        let mut cells: Vec<_> = (0..self.size.columns())
            .map(|x| {
                let point = Point::new(y, Column(x));
                let c = &self.term.grid()[point];
                let f = c.flags;
                let mut text = c.c.to_string();
                if let Some(chars) = c.zerowidth() {
                    text.extend(chars);
                }
                Cell {
                    text,
                    width: if f.contains(Flags::WIDE_CHAR_SPACER) {
                        0
                    } else if f.contains(Flags::WIDE_CHAR) {
                        2
                    } else {
                        1
                    },
                    fg: self.ink(c.fg),
                    bg: self.ink(c.bg),
                    bold: f.contains(Flags::BOLD),
                    italic: f.contains(Flags::ITALIC),
                    dim: f.contains(Flags::DIM),
                    underline: f.intersects(Flags::ALL_UNDERLINES),
                    strike: f.contains(Flags::STRIKEOUT),
                    inverse: f.contains(Flags::INVERSE),
                    hidden: f.contains(Flags::HIDDEN),
                    selected: selection.is_some_and(|s| s.contains(point)),
                    wrapped: f.contains(Flags::WRAPLINE),
                }
            })
            .collect();
        if !self.alternate() {
            self.decorations.paint(self.term.grid(), y, &mut cells);
        }
        cells
    }
    fn ink(&self, color: Color) -> Ink {
        let index = match color {
            Color::Spec(c) => return Ink::Rgb(c.r, c.g, c.b),
            Color::Indexed(i) => usize::from(i),
            Color::Named(n) => n as usize,
        };
        if let Some(c) = self.term.colors()[index] {
            return Ink::Rgb(c.r, c.g, c.b);
        }
        match index {
            0..=255 => Ink::Indexed(index as u8),
            i if i == NamedColor::Background as usize => Ink::Background,
            _ => Ink::Foreground,
        }
    }
    pub fn damaged_rows(&mut self) -> Vec<usize> {
        let rows = self.size.screen_lines();
        let dirty = if std::mem::take(&mut self.full_damage) {
            (0..rows).collect()
        } else {
            match self.term.damage() {
                TermDamage::Full => (0..rows).collect(),
                TermDamage::Partial(lines) => lines.map(|l| l.line).collect(),
            }
        };
        self.term.reset_damage();
        dirty
    }
}
