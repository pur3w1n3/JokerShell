//! Frame OSC before VTE sees it so that host policy is applied exactly once.
//! The ordinary text path borrows the input slice, including incomplete UTF-8.
#[derive(Default)]
pub(crate) struct Framer {
    state: State,
    bytes: Vec<u8>,
    overflow: bool,
}
#[derive(Default, Clone, Copy, PartialEq)]
enum State {
    #[default]
    Text,
    Escape,
    Csi,
    Osc,
    OscEscape,
    String,
    StringEscape,
}
pub(crate) enum Frame<'a> {
    Vt(&'a [u8]),
    Csi(&'a [u8]),
    Osc(&'a [u8], bool),
}
pub const MAX_CLIPBOARD: usize = 1024 * 1024;
const MAX_OSC: usize = MAX_CLIPBOARD.div_ceil(3) * 4 + 32;
impl Framer {
    fn start(&mut self, state: State) {
        self.bytes.clear();
        self.overflow = false;
        self.state = state;
    }

    fn push(&mut self, byte: u8, limit: usize) {
        if self.bytes.len() < limit {
            self.bytes.push(byte);
        } else {
            self.overflow = true;
        }
    }

    pub fn advance(&mut self, mut input: &[u8], mut emit: impl FnMut(Frame<'_>)) {
        while let Some((&byte, rest)) = input.split_first() {
            if self.state == State::Text && byte != 0x1b {
                let n = input.iter().position(|b| *b == 0x1b).unwrap_or(input.len());
                emit(Frame::Vt(&input[..n]));
                input = &input[n..];
                continue;
            }
            let current = input;
            input = rest;
            match self.state {
                State::Text => self.state = State::Escape,
                State::Escape => match byte {
                    b']' => self.start(State::Osc),
                    b'[' => self.start(State::Csi),
                    b'P' | b'_' | b'^' | b'X' => {
                        emit(Frame::Vt(&[0x1b, byte]));
                        self.state = State::String;
                    }
                    0x1b => {}
                    _ => {
                        emit(Frame::Vt(&[0x1b, byte]));
                        self.state = State::Text;
                    }
                },
                State::Csi => {
                    if byte == 0x1b {
                        self.state = State::Escape;
                    } else {
                        self.push(byte, 1024);
                        if (0x40..=0x7e).contains(&byte) || matches!(byte, 0x18 | 0x1a) {
                            if !self.overflow {
                                emit(Frame::Csi(&self.bytes));
                            }
                            self.state = State::Text;
                        }
                    }
                }
                State::Osc => match byte {
                    0x07 => {
                        if !self.overflow {
                            emit(Frame::Osc(&self.bytes, true));
                        }
                        self.state = State::Text;
                    }
                    0x18 | 0x1a => self.state = State::Text,
                    0x1b => self.state = State::OscEscape,
                    _ => self.push(byte, MAX_OSC),
                },
                State::OscEscape => {
                    if byte == b'\\' {
                        if !self.overflow {
                            emit(Frame::Osc(&self.bytes, false));
                        }
                        self.state = State::Text;
                    } else {
                        self.state = State::Escape;
                        // Reprocess the byte following ESC as the next escape command.
                        input = current;
                    }
                }
                State::String | State::StringEscape => {
                    emit(Frame::Vt(std::slice::from_ref(&byte)));
                    self.state = if matches!(byte, 0x18 | 0x1a)
                        || (self.state == State::StringEscape && byte == b'\\')
                    {
                        State::Text
                    } else if byte == 0x1b {
                        State::StringEscape
                    } else {
                        State::String
                    };
                }
            }
        }
    }
}
