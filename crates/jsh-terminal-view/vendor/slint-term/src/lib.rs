//! View binding for the importable TerminalView in ui/terminal.slint.
use core::{Button, Key, Modifiers, MouseAction, MouseInput, Terminal, TerminalSize};
use slint::{Image, Model, ModelRc, VecModel};
pub use slint_term_core as core;
use std::{
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
mod clipboard;
mod font_system;
pub mod fonts;
mod palettes;
pub use clipboard::ClipboardProvider;
pub mod render;
mod window;
pub use render::{CacheStats, Theme};
pub use window::{
    HostInputEvent, InputDisposition, install_window_input, install_window_input_with_host,
    position_ime,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortcut {
    Copy,
    Paste,
    SelectAll,
    Clear,
    History,
    HistorySearch,
    Larger,
    Smaller,
}
#[derive(Debug)]
pub enum Action {
    Write(Vec<u8>),
    Resize(TerminalSize),
    ContextMenu(f32, f32),
    Shortcut(Shortcut),
    Error(String),
}
#[derive(Clone, Copy, PartialEq)]
struct ImeArea {
    enabled: bool,
    origin: (i32, i32),
    size: (u32, u32),
}
pub struct TerminalBinding {
    epoch: u64,
    clipboard: Box<dyn ClipboardProvider>,
    ime_area: std::cell::Cell<Option<ImeArea>>,
    ime_revision: u64,
    terminal: Arc<Mutex<Terminal>>,
    rows: Rc<VecModel<Image>>,
    renderer: render::Renderer,
    sink: Box<dyn FnMut(Action)>,
    pub shortcuts: Vec<(Key, Modifiers, Shortcut)>,
    pub wheel_shortcuts: Vec<(bool, Modifiers, Shortcut)>,
    attached: bool,
    focused: bool,
    window_active: bool,
    redraw: bool,
    present_before_fit: bool,
    revision: u64,
    blink: bool,
    blink_at: Instant,
    last_cursor: Option<core::Cursor>,
    anchor: Option<(u16, u16)>,
    dragged: bool,
    last_click: Option<(Instant, (u16, u16), u8)>,
    button: Button,
    mods: Modifiers,
    pub preedit: String,
    wheel_delta: f32,
    family: String,
}
impl TerminalBinding {
    pub fn attach(terminal: Arc<Mutex<Terminal>>, sink: impl FnMut(Action) + 'static) -> Self {
        let epoch = terminal.lock().unwrap().attach();
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let both = Modifiers {
            shift: true,
            ..ctrl
        };
        Self {
            epoch,
            clipboard: Box::<clipboard::SystemClipboard>::default(),
            ime_area: Default::default(),
            ime_revision: 0,
            terminal,
            rows: Default::default(),
            renderer: Default::default(),
            sink: Box::new(sink),
            shortcuts: vec![
                (Key::Text("c".into()), ctrl, Shortcut::Copy),
                (Key::Text("v".into()), ctrl, Shortcut::Paste),
                (Key::Text("h".into()), both, Shortcut::History),
                (Key::Text("f".into()), ctrl, Shortcut::HistorySearch),
            ],
            wheel_shortcuts: vec![
                (true, ctrl, Shortcut::Larger),
                (false, ctrl, Shortcut::Smaller),
            ],
            attached: true,
            focused: false,
            window_active: true,
            redraw: true,
            present_before_fit: true,
            revision: 0,
            blink: true,
            blink_at: Instant::now(),
            last_cursor: None,
            anchor: None,
            dragged: false,
            last_click: None,
            button: Button::None,
            mods: Default::default(),
            preedit: String::new(),
            wheel_delta: 0.,
            family: String::new(),
        }
    }
    pub fn model(&self) -> ModelRc<Image> {
        self.rows.clone().into()
    }
    /// Retained derived cache payload for this view, not its terminal or process memory.
    pub fn render_cache_stats(&self) -> CacheStats {
        self.renderer.cache_stats()
    }
    pub fn set_attached(&mut self, attached: bool) {
        if self.attached == attached {
            return;
        }
        self.attached = attached;
        self.redraw = true;
        if !attached {
            self.focus(false);
            let mut term = self.terminal.lock().unwrap();
            if term.view_epoch() == self.epoch {
                term.detach(core::HistoryPool::shared());
            }
            drop(term);
            self.rows.set_vec(Vec::new());
            self.renderer.clear_caches();
        } else {
            self.epoch = self.terminal.lock().unwrap().attach();
            self.present_before_fit = true;
        }
    }
    pub fn focus(&mut self, focused: bool) {
        if self.focused != focused {
            self.ime_revision = self.ime_revision.wrapping_add(1);
        }
        self.ime_area.set(None);
        self.focused = focused;
        let mut term = self.terminal.lock().unwrap();
        if term.view_epoch() == self.epoch {
            term.set_active(focused && self.attached && self.window_active);
        }
        drop(term);
        if !focused {
            self.preedit.clear();
            self.button = Button::None;
            self.anchor = None;
            self.mods = Default::default();
        }
        self.redraw = true;
    }
    pub fn is_focused(&self) -> bool {
        self.focused && self.window_active && self.current()
    }
    /// Synchronize held pointer/keyboard modifiers (Shift/Ctrl/Alt) with the
    /// host window's current modifiers so drag/selection and mouse reports use
    /// the current state even when no key event reaches the terminal.
    pub fn set_modifiers(&mut self, mods: Modifiers) {
        self.mods = mods;
    }
    /// Current IME/focus revision; changes whenever focus or window activation
    /// changes so stale preedit/commit events can be rejected.
    pub fn ime_revision(&self) -> u64 {
        self.ime_revision
    }
    pub fn window_focus(&mut self, active: bool) {
        if self.window_active != active {
            self.ime_revision = self.ime_revision.wrapping_add(1);
        }
        self.window_active = active;
        self.focus(self.focused);
        if !active {
            self.preedit.clear();
            self.anchor = None;
            self.button = Button::None;
        }
    }
    pub fn view_epoch(&self) -> u64 {
        self.epoch
    }
    pub fn update_preedit(&mut self, text: &str) {
        if self.is_focused() {
            self.preedit = text.into();
        }
    }
    pub fn commit_ime(&mut self, text: &str) {
        self.preedit.clear();
        if self.is_focused() {
            self.write(text.as_bytes().to_vec());
        }
    }
    fn current(&self) -> bool {
        self.attached && self.terminal.lock().unwrap().view_epoch() == self.epoch
    }
    pub fn set_theme(&mut self, theme: Theme) {
        if self.current() {
            self.terminal.lock().unwrap().set_palette(
                theme.ansi,
                theme.foreground,
                theme.background,
                theme.cursor,
            );
        }
        self.renderer.theme = theme;
        self.redraw = true;
    }
    pub fn set_font(&mut self, family: &str, size: f32) {
        self.family = family.into();
        self.renderer.configure(family, size, self.renderer.scale);
        self.redraw = true;
    }
    /// Upstream cell-height factor relative to font pixel size.
    pub const BASE_LINE_HEIGHT_FACTOR: f32 = 1.38;
    /// Set the cell-height ratio relative to the upstream default (1.0 = unchanged).
    /// Changing it reconfigures glyph metrics and marks every row for redraw.
    pub fn set_line_height_ratio(&mut self, ratio: f32) {
        let ratio = if ratio.is_finite() {
            ratio.clamp(0.5, 4.0)
        } else {
            1.0
        };
        let factor = Self::BASE_LINE_HEIGHT_FACTOR * ratio;
        if (self.renderer.line_height - factor).abs() > 0.001 {
            self.renderer.set_line_height(factor);
            self.redraw = true;
        }
    }
    pub fn line_height_ratio(&self) -> f32 {
        self.renderer.line_height / Self::BASE_LINE_HEIGHT_FACTOR
    }
    pub fn font_family(&self) -> &str {
        &self.family
    }
    pub fn font_size(&self) -> f32 {
        self.renderer.font_size
    }
    pub fn cell_size(&self) -> (f32, f32) {
        (
            self.renderer.cell_width as f32 / self.renderer.scale,
            self.renderer.cell_height as f32 / self.renderer.scale,
        )
    }
    pub fn cursor_position(&self) -> (i32, i32) {
        self.last_cursor
            .map_or((0, 0), |c| (c.col as i32, c.row as i32))
    }
    pub fn history(&self) -> (usize, usize) {
        let t = self.terminal.lock().unwrap();
        (t.history_lines(), t.offset())
    }
    pub fn scroll_to(&mut self, fraction: f32) {
        let mut t = self.terminal.lock().unwrap();
        if !self.attached || t.view_epoch() != self.epoch {
            return;
        }
        let delta = (fraction * t.history_lines() as f32).round() as i32 - t.offset() as i32;
        t.scroll(delta);
    }
    pub fn fit(&mut self, width: f32, height: f32, scale: f32) {
        if !self.attached {
            return;
        }
        let mut term = self.terminal.lock().unwrap();
        if term.view_epoch() != self.epoch {
            return;
        }
        // Keep validation and geometry under one lock in the common case.
        // DPI shaping stays unlocked; the commit helper rechecks the epoch afterward.
        if self.renderer.scale != scale {
            drop(term);
            self.renderer
                .configure(&self.family, self.renderer.font_size, scale);
            self.redraw = true;
            term = self.terminal.lock().unwrap();
        }
        // First present the original viewport at the current DPI, then allow geometry changes.
        if self.present_before_fit || width <= 8. || height <= 0. {
            return;
        }
        let (cw, ch) = self.cell_size();
        let size = TerminalSize::new(
            ((width - 8.) / cw).floor() as u16,
            (height / ch).floor() as u16,
        );
        if apply_fit_geometry(
            &mut term,
            self.epoch,
            (
                self.renderer.cell_width as u16,
                self.renderer.cell_height as u16,
            ),
            size,
        ) {
            drop(term);
            (self.sink)(Action::Resize(size));
        }
    }
    /// Call on the UI thread. Unchanged rows retain their Image allocation.
    pub fn refresh(&mut self) -> usize {
        if !self.attached {
            return 0;
        }
        let mut term = self.terminal.lock().unwrap();
        if term.view_epoch() != self.epoch {
            return 0;
        }
        term.flush_expired_sync();
        if term.sync_deadline().is_some() {
            return 0;
        }
        let cursor = term.cursor();
        let toggle = self.focused
            && cursor.is_some_and(|c| c.blinking)
            && self.blink_at.elapsed() >= Duration::from_millis(530);
        if !self.redraw && !toggle && !term.is_dirty(self.revision) {
            return 0;
        }
        let mut dirty = if term.is_dirty(self.revision) {
            term.damaged_rows()
        } else {
            Vec::new()
        };
        self.revision = term.revision();
        let count = usize::from(term.size().rows());
        if std::mem::take(&mut self.redraw) || self.rows.row_count() != count {
            dirty = (0..count).collect();
            if self.rows.row_count() != count {
                self.rows.set_vec(vec![Image::default(); count]);
            }
        }
        if toggle {
            self.blink = !self.blink;
            self.blink_at = Instant::now();
        }
        if self.last_cursor != cursor || toggle {
            dirty.extend(
                self.last_cursor
                    .into_iter()
                    .chain(cursor)
                    .map(|c| c.row)
                    .filter(|r| *r < count),
            );
            dirty.sort_unstable();
            dirty.dedup();
        }
        self.last_cursor = cursor;
        self.present_before_fit = false;
        let updates: Vec<_> = dirty.into_iter().map(|y| (y, term.row(y))).collect();
        drop(term);
        let n = updates.len();
        for (y, cells) in updates {
            let cur = cursor
                .filter(|c| c.row == y && (!self.focused || !c.blinking || self.blink))
                .map(|mut c| {
                    // Product parity with old xterm.js cursorInactiveStyle = "outline".
                    if !self.focused {
                        c.kind = core::CursorKind::Hollow;
                    }
                    c
                });
            self.rows.set_row_data(y, self.renderer.row(&cells, cur));
        }
        n
    }
    fn write(&mut self, data: Vec<u8>) {
        if !data.is_empty() {
            self.terminal.lock().unwrap().scroll_bottom();
            (self.sink)(Action::Write(data));
        }
    }
    pub fn key(&mut self, key: Key, m: Modifiers) {
        if !self.is_focused() || !self.preedit.is_empty() {
            return;
        }
        let normalized = match &key {
            Key::Text(s) => Key::Text(s.to_ascii_lowercase()),
            key => key.clone(),
        };
        let shortcut = self
            .shortcuts
            .iter()
            .find(|(k, mods, _)| *k == normalized && *mods == m)
            .map(|b| b.2);
        if let Some(s) = shortcut
            && (s != Shortcut::Copy || self.terminal.lock().unwrap().selection().is_some())
        {
            self.action(s);
            return;
        }
        let data = self.terminal.lock().unwrap().key(key, m);
        self.write(data);
    }
    pub fn action(&mut self, s: Shortcut) {
        if !self.current() {
            return;
        }
        match s {
            Shortcut::Copy => {
                let selected = self.terminal.lock().unwrap().selection();
                if let Some(text) = selected
                    && self.copy_text(text)
                {
                    self.terminal.lock().unwrap().clear_selection();
                }
            }
            Shortcut::Paste => match self.clipboard.read() {
                Ok(text) if text.is_empty() => {}
                Ok(text) => {
                    let mut t = self.terminal.lock().unwrap();
                    t.clear_selection();
                    let data = t.paste(&text);
                    drop(t);
                    self.write(data);
                }
                Err(e) => (self.sink)(Action::Error(e.to_string())),
            },
            Shortcut::SelectAll => self.terminal.lock().unwrap().select_all(),
            Shortcut::Clear => self.terminal.lock().unwrap().clear(),
            _ => (self.sink)(Action::Shortcut(s)),
        }
    }
    pub fn copy_text(&mut self, text: String) -> bool {
        if !self.current() {
            return false;
        }
        if let Err(e) = self.clipboard.write(text) {
            (self.sink)(Action::Error(e.to_string()));
            false
        } else {
            true
        }
    }
    fn cell(&self, x: f32, y: f32) -> (u16, u16) {
        let (w, h) = self.cell_size();
        let size = self.terminal.lock().unwrap().size();
        (
            ((x.max(0.0) / w.max(1.0)) as u16).min(size.cols().saturating_sub(1)),
            ((y.max(0.0) / h.max(1.0)) as u16).min(size.rows().saturating_sub(1)),
        )
    }
    fn is_word_cell(cell: &core::Cell) -> bool {
        let mut chars = cell.text.chars();
        let Some(ch) = chars.next() else {
            return false;
        };
        if ch.is_whitespace() {
            return false;
        }
        ch.is_alphanumeric()
            || matches!(ch, '_' | '-' | '.' | '/' | '\\' | ':' | '~' | '@' | '+')
            || !ch.is_ascii()
    }
    fn word_bounds(&self, pos: (u16, u16)) -> ((u16, u16), (u16, u16)) {
        let term = self.terminal.lock().unwrap();
        let row_idx = usize::from(pos.1);
        let row = term.row(row_idx);
        let cols = row.len();
        if cols == 0 {
            return (pos, pos);
        }
        let col = usize::from(pos.0).min(cols - 1);
        let target_word = Self::is_word_cell(&row[col]);
        let mut start = col;
        while start > 0 && Self::is_word_cell(&row[start - 1]) == target_word {
            if !target_word && row[start - 1].text.trim().is_empty() != row[col].text.trim().is_empty() {
                break;
            }
            start -= 1;
        }
        let mut end = col;
        while end + 1 < cols && Self::is_word_cell(&row[end + 1]) == target_word {
            if !target_word && row[end + 1].text.trim().is_empty() != row[col].text.trim().is_empty() {
                break;
            }
            end += 1;
        }
        ((start as u16, pos.1), (end as u16, pos.1))
    }
    pub fn set_clipboard(&mut self, provider: impl ClipboardProvider + 'static) {
        self.clipboard = Box::new(provider);
    }
    pub fn pointer(&mut self, x: f32, y: f32, action: MouseAction, button: Button, m: Modifiers) {
        if !self.current() || (action == MouseAction::Release && self.button == Button::None) {
            return;
        }
        let pos = self.cell(x, y);
        self.mods = m;
        if action == MouseAction::Press {
            self.button = button;
        }
        let button = if matches!(action, MouseAction::Move | MouseAction::Release)
            && self.button != Button::None
        {
            self.button
        } else {
            button
        };
        let reported = self.terminal.lock().unwrap().mouse_input(MouseInput {
            col: pos.0,
            row: pos.1,
            action,
            button,
            modifiers: m,
        });
        if let Some(data) = reported {
            if !data.is_empty() {
                (self.sink)(Action::Write(data));
            }
        } else {
            match (action, button) {
                (MouseAction::Press, Button::Left) => {
                    let now = Instant::now();
                    let clicks = match self.last_click {
                        Some((prev_t, prev_pos, count))
                            if now.duration_since(prev_t) <= Duration::from_millis(420)
                                && prev_pos.1 == pos.1
                                && prev_pos.0.abs_diff(pos.0) <= 1 =>
                        {
                            if count >= 3 { 1 } else { count + 1 }
                        }
                        _ => 1,
                    };
                    self.last_click = Some((now, pos, clicks));
                    self.dragged = false;
                    if clicks == 2 {
                        let (a, b) = self.word_bounds(pos);
                        self.anchor = None;
                        self.terminal.lock().unwrap().select(a, b);
                    } else if clicks == 3 {
                        let cols = self.terminal.lock().unwrap().size().cols().saturating_sub(1);
                        self.anchor = None;
                        self.terminal.lock().unwrap().select((0, pos.1), (cols, pos.1));
                    } else {
                        self.anchor = Some(pos);
                        self.terminal.lock().unwrap().clear_selection();
                    }
                }
                (MouseAction::Move, Button::Left) => {
                    if let Some(a) = self.anchor
                        && a != pos
                    {
                        self.dragged = true;
                        self.terminal.lock().unwrap().select(a, pos);
                    }
                }
                (MouseAction::Release, Button::Left) if self.dragged => {
                    if let Some(a) = self.anchor {
                        self.terminal.lock().unwrap().select(a, pos);
                    }
                }
                (MouseAction::Release, Button::Right) => (self.sink)(Action::ContextMenu(x, y)),
                (MouseAction::WheelUp, _) => {
                    let alt_bytes = {
                        let mut term = self.terminal.lock().unwrap();
                        if term.alternate() {
                            let mut seq = Vec::new();
                            for _ in 0..3 {
                                seq.extend_from_slice(&term.key(Key::Up, Modifiers::default()));
                            }
                            Some(seq)
                        } else {
                            term.scroll(3);
                            None
                        }
                    };
                    if let Some(bytes) = alt_bytes {
                        if !bytes.is_empty() {
                            (self.sink)(Action::Write(bytes));
                        }
                    }
                }
                (MouseAction::WheelDown, _) => {
                    let alt_bytes = {
                        let mut term = self.terminal.lock().unwrap();
                        if term.alternate() {
                            let mut seq = Vec::new();
                            for _ in 0..3 {
                                seq.extend_from_slice(&term.key(Key::Down, Modifiers::default()));
                            }
                            Some(seq)
                        } else {
                            term.scroll(-3);
                            None
                        }
                    };
                    if let Some(bytes) = alt_bytes {
                        if !bytes.is_empty() {
                            (self.sink)(Action::Write(bytes));
                        }
                    }
                }
                _ => {}
            }
        }
        if action == MouseAction::Release {
            self.button = Button::None;
            self.anchor = None;
            self.dragged = false;
        }
    }
    pub fn motion(&mut self, x: f32, y: f32) {
        self.pointer(x, y, MouseAction::Move, self.button, self.mods);
    }
    pub fn wheel(&mut self, x: f32, y: f32, delta: f32, m: Modifiers) {
        if delta == 0. {
            return;
        }
        if let Some((_, _, shortcut)) = self
            .wheel_shortcuts
            .iter()
            .copied()
            .find(|(up, mods, _)| *mods == m && *up == (delta > 0.))
        {
            self.wheel_delta += delta;
            while self.wheel_delta.abs() >= 32. {
                self.wheel_delta -= self.wheel_delta.signum() * 32.;
                self.action(shortcut);
            }
        } else {
            self.pointer(
                x,
                y,
                if delta > 0. {
                    MouseAction::WheelUp
                } else {
                    MouseAction::WheelDown
                },
                Button::None,
                m,
            );
        }
    }
}
impl Drop for TerminalBinding {
    fn drop(&mut self) {
        if self.attached {
            let mut term = self.terminal.lock().unwrap();
            if term.view_epoch() == self.epoch {
                term.detach(core::HistoryPool::shared());
            }
        }
    }
}

fn apply_fit_geometry(
    term: &mut Terminal,
    epoch: u64,
    pixels: (u16, u16),
    size: TerminalSize,
) -> bool {
    if term.view_epoch() != epoch {
        return false;
    }
    term.set_cell_pixels(pixels.0, pixels.1);
    if term.size() != size {
        term.resize(size);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn first_frame_uses_current_dpi_without_resizing_the_restored_viewport() {
        fn first_frame(
            view: &mut TerminalBinding,
            terminal: &Arc<Mutex<Terminal>>,
            scale: f32,
            layout: (f32, f32),
        ) {
            let before = {
                let t = terminal.lock().unwrap();
                (
                    t.size(),
                    t.offset(),
                    t.selection(),
                    t.history_lines(),
                    t.row(0),
                )
            };
            let mut reference = render::Renderer::new();
            reference.configure(crate::fonts::BUNDLED_FONT_FAMILY, view.font_size(), scale);
            reference.theme = view.renderer.theme.clone();
            let expected = reference.row(&before.4, None).to_rgba8().unwrap();
            view.fit(layout.0, layout.1, scale);
            assert!(
                view.present_before_fit,
                "first viewport must still await presentation"
            );
            view.refresh();
            let image = view.model().row_data(0).unwrap().to_rgba8().unwrap();
            assert_eq!(
                image.height(),
                expected.height(),
                "first frame raster height at scale {scale}"
            );
            assert_eq!(
                image.width(),
                expected.width(),
                "first frame raster width at scale {scale}"
            );
            assert_eq!(
                image.as_bytes(),
                expected.as_bytes(),
                "first frame pixels at scale {scale}"
            );
            let t = terminal.lock().unwrap();
            assert_eq!(
                before,
                (
                    t.size(),
                    t.offset(),
                    t.selection(),
                    t.history_lines(),
                    t.row(0)
                ),
                "DPI preparation must not fit/reflow the first viewport"
            );
        }
        for scale in [1., 1.25, 1.5, 2.] {
            for size in [13., 22.] {
                for surface in ["light", "iceGlass"] {
                    let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(32, 4))));
                    {
                        let mut t = terminal.lock().unwrap();
                        t.feed("Latin á 中文 \x1b[1;3mBI\x1b[0m\r\n".repeat(20).as_bytes());
                        t.scroll(4);
                        t.select((0, 0), (8, 1));
                    }
                    let resizes = Rc::new(RefCell::new(Vec::new()));
                    let events = resizes.clone();
                    let mut view = TerminalBinding::attach(terminal.clone(), move |action| {
                        if let Action::Resize(size) = action {
                            events.borrow_mut().push(size);
                        }
                    });
                    view.set_font(crate::fonts::BUNDLED_FONT_FAMILY, size);
                    view.set_theme(Theme::fstty(surface, "default"));
                    first_frame(&mut view, &terminal, scale, (0., 0.));
                    assert!(resizes.borrow().is_empty());
                    view.set_attached(false);
                    view.set_attached(true);
                    let next_scale = if scale == 2. { 1.25 } else { 2. };
                    first_frame(&mut view, &terminal, next_scale, (920., 480.));
                    assert!(resizes.borrow().is_empty());
                    view.fit(920., 480., next_scale);
                    assert_eq!(
                        resizes.borrow().len(),
                        1,
                        "normal fit must resume after the first frame"
                    );
                    assert_eq!(terminal.lock().unwrap().size(), resizes.borrow()[0]);
                }
            }
        }
    }
    #[test]
    fn detached_caches_are_released_and_rebinding_keeps_pixels_and_screen() {
        use slint::Model;
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(24, 3))));
        terminal
            .lock()
            .unwrap()
            .feed("line 中文\r\n".repeat(20).as_bytes());
        {
            let mut t = terminal.lock().unwrap();
            t.scroll(4);
            t.select((0, 0), (8, 1));
        }
        let mut view = TerminalBinding::attach(terminal.clone(), |_| {});
        view.refresh();
        let before: Vec<_> = (0..view.model().row_count())
            .map(|i| {
                view.model()
                    .row_data(i)
                    .unwrap()
                    .to_rgba8()
                    .unwrap()
                    .as_bytes()
                    .to_vec()
            })
            .collect();
        let snapshot = {
            let t = terminal.lock().unwrap();
            (t.offset(), t.selection(), t.history_lines())
        };
        assert!(view.render_cache_stats().raster_payload_bytes > 0);
        view.set_attached(false);
        assert_eq!(view.model().row_count(), 0);
        assert_eq!(view.render_cache_stats(), CacheStats::default());
        assert_eq!(view.refresh(), 0);
        view.set_attached(true);
        view.refresh();
        let after: Vec<_> = (0..view.model().row_count())
            .map(|i| {
                view.model()
                    .row_data(i)
                    .unwrap()
                    .to_rgba8()
                    .unwrap()
                    .as_bytes()
                    .to_vec()
            })
            .collect();
        assert_eq!(before, after);
        {
            let t = terminal.lock().unwrap();
            assert_eq!(snapshot, (t.offset(), t.selection(), t.history_lines()));
        }
        let mut current = TerminalBinding::attach(terminal.clone(), |_| {});
        current.refresh();
        let warm = current.render_cache_stats();
        assert!(warm.raster_payload_bytes > 0);
        view.set_attached(false);
        drop(view);
        assert_eq!(current.render_cache_stats(), warm);
        assert!(current.current());
    }
    use super::*;
    use std::{cell::RefCell, io};

    #[test]
    fn binding_attach_detach_and_drop_keep_a_host_selected_history_pool() {
        let pool = core::HistoryPool::new(8 << 10, 16 << 10);
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(20, 3))));
        {
            let mut t = terminal.lock().unwrap();
            t.set_history_pool(pool.clone());
            t.feed("line\r\n".repeat(100).as_bytes());
        }
        let bytes = pool.reserved_bytes();
        assert!(bytes > 0 && bytes <= 8 << 10);
        let mut first = TerminalBinding::attach(terminal.clone(), |_| {});
        first.set_attached(false);
        first.set_attached(true);
        assert_eq!(pool.reserved_bytes(), bytes);
        let second = TerminalBinding::attach(terminal.clone(), |_| {});
        drop(first); // A stale view cannot replace or release the current view's pool.
        assert_eq!(pool.reserved_bytes(), bytes);
        drop(second);
        assert_eq!(pool.reserved_bytes(), bytes);
        drop(terminal);
        assert_eq!(pool.reserved_bytes(), 0);
    }
    struct BusyClipboard;
    #[cfg(windows)]
    #[test]
    fn system_clipboard_busy_reports_failure_without_changing_contents() {
        use windows_sys::Win32::System::DataExchange::{CloseClipboard, OpenClipboard};
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            // Own the real clipboard on a different thread. Do not empty or modify it.
            let opened = unsafe {
                OpenClipboard(windows_sys::Win32::UI::WindowsAndMessaging::GetDesktopWindow())
            } != 0;
            ready_tx.send(opened).unwrap();
            if opened {
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                unsafe { CloseClipboard() };
            }
        });
        assert!(
            ready_rx.recv().unwrap(),
            "clipboard already owned outside this test"
        );
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(20, 3))));
        let actions = Rc::new(RefCell::new(Vec::new()));
        let capture = actions.clone();
        let mut view = TerminalBinding::attach(terminal, move |a| capture.borrow_mut().push(a));
        view.focus(true);
        view.action(Shortcut::Paste);
        view.key(Key::Enter, Modifiers::default());
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert!(matches!(&actions.borrow()[..],[Action::Error(_),Action::Write(b)] if b==b"\r"));
    }
    impl ClipboardProvider for BusyClipboard {
        fn read(&mut self) -> io::Result<String> {
            Err(io::ErrorKind::WouldBlock.into())
        }
        fn write(&mut self, _: String) -> io::Result<()> {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }
    #[test]
    fn reattach_revokes_old_view_and_busy_clipboard_keeps_shell_usable() {
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(20, 3))));
        let mut old = TerminalBinding::attach(terminal.clone(), |_| panic!("stale input"));
        old.focus(true);
        terminal.lock().unwrap().feed("中文".as_bytes());
        let actions = Rc::new(RefCell::new(Vec::new()));
        let capture = actions.clone();
        let mut current =
            TerminalBinding::attach(terminal.clone(), move |a| capture.borrow_mut().push(a));
        current.focus(true);
        current.update_preedit("zhongwen");
        current.window_focus(false);
        current.commit_ime("中");
        assert!(current.preedit.is_empty());
        assert!(actions.borrow().is_empty());
        current.window_focus(true);
        old.action(Shortcut::Clear);
        old.key(Key::Enter, Modifiers::default());
        assert_eq!(old.refresh(), 0);
        drop(old);
        assert!(current.is_focused());
        current.set_clipboard(BusyClipboard);
        current.action(Shortcut::Paste);
        current.key(
            Key::Text("c".into()),
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
        );
        assert!(matches!(&actions.borrow()[..],[Action::Error(_),Action::Write(b)] if b==b"\x03"));
        assert_eq!(current.refresh(), 3);
        current.set_attached(false);
        terminal.lock().unwrap().feed(b"ok");
        assert_eq!(current.refresh(), 0);
        current.set_attached(true);
        current.fit(600., 400., 1.5);
        assert_eq!(current.refresh(), 3);
        assert_eq!(terminal.lock().unwrap().row(0)[0].text, "中");
        current.fit(600., 400., 1.5);
        assert!(matches!(actions.borrow().last(), Some(Action::Resize(_))));
    }
    #[test]
    fn typing_at_bottom_does_not_redraw_the_entire_viewport() {
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(160, 48))));
        let mut view = TerminalBinding::attach(terminal.clone(), |_| {});
        view.focus(true);
        assert_eq!(view.refresh(), 48);
        view.key(Key::Text("X".into()), Modifiers::default());
        assert_eq!(view.refresh(), 0);
        terminal.lock().unwrap().feed(b"X");
        assert_eq!(view.refresh(), 1);
    }
    #[test]
    fn synchronized_output_suppresses_even_forced_redraw_until_end() {
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(16, 3))));
        let mut view = TerminalBinding::attach(terminal.clone(), |_| {});
        terminal.lock().unwrap().feed(b"\x1b[?2026hhello");
        view.set_theme(Theme::fstty("iceGlass", "default"));
        assert_eq!(view.refresh(), 0);
        terminal.lock().unwrap().feed(b"\x1b[?2026l");
        assert_eq!(view.refresh(), 3);
        for scale in [1., 1.25, 1.5, 2.] {
            view.fit(800., 600., scale);
            let (w, h) = view.cell_size();
            assert_eq!(view.cell(w * 5.5, h * 2.5), (5, 2));
            assert!(view.refresh() > 0);
        }
    }
    #[test]
    fn a_previously_checked_epoch_cannot_commit_geometry_to_a_replacement() {
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(16, 3))));
        let old = TerminalBinding::attach(terminal.clone(), |_| {});
        assert!(old.current());
        let _replacement = TerminalBinding::attach(terminal.clone(), |_| {});
        let (changed, before, after, pixels_preserved) = {
            let mut t = terminal.lock().unwrap();
            t.set_cell_pixels(9, 17);
            t.feed(b"saved output");
            let before = (
                t.size(),
                t.row(0),
                t.history_lines(),
                t.offset(),
                t.selection(),
            );
            let changed =
                apply_fit_geometry(&mut t, old.epoch, (99, 88), TerminalSize::new(80, 10));
            let after = (
                t.size(),
                t.row(0),
                t.history_lines(),
                t.offset(),
                t.selection(),
            );
            t.feed(b"\x1b[14t");
            let pixels=t.drain_events().any(|event|matches!(event,slint_term_core::TerminalEvent::Write(bytes) if bytes==b"\x1b[4;51;144t"));
            (changed, before, after, pixels)
        };
        assert!(!changed, "a replacement view was resized by the old epoch");
        assert_eq!(before, after);
        assert!(pixels_preserved);
    }
    #[test]
    fn repeated_fit_reconciles_external_resize_and_releases_the_screen_before_callback() {
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(16, 3))));
        let events = Rc::new(RefCell::new(Vec::new()));
        let saved = events.clone();
        let screen = terminal.clone();
        let mut view = TerminalBinding::attach(terminal.clone(), move |action| {
            if let Action::Resize(size) = action {
                let observed = screen.try_lock().ok().map(|t| t.size());
                saved.borrow_mut().push((size, observed));
            }
        });
        view.refresh();
        let (cw, ch) = view.cell_size();
        let layout = (8. + 24.25 * cw, 6.25 * ch);
        view.fit(layout.0, layout.1, 1.);
        view.fit(layout.0, layout.1, 1.);
        let expected_event = (TerminalSize::new(24, 6), Some(TerminalSize::new(24, 6)));
        assert_eq!(&*events.borrow(), &[expected_event]);
        terminal.lock().unwrap().resize(TerminalSize::new(10, 3));
        view.fit(layout.0, layout.1, 1.);
        assert_eq!(&*events.borrow(), &[expected_event, expected_event]);
        view.set_font("", 20.);
        let (cw, ch) = view.cell_size();
        view.fit(8. + 24.25 * cw, 6.25 * ch, 1.);
        assert_eq!(events.borrow().len(), 2);
        let expected = format!(
            "\x1b[4;{};{}t",
            6 * view.renderer.cell_height,
            24 * view.renderer.cell_width
        )
        .into_bytes();
        let pixels_updated = {
            let mut t = terminal.lock().unwrap();
            t.feed(b"\x1b[14t");
            let found=t.drain_events().any(|event|matches!(event,slint_term_core::TerminalEvent::Write(bytes) if bytes==expected));
            drop(t);
            found
        };
        assert!(pixels_updated);
    }
}
