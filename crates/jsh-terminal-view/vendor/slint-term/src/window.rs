use super::*;
use slint::winit_030::{
    EventResult, WinitWindowAccessor,
    winit::{
        dpi::{LogicalPosition, LogicalSize},
        event::{ElementState, Ime, WindowEvent},
        keyboard::{Key as NativeKey, ModifiersState, NamedKey, PhysicalKey},
    },
};
use std::cell::RefCell;

#[derive(Clone, Debug)]
pub enum HostInputEvent {
    Key {
        key: Key,
        physical_code: Option<String>,
        meta: bool,
        modifiers: Modifiers,
        repeat: bool,
        composing: bool,
    },
    Preedit(String),
    Commit(String),
    Focus(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputDisposition {
    Continue,
    Consumed,
}

/// Install once per window. The host returns only the binding owning keyboard focus.
pub fn install_window_input(
    window: &slint::Window,
    active: impl Fn() -> Option<Rc<RefCell<TerminalBinding>>> + 'static,
) {
    install_window_input_with_host(window, active, |_| InputDisposition::Continue);
}

/// Host shortcuts and modal input run before terminal encoding, including without an active view.
pub fn install_window_input_with_host(
    window: &slint::Window,
    active: impl Fn() -> Option<Rc<RefCell<TerminalBinding>>> + 'static,
    mut host: impl FnMut(&HostInputEvent) -> InputDisposition + 'static,
) {
    let mut modifiers = ModifiersState::empty();
    let mut ime = ImeInput::default();
    window.on_winit_window_event(move |_, event| {
        if let WindowEvent::ModifiersChanged(m) = event {
            modifiers = m.state();
            if let Some(view) = active()
                && let Ok(mut view) = view.try_borrow_mut()
            {
                view.mods = Modifiers {
                    ctrl: modifiers.control_key(),
                    shift: modifiers.shift_key(),
                    alt: modifiers.alt_key(),
                };
            }
            return EventResult::Propagate;
        }
        if !matches!(
            event,
            WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_) | WindowEvent::Focused(_)
        ) {
            return EventResult::Propagate;
        }
        let selected = active();
        if let WindowEvent::Focused(focused) = event {
            host(&HostInputEvent::Focus(*focused));
            if let Some(view) = &selected {
                view.borrow_mut().window_focus(*focused);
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
enum ImeTarget {
    View {
        binding: std::rc::Weak<RefCell<TerminalBinding>>,
        epoch: u64,
        focus: u64,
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
            epoch: view.epoch,
            focus: view.ime_revision,
        }
    }
    fn valid(&self, selected: Option<&Rc<RefCell<TerminalBinding>>>) -> bool {
        match self {
            Self::View {
                binding,
                epoch,
                focus,
            } => binding
                .upgrade()
                .zip(selected)
                .is_some_and(|(owner, selected)| {
                    Rc::ptr_eq(&owner, selected)
                        && owner.try_borrow().ok().is_some_and(|v| {
                            v.epoch == *epoch && v.ime_revision == *focus && v.is_focused()
                        })
                }),
            Self::Ui => {
                selected.is_none_or(|v| v.try_borrow().ok().is_some_and(|v| !v.is_focused()))
            }
            Self::Blocked => false,
        }
    }
    fn clear(&self) {
        if let Self::View {
            binding,
            epoch,
            focus,
        } = self
            && let Some(view) = binding.upgrade()
            && let Ok(mut view) = view.try_borrow_mut()
            && view.epoch == *epoch
            && view.ime_revision == *focus
        {
            view.preedit.clear();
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
                // An empty Preedit immediately precedes Commit in winit. Keep its target.
                // A subsequent non-empty Preedit starts a new composition after that clear.
                if self.target.is_none() || (!self.composing && !text.is_empty()) {
                    if let Some(target) = self.target.take() {
                        target.clear();
                    }
                    self.target = Some(ImeTarget::capture(selected));
                }
                self.composing = !text.is_empty();
                if !self.target.as_ref().is_some_and(|t| t.valid(selected)) {
                    self.reject();
                    return EventResult::PreventDefault;
                }
                if host(&HostInputEvent::Preedit(text.clone())) == InputDisposition::Consumed {
                    self.reject();
                    return EventResult::PreventDefault;
                }
                if !self.target.as_ref().is_some_and(|t| t.valid(selected)) {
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
pub fn position_ime(window: &slint::Window, view: &TerminalBinding, origin: (f32, f32)) {
    let (w, h) = view.cell_size();
    let (x, y) = view.cursor_position();
    let area = ImeArea {
        enabled: view.is_focused(),
        origin: (
            (origin.0 + x as f32 * w).round() as i32,
            (origin.1 + y as f32 * h).round() as i32,
        ),
        size: (w.ceil() as u32, h.ceil() as u32),
    };
    let old = view.ime_area.get();
    if old == Some(area) {
        return;
    }
    window.with_winit_window(|win| {
        if old.is_none_or(|a| a.enabled != area.enabled) {
            win.set_ime_allowed(area.enabled);
        }
        if area.enabled {
            win.set_ime_cursor_area(
                LogicalPosition::new(area.origin.0, area.origin.1),
                LogicalSize::new(area.size.0, area.size.1),
            );
        }
        view.ime_area.set(Some(area));
    });
}

// Shared by the native window bridge and tests: host gets first refusal, then
// focus/composition checks precede all terminal encoding. No application actions live here.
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
#[cfg(test)]
mod tests {
    fn ime_view() -> (Rc<RefCell<TerminalBinding>>, Rc<RefCell<Vec<Action>>>) {
        let writes = Rc::new(RefCell::new(Vec::new()));
        let sink = writes.clone();
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(20, 3))));
        let view = Rc::new(RefCell::new(TerminalBinding::attach(terminal, move |a| {
            sink.borrow_mut().push(a)
        })));
        view.borrow_mut().focus(true);
        (view, writes)
    }
    #[test]
    fn ime_commit_after_tab_switch_never_writes_to_the_new_terminal() {
        let (first, a) = ime_view();
        let (second, b) = ime_view();
        second.borrow_mut().focus(false);
        let mut ime = ImeInput::default();
        ime.dispatch(
            Some(&first),
            &Ime::Preedit("zhongwen".into(), Some((8, 8))),
            &mut |_| InputDisposition::Continue,
        );
        assert_eq!(first.borrow().preedit, "zhongwen");
        first.borrow_mut().focus(false);
        second.borrow_mut().focus(true);
        ime.dispatch(
            Some(&second),
            &Ime::Preedit(String::new(), None),
            &mut |_| InputDisposition::Continue,
        );
        ime.dispatch(Some(&second), &Ime::Commit("中文".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(a.borrow().is_empty());
        assert!(
            b.borrow().is_empty(),
            "late IME text reached the newly active terminal"
        );
    }
    use super::*;
    #[test]
    fn ime_clear_then_commit_and_commit_without_preedit_keep_utf8_once() {
        let (view, writes) = ime_view();
        let mut ime = ImeInput::default();
        ime.dispatch(Some(&view), &Ime::Enabled, &mut |_| {
            InputDisposition::Continue
        });
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("zhongwen".into(), Some((8, 8))),
            &mut |_| InputDisposition::Continue,
        );
        assert!(ime.composing);
        assert_eq!(view.borrow().preedit, "zhongwen");
        assert!(writes.borrow().is_empty());
        ime.dispatch(Some(&view), &Ime::Preedit(String::new(), None), &mut |_| {
            InputDisposition::Continue
        });
        assert!(!ime.composing);
        assert!(view.borrow().preedit.is_empty());
        ime.dispatch(Some(&view), &Ime::Commit("中文".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(matches!(&writes.borrow()[..],[Action::Write(bytes)] if bytes=="中文".as_bytes()));
        writes.borrow_mut().clear();
        ime.dispatch(Some(&view), &Ime::Commit("é".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(matches!(&writes.borrow()[..],[Action::Write(bytes)] if bytes=="é".as_bytes()));
    }
    #[test]
    fn ime_focus_roundtrip_invalidates_the_same_view_ticket() {
        let (view, writes) = ime_view();
        let mut ime = ImeInput::default();
        for window_focus in [false, true] {
            ime.dispatch(
                Some(&view),
                &Ime::Preedit("old".into(), Some((3, 3))),
                &mut |_| InputDisposition::Continue,
            );
            if window_focus {
                view.borrow_mut().window_focus(false);
                view.borrow_mut().window_focus(true);
            } else {
                view.borrow_mut().focus(false);
                view.borrow_mut().focus(true);
            }
            let mut commits = 0;
            ime.dispatch(Some(&view), &Ime::Preedit(String::new(), None), &mut |_| {
                InputDisposition::Continue
            });
            ime.dispatch(Some(&view), &Ime::Commit("迟到".into()), &mut |event| {
                if matches!(event, HostInputEvent::Commit(_)) {
                    commits += 1;
                }
                InputDisposition::Continue
            });
            assert_eq!(commits, 0);
            assert!(writes.borrow().is_empty());
            assert!(view.borrow().preedit.is_empty());
        }
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("fresh".into(), Some((5, 5))),
            &mut |_| InputDisposition::Continue,
        );
        ime.dispatch(Some(&view), &Ime::Commit("新".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(matches!(&writes.borrow()[..],[Action::Write(bytes)] if bytes=="新".as_bytes()));
    }
    #[test]
    fn ime_detach_or_replacement_never_revives_an_old_composition() {
        let (view, writes) = ime_view();
        let mut ime = ImeInput::default();
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("old".into(), Some((3, 3))),
            &mut |_| InputDisposition::Continue,
        );
        view.borrow_mut().set_attached(false);
        view.borrow_mut().set_attached(true);
        view.borrow_mut().focus(true);
        ime.dispatch(Some(&view), &Ime::Commit("错".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(writes.borrow().is_empty());
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("old".into(), Some((3, 3))),
            &mut |_| InputDisposition::Continue,
        );
        let terminal = view.borrow().terminal.clone();
        let later = Rc::new(RefCell::new(Vec::new()));
        let sink = later.clone();
        let replacement = Rc::new(RefCell::new(TerminalBinding::attach(
            terminal,
            move |action| sink.borrow_mut().push(action),
        )));
        replacement.borrow_mut().focus(true);
        ime.dispatch(Some(&replacement), &Ime::Commit("错".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(later.borrow().is_empty());
        assert!(writes.borrow().is_empty());
    }
    #[test]
    fn ime_host_consumption_remains_consumed_after_recording_or_modal_changes() {
        let (view, writes) = ime_view();
        let mut ime = ImeInput::default();
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("recorded".into(), Some((8, 8))),
            &mut |_| InputDisposition::Consumed,
        );
        ime.dispatch(Some(&view), &Ime::Preedit(String::new(), None), &mut |_| {
            InputDisposition::Continue
        });
        ime.dispatch(
            Some(&view),
            &Ime::Commit("录制后迟到".into()),
            &mut |_| InputDisposition::Continue,
        );
        assert!(writes.borrow().is_empty());
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("pending".into(), Some((7, 7))),
            &mut |_| InputDisposition::Continue,
        );
        ime.dispatch(
            Some(&view),
            &Ime::Commit("被宿主消费".into()),
            &mut |_| InputDisposition::Consumed,
        );
        assert!(view.borrow().preedit.is_empty());
        assert!(writes.borrow().is_empty());
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("pending".into(), Some((7, 7))),
            &mut |_| InputDisposition::Continue,
        );
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("blocked".into(), Some((7, 7))),
            &mut |_| InputDisposition::Consumed,
        );
        assert!(view.borrow().preedit.is_empty());
        ime.dispatch(Some(&view), &Ime::Commit("不转发".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(writes.borrow().is_empty());
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("pending".into(), Some((7, 7))),
            &mut |_| InputDisposition::Continue,
        );
        ime.dispatch(
            Some(&view),
            &Ime::Commit("callback changed focus".into()),
            &mut |_| {
                view.borrow_mut().focus(false);
                view.borrow_mut().focus(true);
                InputDisposition::Continue
            },
        );
        assert!(writes.borrow().is_empty());
    }
    #[test]
    fn ime_disable_and_focus_cancel_clear_only_the_original_owner() {
        let (first, a) = ime_view();
        let (second, b) = ime_view();
        let mut ime = ImeInput::default();
        ime.dispatch(
            Some(&first),
            &Ime::Preedit("old".into(), Some((3, 3))),
            &mut |_| InputDisposition::Continue,
        );
        second.borrow_mut().update_preedit("independent");
        ime.dispatch(Some(&second), &Ime::Disabled, &mut |_| {
            InputDisposition::Continue
        });
        assert!(first.borrow().preedit.is_empty());
        assert_eq!(second.borrow().preedit, "independent");
        ime.dispatch(Some(&second), &Ime::Commit("disabled".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(b.borrow().is_empty());
        ime.dispatch(Some(&second), &Ime::Enabled, &mut |_| {
            InputDisposition::Continue
        });
        ime.dispatch(
            Some(&second),
            &Ime::Preedit("new".into(), Some((3, 3))),
            &mut |_| InputDisposition::Continue,
        );
        ime.dispatch(Some(&second), &Ime::Commit("新".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(matches!(&b.borrow()[..],[Action::Write(bytes)] if bytes=="新".as_bytes()));
        ime.dispatch(
            Some(&first),
            &Ime::Preedit("lost".into(), Some((4, 4))),
            &mut |_| InputDisposition::Continue,
        );
        ime.cancel();
        ime.dispatch(Some(&first), &Ime::Commit("late".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(a.borrow().is_empty());
    }
    #[test]
    fn ime_ui_ownership_weak_references_and_busy_views_cannot_redirect_text() {
        let (view, writes) = ime_view();
        let mut ime = ImeInput::default();
        assert!(matches!(
            ime.dispatch(None, &Ime::Preedit("ui".into(), Some((2, 2))), &mut |_| {
                InputDisposition::Continue
            }),
            EventResult::Propagate
        ));
        assert!(matches!(
            ime.dispatch(Some(&view), &Ime::Commit("ui text".into()), &mut |_| {
                InputDisposition::Continue
            }),
            EventResult::PreventDefault
        ));
        assert!(writes.borrow().is_empty());
        ime.dispatch(None, &Ime::Preedit("ui".into(), Some((2, 2))), &mut |_| {
            InputDisposition::Continue
        });
        ime.dispatch(None, &Ime::Preedit(String::new(), None), &mut |_| {
            InputDisposition::Continue
        });
        assert!(matches!(
            ime.dispatch(None, &Ime::Commit("界面".into()), &mut |_| {
                InputDisposition::Continue
            }),
            EventResult::Propagate
        ));
        let (old, _) = ime_view();
        let weak = Rc::downgrade(&old);
        ime.dispatch(
            Some(&old),
            &Ime::Preedit("old".into(), Some((3, 3))),
            &mut |_| InputDisposition::Continue,
        );
        drop(old);
        assert!(
            weak.upgrade().is_none(),
            "IME ticket kept an obsolete binding alive"
        );
        ime.dispatch(Some(&view), &Ime::Commit("late".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(writes.borrow().is_empty());
        let borrowed = view.borrow_mut();
        ime.dispatch(
            Some(&view),
            &Ime::Preedit("busy".into(), Some((4, 4))),
            &mut |_| InputDisposition::Continue,
        );
        drop(borrowed);
        ime.dispatch(Some(&view), &Ime::Commit("busy late".into()), &mut |_| {
            InputDisposition::Continue
        });
        assert!(writes.borrow().is_empty());
    }
    #[test]
    fn host_consumes_physical_shortcuts_before_shell_and_receives_repeat_and_meta() {
        let actions = Rc::new(RefCell::new(Vec::new()));
        let sink = actions.clone();
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(20, 3))));
        let view = Rc::new(RefCell::new(TerminalBinding::attach(terminal, move |a| {
            sink.borrow_mut().push(a)
        })));
        view.borrow_mut().focus(true);
        let event = HostInputEvent::Key {
            key: Key::Text("+".into()),
            physical_code: Some("Equal".into()),
            meta: true,
            modifiers: Modifiers::default(),
            repeat: true,
            composing: false,
        };
        let mut saw = false;
        assert!(matches!(
            dispatch_key(Some(&view), &event, &mut |e| {
                saw = matches!(e,HostInputEvent::Key {physical_code:Some(code),meta:true,repeat:true,..} if code=="Equal");
                InputDisposition::Consumed
            }),
            EventResult::PreventDefault
        ));
        assert!(saw);
        assert!(actions.borrow().is_empty());
    }
    #[test]
    fn ordinary_keys_pass_but_composition_and_unfocused_views_do_not_send_to_shell() {
        let actions = Rc::new(RefCell::new(Vec::new()));
        let sink = actions.clone();
        let terminal = Arc::new(Mutex::new(Terminal::new(TerminalSize::new(20, 3))));
        let view = Rc::new(RefCell::new(TerminalBinding::attach(terminal, move |a| {
            sink.borrow_mut().push(a)
        })));
        view.borrow_mut().focus(true);
        let event = |composing| HostInputEvent::Key {
            key: Key::Text("q".into()),
            physical_code: Some("KeyQ".into()),
            meta: false,
            modifiers: Modifiers::default(),
            repeat: false,
            composing,
        };
        dispatch_key(Some(&view), &event(true), &mut |_| {
            InputDisposition::Continue
        });
        assert!(actions.borrow().is_empty());
        dispatch_key(Some(&view), &event(false), &mut |_| {
            InputDisposition::Continue
        });
        assert!(matches!(&actions.borrow()[..],[Action::Write(bytes)] if bytes==b"q"));
        view.borrow_mut().focus(false);
        actions.borrow_mut().clear();
        dispatch_key(Some(&view), &event(false), &mut |_| {
            InputDisposition::Continue
        });
        assert!(actions.borrow().is_empty());
    }
}
