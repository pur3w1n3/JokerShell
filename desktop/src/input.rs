//! Unified per-window winit event dispatcher.
//!
//! Slint's winit backend keeps a single `window_event_filter` per window and
//! replaces it on every `on_winit_window_event` call. Installing the terminal
//! input bridge and the drag/drop bridge separately therefore made the second
//! registration overwrite the first (ordinary builds lost all keyboard/IME
//! input after `install_os_drag_drop`). This module installs ONE filter that
//! handles keyboard, IME, focus and file drag/drop for a window.
//!
//! The keyboard/IME encoding mirrors `slint-term`'s `install_window_input_with_host`
//! (same `HostInputEvent` contract) so the host callback and terminal binding
//! semantics stay unchanged.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use jsh_terminal_view::{
    HostInputEvent, InputDisposition, Key, Modifiers, TerminalBinding,
};
use slint::winit_030::{
    EventResult, WinitWindowAccessor,
    winit::{
        event::{ElementState, Ime, WindowEvent},
        keyboard::{Key as NativeKey, ModifiersState, NamedKey, PhysicalKey},
    },
};

/// Window geometry changes delivered through the unified filter (physical pixels).
#[derive(Clone, Copy, Debug)]
pub enum WindowGeometryEvent {
    Moved { x: i32, y: i32 },
    Resized { width: u32, height: u32 },
}

/// OS drag/drop events delivered through the unified window filter so that it
/// shares the single registration with keyboard/IME/focus handling.
#[derive(Clone, Debug)]
pub enum WindowDropEvent {
    CursorMoved { x: f32, y: f32 },
    HoveredFile { pos: Option<(f32, f32)> },
    HoveredFileCancelled,
    DroppedFile {
        path: PathBuf,
        pos: Option<(f32, f32)>,
    },
}

/// Query the real OS cursor position in client logical coordinates without
/// moving the mouse or changing focus. Windows OLE drag events do not carry
/// coordinates, so HoveredFile/DroppedFile consult the pointer directly.
#[cfg(target_os = "windows")]
pub fn query_cursor_pos_logical(window: &slint::Window) -> Option<(f32, f32)> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let hwnd = window
        .with_winit_window(|w| {
            let handle = w.window_handle().ok()?;
            match handle.as_raw() {
                RawWindowHandle::Win32(h) => Some(h.hwnd.get() as *mut std::ffi::c_void),
                _ => None,
            }
        })
        .flatten()?;
    if hwnd.is_null() {
        return None;
    }
    let mut pt = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut pt) } == 0 {
        return None;
    }
    if unsafe { ScreenToClient(hwnd, &mut pt) } == 0 {
        return None;
    }
    let scale = window.scale_factor().max(0.1);
    Some((pt.x as f32 / scale, pt.y as f32 / scale))
}

#[cfg(not(target_os = "windows"))]
pub fn query_cursor_pos_logical(_window: &slint::Window) -> Option<(f32, f32)> {
    None
}

enum ImeTarget {
    View {
        binding: std::rc::Weak<RefCell<TerminalBinding>>,
        epoch: u64,
        ime_rev: u64,
    },
    Ui,
    Blocked,
}

impl ImeTarget {
    fn capture(selected: Option<&Rc<RefCell<TerminalBinding>>>) -> Self {
        let Some(selected) = selected else {
            return Self::Ui;
        };
        let Ok(view) = selected.try_borrow() else {
            return Self::Blocked;
        };
        if !view.is_focused() {
            return Self::Ui;
        }
        Self::View {
            binding: Rc::downgrade(selected),
            epoch: view.view_epoch(),
            ime_rev: view.ime_revision(),
        }
    }

    fn valid(&self, selected: Option<&Rc<RefCell<TerminalBinding>>>) -> bool {
        match self {
            Self::View {
                binding,
                epoch,
                ime_rev,
            } => binding
                .upgrade()
                .zip(selected)
                .is_some_and(|(owner, selected)| {
                    Rc::ptr_eq(&owner, selected)
                        && owner.try_borrow().ok().is_some_and(|v| {
                            v.view_epoch() == *epoch
                                && v.ime_revision() == *ime_rev
                                && v.is_focused()
                        })
                }),
            Self::Ui => selected.is_none_or(|v| {
                v.try_borrow().ok().is_some_and(|v| !v.is_focused())
            }),
            Self::Blocked => false,
        }
    }

    fn clear(&self) {
        if let Self::View {
            binding,
            epoch,
            ime_rev,
        } = self
        {
            if let Some(view) = binding.upgrade() {
                if let Ok(mut view) = view.try_borrow_mut() {
                    if view.view_epoch() == *epoch && view.ime_revision() == *ime_rev {
                        view.preedit.clear();
                    }
                }
            }
        }
    }
}

struct ImeInput {
    composing: bool,
    enabled: bool,
    target: Option<ImeTarget>,
}

impl Default for ImeInput {
    fn default() -> Self {
        Self {
            composing: false,
            enabled: true,
            target: None,
        }
    }
}

impl ImeInput {
    fn reject(&mut self) {
        if let Some(target) = self.target.take() {
            target.clear();
        }
        self.target = Some(ImeTarget::Blocked);
    }

    fn cancel(&mut self) {
        if self.target.is_some() {
            self.reject();
        }
        self.composing = false;
    }

    fn dispatch(
        &mut self,
        selected: Option<&Rc<RefCell<TerminalBinding>>>,
        event: &Ime,
        host: &mut impl FnMut(&HostInputEvent) -> InputDisposition,
    ) -> EventResult {
        match event {
            Ime::Enabled => {
                if let Some(target) = self.target.take() {
                    target.clear();
                }
                self.enabled = true;
                self.composing = false;
                EventResult::Propagate
            }
            Ime::Disabled => {
                self.reject();
                self.enabled = false;
                self.composing = false;
                EventResult::Propagate
            }
            Ime::Preedit(text, _) => {
                if !self.enabled {
                    return EventResult::PreventDefault;
                }
                if self.target.is_none() || (!self.composing && !text.is_empty()) {
                    if let Some(target) = self.target.take() {
                        target.clear();
                    }
                    self.target = Some(ImeTarget::capture(selected));
                }
                self.composing = !text.is_empty();
                if !self
                    .target
                    .as_ref()
                    .is_some_and(|t| t.valid(selected))
                {
                    self.reject();
                    return EventResult::PreventDefault;
                }
                if host(&HostInputEvent::Preedit(text.clone())) == InputDisposition::Consumed {
                    self.reject();
                    return EventResult::PreventDefault;
                }
                if !self
                    .target
                    .as_ref()
                    .is_some_and(|t| t.valid(selected))
                {
                    self.reject();
                    return EventResult::PreventDefault;
                }
                if matches!(self.target, Some(ImeTarget::Ui)) {
                    return EventResult::Propagate;
                }
                if let Some(mut view) = selected.and_then(|v| v.try_borrow_mut().ok()) {
                    view.update_preedit(text);
                } else {
                    self.reject();
                }
                EventResult::PreventDefault
            }
            Ime::Commit(text) => {
                self.composing = false;
                if !self.enabled {
                    return EventResult::PreventDefault;
                }
                let target = self
                    .target
                    .take()
                    .unwrap_or_else(|| ImeTarget::capture(selected));
                if !target.valid(selected) {
                    target.clear();
                    return EventResult::PreventDefault;
                }
                if host(&HostInputEvent::Commit(text.clone())) == InputDisposition::Consumed {
                    target.clear();
                    return EventResult::PreventDefault;
                }
                if !target.valid(selected) {
                    target.clear();
                    return EventResult::PreventDefault;
                }
                if matches!(target, ImeTarget::Ui) {
                    return EventResult::Propagate;
                }
                if let Some(mut view) = selected.and_then(|v| v.try_borrow_mut().ok()) {
                    view.commit_ime(text);
                }
                EventResult::PreventDefault
            }
        }
    }
}

fn dispatch_key(
    selected: Option<&Rc<RefCell<TerminalBinding>>>,
    event: &HostInputEvent,
    host: &mut impl FnMut(&HostInputEvent) -> InputDisposition,
) -> EventResult {
    if host(event) == InputDisposition::Consumed {
        return EventResult::PreventDefault;
    }
    let HostInputEvent::Key {
        key,
        modifiers,
        composing,
        ..
    } = event
    else {
        return EventResult::Propagate;
    };
    let mut view = selected.and_then(|view| view.try_borrow_mut().ok());
    let Some(view) = view.as_mut().filter(|view| view.is_focused()) else {
        return EventResult::Propagate;
    };
    if *composing {
        return EventResult::Propagate;
    }
    view.key(key.clone(), *modifiers);
    EventResult::PreventDefault
}

/// Install the single window event filter for a top-level Slint window.
pub fn install_unified_window_events(
    window: &slint::Window,
    active: impl Fn() -> Option<Rc<RefCell<TerminalBinding>>> + 'static,
    mut host: impl FnMut(&HostInputEvent) -> InputDisposition + 'static,
    mut drop_event: impl FnMut(WindowDropEvent) + 'static,
    mut geometry_event: impl FnMut(WindowGeometryEvent) + 'static,
) {
    let mut modifiers = ModifiersState::empty();
    let mut ime = ImeInput::default();
    window.on_winit_window_event(move |window, event| {
        match event {
            WindowEvent::Moved(pos) => {
                geometry_event(WindowGeometryEvent::Moved { x: pos.x, y: pos.y });
                return EventResult::Propagate;
            }
            WindowEvent::Resized(size) => {
                geometry_event(WindowGeometryEvent::Resized {
                    width: size.width,
                    height: size.height,
                });
                return EventResult::Propagate;
            }
            WindowEvent::ModifiersChanged(m) => {
                modifiers = m.state();
                let mods = Modifiers {
                    ctrl: modifiers.control_key(),
                    shift: modifiers.shift_key(),
                    alt: modifiers.alt_key(),
                };
                if let Some(view) = active() {
                    if let Ok(mut view) = view.try_borrow_mut() {
                        view.set_modifiers(mods);
                    }
                }
                return EventResult::Propagate;
            }
            WindowEvent::CursorMoved { position, .. } => {
                let scale = window.scale_factor().max(0.1);
                drop_event(WindowDropEvent::CursorMoved {
                    x: position.x as f32 / scale,
                    y: position.y as f32 / scale,
                });
                return EventResult::Propagate;
            }
            WindowEvent::HoveredFile(_) => {
                drop_event(WindowDropEvent::HoveredFile {
                    pos: query_cursor_pos_logical(window),
                });
                return EventResult::Propagate;
            }
            WindowEvent::HoveredFileCancelled => {
                drop_event(WindowDropEvent::HoveredFileCancelled);
                return EventResult::Propagate;
            }
            WindowEvent::DroppedFile(path) => {
                drop_event(WindowDropEvent::DroppedFile {
                    path: path.clone(),
                    pos: query_cursor_pos_logical(window),
                });
                return EventResult::Propagate;
            }
            _ => {}
        }
        if !matches!(
            event,
            WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_) | WindowEvent::Focused(_)
        ) {
            return EventResult::Propagate;
        }
        let selected = active();
        if let WindowEvent::Focused(focused) = event {
            let focused = *focused;
            host(&HostInputEvent::Focus(focused));
            if let Some(view) = &selected {
                view.borrow_mut().window_focus(focused);
            }
            if !focused {
                modifiers = ModifiersState::empty();
                ime.cancel();
            }
            return EventResult::Propagate;
        }
        let m = Modifiers {
            ctrl: modifiers.control_key(),
            alt: modifiers.alt_key(),
            shift: modifiers.shift_key(),
        };
        match event {
            WindowEvent::Ime(event) => ime.dispatch(selected.as_ref(), event, &mut host),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if event.state == ElementState::Pressed => {
                let key = match &event.logical_key {
                    NativeKey::Character(s) => Key::Text(s.to_string()),
                    NativeKey::Named(n) => match n {
                        NamedKey::Space => Key::Text(" ".into()),
                        NamedKey::Enter => Key::Enter,
                        NamedKey::Escape => Key::Escape,
                        NamedKey::Backspace => Key::Backspace,
                        NamedKey::Tab => Key::Tab,
                        NamedKey::ArrowUp => Key::Up,
                        NamedKey::ArrowDown => Key::Down,
                        NamedKey::ArrowLeft => Key::Left,
                        NamedKey::ArrowRight => Key::Right,
                        NamedKey::Home => Key::Home,
                        NamedKey::End => Key::End,
                        NamedKey::Delete => Key::Delete,
                        NamedKey::Insert => Key::Insert,
                        NamedKey::PageUp => Key::PageUp,
                        NamedKey::PageDown => Key::PageDown,
                        NamedKey::ContextMenu => Key::Function(10),
                        _ => {
                            let names = [
                                NamedKey::F1,
                                NamedKey::F2,
                                NamedKey::F3,
                                NamedKey::F4,
                                NamedKey::F5,
                                NamedKey::F6,
                                NamedKey::F7,
                                NamedKey::F8,
                                NamedKey::F9,
                                NamedKey::F10,
                                NamedKey::F11,
                                NamedKey::F12,
                            ];
                            let Some(i) = names.iter().position(|k| k == n) else {
                                return EventResult::Propagate;
                            };
                            Key::Function(i as u8 + 1)
                        }
                    },
                    _ => return EventResult::Propagate,
                };
                let input = HostInputEvent::Key {
                    key: key.clone(),
                    physical_code: match event.physical_key {
                        PhysicalKey::Code(code) => Some(format!("{code:?}")),
                        PhysicalKey::Unidentified(_) => None,
                    },
                    meta: modifiers.super_key(),
                    modifiers: m,
                    repeat: event.repeat,
                    composing: ime.composing,
                };
                dispatch_key(selected.as_ref(), &input, &mut host)
            }
            _ => EventResult::Propagate,
        }
    });
}
