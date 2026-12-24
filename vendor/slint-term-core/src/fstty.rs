//! FsTTY shell integration. Tokens are provided by the host that installed the shell hooks.
use super::TerminalEvent;
use alacritty_terminal::vte::ansi::Rgb;
use base64::{Engine, engine::general_purpose::STANDARD};
use percent_encoding::percent_decode_str;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalHistory {
    ClearBinding,
    /// Optional ConPTY-compatible control chord; older hosts keep their legacy binding.
    ClearControlBinding,
    CopyBinding,
    Execute,
    Unavailable,
    WriteFailed,
}
#[derive(Debug, Clone, Copy)]
pub enum Shell {
    Bash,
    Zsh,
}
/// Protocol state only. The host decides whether and when to install integration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShellState {
    pub prompt_ready: bool,
    pub native_commands: bool,
    pub managed_ready: bool,
}
#[derive(Default)]
pub struct Integration {
    token: Option<String>,
    local_token: Option<String>,
    command_line: bool,
    pending: Option<String>,
    saved: bool,
    pub(crate) highlighting: bool,
    ready: bool,
    native_commands: bool,
    attempted: bool,
    managed_ready: bool,
}
fn clean(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(char::is_control)
}
fn valid_command(s: &str) -> bool {
    clean(s) && !s.trim().is_empty() && s.len() <= 65536
}
fn directory(s: &str, out: &mut Vec<TerminalEvent>) {
    if s.starts_with('/') && clean(s) {
        out.push(TerminalEvent::Directory(s.into()));
    }
}
fn decode_633(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            '\\' => out.push('\\'),
            'x' | 'X' => {
                let code = chars.next()?.to_digit(16)? * 16 + chars.next()?.to_digit(16)?;
                if code > 127 {
                    return None;
                }
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
    }
    Some(out)
}
impl Integration {
    pub fn state(&self) -> ShellState {
        ShellState {
            prompt_ready: self.command_line,
            native_commands: self.native_commands,
            managed_ready: self.managed_ready,
        }
    }
    /// Guarded alternative to activate for hosts that require explicit OSC prompt readiness.
    /// Call while holding the same terminal lock used to inspect the foreground screen.
    pub fn activate_at_prompt(&mut self, shell: Shell, token: &str) -> Option<Vec<u8>> {
        if !self.command_line {
            return None;
        }
        self.activate(shell, token)
    }
    /// The host generates a fresh cryptographically random 128-bit hex token for a new shell.
    /// Only invoke when the host has identified the shell and it is ready to receive a command.
    pub fn activate(&mut self, shell: Shell, token: &str) -> Option<Vec<u8>> {
        if self.native_commands || self.attempted || !self.set_managed_token(token) {
            return None;
        }
        let template = match shell {
            Shell::Bash => include_str!("bash.hook"),
            Shell::Zsh => include_str!("zsh.hook"),
        };
        Some(
            (template
                .trim_end()
                .replace("@SUFFIX@", &token[..16])
                .replace("@TOKEN@", token)
                + "\r")
                .into_bytes(),
        )
    }
    pub fn set_managed_token(&mut self, token: &str) -> bool {
        self.attempted = true;
        self.token = (token.len() == 32 && token.bytes().all(|c| c.is_ascii_hexdigit()))
            .then(|| token.to_owned());
        self.saved = false;
        self.managed_ready = false;
        self.pending = None;
        self.token.is_some()
    }
    pub fn set_local_token(&mut self, token: &str) -> bool {
        self.local_token = (token.len() == 36
            && token.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            }))
        .then(|| token.to_owned());
        self.ready = false;
        self.highlighting = false;
        self.local_token.is_some()
    }
    pub fn history_input(command: &str) -> Option<Vec<u8>> {
        valid_command(command).then(|| format!("\x15{command}").into_bytes())
    }
    pub fn local_history_input(command: &str, clear_binding: bool) -> Option<Vec<u8>> {
        (clear_binding && valid_command(command))
            .then(|| format!("\x1b[24;7~{command}").into_bytes())
    }
    pub fn local_history_control_input(command: &str, clear_binding: bool) -> Option<Vec<u8>> {
        (clear_binding && valid_command(command)).then(|| format!("\x18\x19{command}").into_bytes())
    }
    pub(crate) fn osc(&mut self, id: u16, data: &str, out: &mut Vec<TerminalEvent>) {
        if id == 633
            && (matches!(
                data,
                "A" | "B" | "C" | "D" | "P;HasRichCommandDetection=True"
            ) || data.starts_with("D;")
                || data.starts_with("E;"))
        {
            self.native_commands = true;
        }
        match id {
            7 => {
                if let Some(uri) = data.strip_prefix("file://")
                    && let Some((authority, path)) = uri.split_once('/')
                    && !authority.contains(['@', ':'])
                    && !uri.contains(['?', '#'])
                    && let Ok(decoded) = percent_decode_str(path).decode_utf8()
                {
                    directory(&format!("/{decoded}"), out);
                }
            }
            133 | 633 => match data {
                "B" => {
                    self.command_line = true;
                    self.pending = None;
                }
                "C" => {
                    if self.command_line
                        && self.token.is_none()
                        && let Some(s) = self.pending.take()
                    {
                        out.push(TerminalEvent::Command(s));
                    }
                    self.command_line = false;
                }
                s if s == "A" || s == "D" || s.starts_with("D;") => {
                    self.pending = None;
                    self.command_line = false;
                }
                s if id == 633 && s.starts_with("P;Cwd=") => {
                    if let Some(path) = decode_633(&s[6..]) {
                        directory(&path, out);
                    }
                }
                s if id == 633
                    && self.command_line
                    && self.pending.is_none()
                    && s.starts_with("E;") =>
                {
                    let mut parts = s[2..].split(';');
                    let value = parts.next().and_then(decode_633);
                    parts.next();
                    if parts.next().is_none() {
                        self.pending = value.filter(|s| valid_command(s));
                    }
                }
                _ => {}
            },
            777 => {
                if let Some(token) = data.strip_prefix("fstty-ready:") {
                    if self.token.as_deref() == Some(token) {
                        self.managed_ready = true;
                    }
                    return;
                }
                let mut parts = data.splitn(3, ':');
                let (Some(kind), Some(token), Some(value)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    return;
                };
                if self.local_token.as_deref() == Some(token) && kind == "fstty-highlight" {
                    match value {
                        "ready" => self.ready = true,
                        "execute" => self.highlighting = self.ready,
                        "prompt" | "input" => self.highlighting = false,
                        s if s.starts_with("failed") => {
                            self.highlighting = false;
                            self.ready = false;
                            out.push(TerminalEvent::HighlightUnavailable);
                        }
                        _ => {}
                    }
                }
                if self.local_token.as_deref() == Some(token) && kind == "fstty-global" {
                    let event = match value {
                        "input:clear" => LocalHistory::ClearBinding,
                        "clear-control" => LocalHistory::ClearControlBinding,
                        s if s.starts_with("input:") => LocalHistory::CopyBinding,
                        "execute" => LocalHistory::Execute,
                        "unavailable" => LocalHistory::Unavailable,
                        "write-failed" => LocalHistory::WriteFailed,
                        _ => return,
                    };
                    out.push(TerminalEvent::LocalHistory(event));
                    return;
                }
                if self.token.as_deref() != Some(token) {
                    return;
                }
                match kind {
                    "fstty-cwd" => {
                        self.saved = false;
                        directory(value, out);
                    }
                    "fstty-command" if !self.saved => {
                        self.saved = true;
                        if value.len() <= 65536usize.div_ceil(3) * 4
                            && let Ok(raw) = STANDARD.decode(value)
                            && let Ok(cmd) = String::from_utf8(raw)
                            && valid_command(&cmd)
                            && !cmd.contains(token)
                            && !cmd.contains(&format!("__fstty_cwd_{}", &token[..16]))
                            && !cmd.contains(&format!("__fstty_command_{}", &token[..16]))
                        {
                            out.push(TerminalEvent::Command(cmd));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}
pub(crate) fn default_rgb(index: usize) -> Rgb {
    let level = |n| if n == 0 { 0 } else { 55 + 40 * n as u8 };
    let (r, g, b) = match index {
        0..16 => {
            let n = [
                0x111416, 0xf06b72, 0x56cf63, 0xe5aa4b, 0xaeb6bd, 0xc792ea, 0x2dd4bf, 0xd5d9dd,
                0x6f7780, 0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xf4f6f8,
            ][index];
            ((n >> 16) as u8, (n >> 8) as u8, n as u8)
        }
        16..232 => {
            let n = index - 16;
            (level(n / 36), level(n / 6 % 6), level(n % 6))
        }
        232..256 => {
            let n = 8 + 10 * (index - 232) as u8;
            (n, n, n)
        }
        256 => (213, 217, 221),
        257 => (8, 13, 17),
        _ => (213, 217, 221),
    };
    Rgb { r, g, b }
}

#[cfg(test)]
mod history_control_tests {
    use super::*;
    #[test]
    fn control_binding_is_token_authenticated_and_never_contains_enter() {
        let mut i = Integration::default();
        let token = "e6b4ea51-2f6b-4449-9550-f4b20082a620";
        assert!(i.set_local_token(token));
        let mut out = vec![];
        i.osc(777, "fstty-global:wrong:clear-control", &mut out);
        assert!(out.is_empty());
        i.osc(
            777,
            &format!("fstty-global:{token}:clear-control"),
            &mut out,
        );
        assert_eq!(
            out,
            [TerminalEvent::LocalHistory(
                LocalHistory::ClearControlBinding
            )]
        );
        assert_eq!(
            Integration::local_history_control_input("echo 中文", true).unwrap(),
            "\x18\x19echo 中文".as_bytes()
        );
        assert!(Integration::local_history_control_input("echo a\r", true).is_none());
        assert!(Integration::local_history_control_input("echo a", false).is_none());
    }
}
