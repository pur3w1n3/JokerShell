use alacritty_terminal::term::TermMode;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Text(String),
    Enter,
    Escape,
    Backspace,
    Tab,
    Up,
    Down,
    Right,
    Left,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    Function(u8),
}

pub(crate) fn encode_key(key: Key, m: Modifiers, mode: TermMode) -> Vec<u8> {
    let modifier = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.ctrl);
    let cursor = |c: char, application| {
        if modifier != 1 {
            format!("\x1b[1;{modifier}{c}")
        } else if application {
            format!("\x1bO{c}")
        } else {
            format!("\x1b[{c}")
        }
    };
    let numbered = |n| {
        if modifier == 1 {
            format!("\x1b[{n}~")
        } else {
            format!("\x1b[{n};{modifier}~")
        }
    };
    let mut bytes = Vec::new();
    let s = match key {
        Key::Text(s) => {
            if m.alt {
                bytes.push(0x1b);
            }
            if m.ctrl && s.len() == 1 {
                let b = s.as_bytes()[0].to_ascii_uppercase();
                let control = match b {
                    b'@'..=b'_' => Some(b & 0x1f),
                    b' ' | b'2' => Some(0),
                    b'3'..=b'7' => Some(b - b'3' + 27),
                    b'?' | b'8' => Some(127),
                    _ => None,
                };
                if let Some(c) = control {
                    bytes.push(c);
                    return bytes;
                }
            }
            s
        }
        Key::Up | Key::Down | Key::Right | Key::Left | Key::Home | Key::End => {
            let final_char = match key {
                Key::Up => 'A',
                Key::Down => 'B',
                Key::Right => 'C',
                Key::Left => 'D',
                Key::Home => 'H',
                _ => 'F',
            };
            cursor(final_char, mode.contains(TermMode::APP_CURSOR))
        }
        Key::Function(n @ 1..=4) => cursor(char::from(b'P' + n - 1), true),
        Key::Function(n @ 5..=12) => numbered([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        Key::Function(_) => return bytes,
        Key::Insert => numbered(2),
        Key::Delete => numbered(3),
        Key::PageUp => numbered(5),
        Key::PageDown => numbered(6),
        Key::Tab if m.shift => "\x1b[Z".into(),
        Key::Tab => "\t".into(),
        Key::Enter => "\r".into(),
        Key::Escape => "\x1b".into(),
        Key::Backspace => {
            if m.ctrl {
                "\x08".into()
            } else {
                "\x7f".into()
            }
        }
    };
    bytes.extend(s.bytes());
    bytes
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MouseMode {
    None,
    X10,
    Click,
    Drag,
    Motion,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MouseAction {
    Press,
    Release,
    Move,
    WheelUp,
    WheelDown,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Button {
    Left,
    Middle,
    Right,
    None,
}
#[derive(Debug, Clone, Copy)]
pub struct MouseInput {
    pub action: MouseAction,
    pub button: Button,
    pub col: u16,
    pub row: u16,
    pub modifiers: Modifiers,
}
pub(crate) fn encode_mouse(
    event: MouseInput,
    tracking: MouseMode,
    flags: TermMode,
) -> Option<Vec<u8>> {
    use MouseAction::*;
    if tracking == MouseMode::None || event.modifiers.shift {
        return None;
    }
    if (tracking == MouseMode::X10 && event.action != Press)
        || (event.action == Move
            && !(tracking == MouseMode::Motion
                || tracking == MouseMode::Drag && event.button != Button::None))
    {
        return Some(Vec::new());
    }
    let mut code: u8 = match event.action {
        WheelUp => 64,
        WheelDown => 65,
        _ => match event.button {
            Button::Left => 0,
            Button::Middle => 1,
            Button::Right => 2,
            Button::None => 3,
        },
    };
    let sgr = flags.contains(TermMode::SGR_MOUSE);
    if event.action == Release && !sgr {
        code = 3;
    }
    if event.action == Move {
        code |= 32;
    }
    if tracking != MouseMode::X10 {
        if event.modifiers.ctrl {
            code |= 16;
        }
        if event.modifiers.alt {
            code |= 8;
        }
    }
    let x = u32::from(event.col) + 1;
    let y = u32::from(event.row) + 1;
    if sgr {
        let end = if event.action == Release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{x};{y}{end}").into_bytes());
    }
    let mut data = b"\x1b[M".to_vec();
    for value in [u32::from(code) + 32, x + 32, y + 32] {
        if flags.contains(TermMode::UTF8_MOUSE) && value < 2048 {
            data.extend(char::from_u32(value)?.to_string().bytes());
        } else if let Ok(b) = u8::try_from(value) {
            data.push(b);
        } else {
            return Some(Vec::new());
        }
    }
    Some(data)
}
