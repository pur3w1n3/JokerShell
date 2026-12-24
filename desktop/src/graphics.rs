//! Native RDP/VNC graphics surface for the Slint desktop shell.
//!
//! Data flow:
//! ```text
//! service EventBus(FrameUpdated)
//!   → AppService frame bridge task (service.rs)
//!   → GfxHub::send_frame (JGF1 binary packet, per-session seq starting at 0)
//!   → DesktopFrameSink (bounded per-session GfxInbox, overflow marks + full-frame retry)
//!   → UI pump (20 ms): graphics::pump_packets → FrameSurface::apply_packet (CPU RGBA composition)
//!   → graphics::sync: active visible session only → Slint Image (SharedPixelBuffer<Rgba8Pixel>)
//!   → TerminalHost graphics branch `Image { image-fit: contain }` + FocusScope/TouchArea input
//! ```
//!
//! Mouse coordinates are mapped with `jsh_frame_view::DisplayTransform::fit` so the
//! letterboxed Slint `image-fit: contain` rectangle and remote pixels stay aligned.
//! Input events are encoded to `jsh_core::InputEvent` (RDP XT Set-1 scancodes / VNC X11
//! keysyms) and sent through an ordered per-session channel to `AppService::send_input`.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsh_app_service::FrameSink;
use jsh_core::InputEvent;
use jsh_frame_view::{DisplayTransform, FrameSurface};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use crate::app::{Inner, Phase};
use crate::model::Protocol;
use crate::AppWindow;

// ── bounded frame inbox ─────────────────────────────────────────────────────

/// Maximum number of queued JGF1 packets per session before the queue is
/// collapsed (overflow is never silent: the UI requests a full frame).
pub const MAX_QUEUED_PACKETS_PER_SESSION: usize = 128;
/// Maximum queued packet bytes per session. 1080p RGBA frame ≈ 8.3 MB,
/// 4K full frame ≈ 33 MB, so 48 MiB fits one 4K frame or several 1080p rects.
pub const MAX_QUEUED_BYTES_PER_SESSION: usize = 48 * 1024 * 1024;
/// Global budget across all subscribed sessions.
pub const MAX_QUEUED_BYTES_TOTAL: usize = 128 * 1024 * 1024;

#[derive(Default)]
struct SessionInbox {
    packets: VecDeque<Vec<u8>>,
    bytes: usize,
    overflowed: bool,
}

#[derive(Default)]
struct InboxInner {
    sessions: HashMap<u32, SessionInbox>,
    total_bytes: usize,
    packets_received: u64,
    packets_dropped_on_overflow: u64,
    overflow_events: u64,
    packets_taken: u64,
}

/// Thread-safe bounded inbox between the service `FrameSink` (tokio side) and
/// the Slint UI pump (UI thread). Packets are not placed into the generic
/// `UiEvent` queue (one 1080p frame is ~8 MB); the UI drains this inbox every
/// 20 ms tick instead.
#[derive(Default)]
pub struct GfxInbox {
    inner: Mutex<InboxInner>,
}

impl GfxInbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push one JGF1 packet for `sid`. When the per-session or global budget is
    /// exceeded, queued packets for the affected session are discarded and
    /// `overflowed` is set; the UI will immediately request a complete frame so
    /// no region is lost permanently. A single packet larger than the per-session
    /// budget is likewise dropped with overflow flagged (never OOM).
    pub fn push(&self, sid: u32, packet: Vec<u8>) {
        let len = packet.len();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.packets_received += 1;

        // Enforce the global budget by clearing the largest other session queue.
        if len <= MAX_QUEUED_BYTES_PER_SESSION {
            while g.total_bytes + len > MAX_QUEUED_BYTES_TOTAL {
                let victim = g
                    .sessions
                    .iter()
                    .filter(|(k, v)| **k != sid && v.bytes > 0)
                    .max_by_key(|(_, v)| v.bytes)
                    .map(|(k, _)| *k);
                let Some(vk) = victim else {
                    break;
                };
                let mut cleared = None;
                if let Some(v) = g.sessions.get_mut(&vk) {
                    cleared = Some((v.bytes, v.packets.len()));
                    v.packets.clear();
                    v.bytes = 0;
                    v.overflowed = true;
                }
                if let Some((old_bytes, dropped)) = cleared {
                    g.total_bytes -= old_bytes;
                    g.overflow_events += 1;
                    g.packets_dropped_on_overflow += dropped as u64;
                }
            }
        }

        let (overflowed, dropped) = {
            let entry = g.sessions.entry(sid).or_default();
            let exceeds = entry.packets.len() >= MAX_QUEUED_PACKETS_PER_SESSION
                || (!entry.packets.is_empty()
                    && entry.bytes.saturating_add(len) > MAX_QUEUED_BYTES_PER_SESSION)
                || len > MAX_QUEUED_BYTES_PER_SESSION;
            if exceeds {
                let dropped = entry.packets.len();
                let old_bytes = entry.bytes;
                entry.packets.clear();
                entry.bytes = 0;
                entry.overflowed = true;
                (Some(old_bytes), dropped)
            } else {
                (None, 0)
            }
        };
        if let Some(old_bytes) = overflowed {
            g.total_bytes -= old_bytes;
            g.overflow_events += 1;
            g.packets_dropped_on_overflow += dropped as u64;
            if len > MAX_QUEUED_BYTES_PER_SESSION {
                // Packet itself does not fit: keep queue cleared + overflow mark.
                return;
            }
        }
        {
            let entry = g.sessions.entry(sid).or_default();
            entry.bytes += len;
            entry.packets.push_back(packet);
        }
        g.total_bytes += len;
    }

    /// Drain all queued packets for `sid` and return `(packets, overflowed)`.
    pub fn take(&self, sid: u32) -> (VecDeque<Vec<u8>>, bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = g.sessions.remove(&sid) {
            g.total_bytes -= entry.bytes;
            g.packets_taken += entry.packets.len() as u64;
            (entry.packets, entry.overflowed)
        } else {
            (VecDeque::new(), false)
        }
    }

    /// Drop all queued packets for a closed session.
    pub fn drop_session(&self, sid: u32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = g.sessions.remove(&sid) {
            g.total_bytes -= entry.bytes;
        }
    }

    pub fn stats(&self) -> GfxInboxStats {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        GfxInboxStats {
            sessions: g.sessions.len(),
            total_bytes: g.total_bytes,
            packets_received: g.packets_received,
            packets_dropped_on_overflow: g.packets_dropped_on_overflow,
            overflow_events: g.overflow_events,
            packets_taken: g.packets_taken,
        }
    }

    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.sessions.clear();
        g.total_bytes = 0;
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GfxInboxStats {
    pub sessions: usize,
    pub total_bytes: usize,
    pub packets_received: u64,
    pub packets_dropped_on_overflow: u64,
    pub overflow_events: u64,
    pub packets_taken: u64,
}

/// `FrameSink` implementation used by the desktop backend. Always returns
/// `Ok(())` (bounded inside the inbox) so GfxHub does not drop the subscription
/// when the UI thread is briefly behind.
pub struct DesktopFrameSink {
    inbox: Arc<GfxInbox>,
    sid: u32,
}

impl DesktopFrameSink {
    pub fn new(inbox: Arc<GfxInbox>, sid: u32) -> Self {
        Self { inbox, sid }
    }
}

impl FrameSink for DesktopFrameSink {
    fn send_frame(&self, packet: Vec<u8>) -> Result<(), String> {
        self.inbox.push(self.sid, packet);
        Ok(())
    }
}

// ── protocol / input translation ────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GfxProtocol {
    Rdp,
    Vnc,
}

impl GfxProtocol {
    pub(crate) fn from_protocol(p: Protocol) -> Option<Self> {
        match p {
            Protocol::Rdp => Some(Self::Rdp),
            Protocol::Vnc => Some(Self::Vnc),
            _ => None,
        }
    }

    pub(crate) fn target(self) -> &'static str {
        match self {
            Self::Rdp => "rdp",
            Self::Vnc => "vnc",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GfxModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

impl GfxModifiers {
    /// Same bit layout as the frontend `modifierMask` (shift=1, ctrl=2, alt=4, meta=8).
    pub(crate) fn mask(self) -> u8 {
        (self.shift as u8)
            | ((self.ctrl as u8) << 1)
            | ((self.alt as u8) << 2)
            | ((self.meta as u8) << 3)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ModKind {
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    MetaLeft,
    MetaRight,
}

impl ModKind {
    fn logical_group(self) -> u8 {
        match self {
            Self::ShiftLeft | Self::ShiftRight => 0,
            Self::ControlLeft | Self::ControlRight => 1,
            Self::AltLeft | Self::AltRight => 2,
            Self::MetaLeft | Self::MetaRight => 3,
        }
    }

    fn codes(self, proto: GfxProtocol) -> (u32, bool) {
        // (code, extended for RDP)
        match self {
            Self::ShiftLeft => (
                if proto == GfxProtocol::Vnc {
                    0xffe1
                } else {
                    0x2a
                },
                false,
            ),
            Self::ShiftRight => (
                if proto == GfxProtocol::Vnc {
                    0xffe1
                } else {
                    0x36
                },
                true,
            ),
            Self::ControlLeft => (
                if proto == GfxProtocol::Vnc {
                    0xffe3
                } else {
                    0x1d
                },
                false,
            ),
            Self::ControlRight => (
                if proto == GfxProtocol::Vnc {
                    0xffe3
                } else {
                    0x1d
                },
                true,
            ),
            Self::AltLeft => (
                if proto == GfxProtocol::Vnc {
                    0xffe9
                } else {
                    0x38
                },
                false,
            ),
            Self::AltRight => (
                if proto == GfxProtocol::Vnc {
                    0xffe9
                } else {
                    0x38
                },
                true,
            ),
            Self::MetaLeft => (
                if proto == GfxProtocol::Vnc {
                    0xffeb
                } else {
                    0x5b
                },
                false,
            ),
            Self::MetaRight => (
                if proto == GfxProtocol::Vnc {
                    0xffeb
                } else {
                    0x5c
                },
                true,
            ),
        }
    }

    fn key_event(self, proto: GfxProtocol, pressed: bool, mask: u8) -> InputEvent {
        let (code, extended) = self.codes(proto);
        let is_extended = proto == GfxProtocol::Rdp && extended;
        if pressed {
            InputEvent::KeyDown {
                code,
                modifiers: mask,
                extended: is_extended,
            }
        } else {
            InputEvent::KeyUp {
                code,
                modifiers: mask,
                extended: is_extended,
            }
        }
    }
}

fn modifier_from_text(text: &str) -> Option<ModKind> {
    match text {
        "\u{10}" => Some(ModKind::ShiftLeft),
        "\u{15}" => Some(ModKind::ShiftRight),
        "\u{11}" => Some(ModKind::ControlLeft),
        "\u{16}" => Some(ModKind::ControlRight),
        "\u{12}" => Some(ModKind::AltLeft),
        // Slint/winit can report AltGr as its own key; treat as right Alt.
        "\u{13}" => Some(ModKind::AltRight),
        "\u{17}" => Some(ModKind::MetaLeft),
        "\u{18}" => Some(ModKind::MetaRight),
        _ => None,
    }
}

/// RDP XT Set-1 scancode for a printable character (US layout base keys;
/// shifted symbols map to the same physical key). Returns `None` for characters
/// that cannot be derived reliably (non-ASCII).
fn rdp_scan_for_char(c: char) -> Option<u32> {
    let lower = c.to_ascii_lowercase();
    let code = match lower {
        'a' => 0x1e,
        'b' => 0x30,
        'c' => 0x2e,
        'd' => 0x20,
        'e' => 0x12,
        'f' => 0x21,
        'g' => 0x22,
        'h' => 0x23,
        'i' => 0x17,
        'j' => 0x24,
        'k' => 0x25,
        'l' => 0x26,
        'm' => 0x32,
        'n' => 0x31,
        'o' => 0x18,
        'p' => 0x19,
        'q' => 0x10,
        'r' => 0x13,
        's' => 0x1f,
        't' => 0x14,
        'u' => 0x16,
        'v' => 0x2f,
        'w' => 0x11,
        'x' => 0x2d,
        'y' => 0x15,
        'z' => 0x2c,
        '1' | '!' => 0x02,
        '2' | '@' => 0x03,
        '3' | '#' => 0x04,
        '4' | '$' => 0x05,
        '5' | '%' => 0x06,
        '6' | '^' => 0x07,
        '7' | '&' => 0x08,
        '8' | '*' => 0x09,
        '9' | '(' => 0x0a,
        '0' | ')' => 0x0b,
        '-' | '_' => 0x0c,
        '=' | '+' => 0x0d,
        '[' | '{' => 0x1a,
        ']' | '}' => 0x1b,
        '\\' | '|' => 0x2b,
        ';' | ':' => 0x27,
        '\'' | '"' => 0x28,
        '`' | '~' => 0x29,
        ',' | '<' => 0x33,
        '.' | '>' => 0x34,
        '/' | '?' => 0x35,
        ' ' => 0x39,
        _ => return None,
    };
    Some(code)
}

/// VNC X11 keysym for a printable character. Shifted US punctuation maps to the
/// unshifted base keysym (the remote applies the Shift state separately), matching
/// the frontend table keyed by `KeyboardEvent.code`.
fn vnc_keysym_for_char(c: char) -> Option<u32> {
    let lower = c.to_ascii_lowercase();
    if lower.is_ascii_lowercase() {
        return Some(lower as u32);
    }
    if c.is_ascii_digit() {
        return Some(c as u32);
    }
    let sym = match c {
        '-' => 0x2d,
        '_' => 0x2d,
        '=' => 0x3d,
        '+' => 0x3d,
        '[' => 0x5b,
        '{' => 0x5b,
        ']' => 0x5d,
        '}' => 0x5d,
        '\\' => 0x5c,
        '|' => 0x5c,
        ';' => 0x3b,
        ':' => 0x3b,
        '\'' => 0x27,
        '"' => 0x27,
        '`' => 0x60,
        '~' => 0x60,
        ',' => 0x2c,
        '<' => 0x2c,
        '.' => 0x2e,
        '>' => 0x2e,
        '/' => 0x2f,
        '?' => 0x2f,
        ' ' => 0x20,
        '!' => 0x31,
        '@' => 0x32,
        '#' => 0x33,
        '$' => 0x34,
        '%' => 0x35,
        '^' => 0x36,
        '&' => 0x37,
        '*' => 0x38,
        '(' => 0x39,
        ')' => 0x30,
        other => {
            let cp = other as u32;
            if cp == 0 {
                return None;
            }
            if cp <= 0xff {
                cp
            } else {
                0x0100_0000 | cp
            }
        }
    };
    Some(sym)
}

/// Special (non-printable) Slint key codes from `i-slint-common/key_codes.rs`.
/// Returns `(code, extended_for_rdp)`.
fn special_key_code(text: &str, proto: GfxProtocol) -> Option<(u32, bool)> {
    let ch = {
        let mut it = text.chars();
        let c = it.next()?;
        if it.next().is_some() {
            return None;
        }
        c
    };
    let (rdp, extended, vnc) = match ch {
        '\u{8}' => (0x0e, false, 0xff08),
        '\u{9}' => (0x0f, false, 0xff09),
        '\u{a}' => (0x1c, false, 0xff0d),
        '\u{1b}' => (0x01, false, 0xff1b),
        '\u{7f}' | '\u{F728}' => (0x53, true, 0xffff),
        '\u{14}' => (0x3a, false, 0xffe5),
        '\u{F700}' => (0x48, true, 0xff52),
        '\u{F701}' => (0x50, true, 0xff54),
        '\u{F702}' => (0x4b, true, 0xff51),
        '\u{F703}' => (0x4d, true, 0xff53),
        '\u{F704}' => (0x3b, false, 0xffbe),
        '\u{F705}' => (0x3c, false, 0xffbf),
        '\u{F706}' => (0x3d, false, 0xffc0),
        '\u{F707}' => (0x3e, false, 0xffc1),
        '\u{F708}' => (0x3f, false, 0xffc2),
        '\u{F709}' => (0x40, false, 0xffc3),
        '\u{F70A}' => (0x41, false, 0xffc4),
        '\u{F70B}' => (0x42, false, 0xffc5),
        '\u{F70C}' => (0x43, false, 0xffc6),
        '\u{F70D}' => (0x44, false, 0xffc7),
        '\u{F70E}' => (0x57, false, 0xffc8),
        '\u{F70F}' => (0x58, false, 0xffc9),
        '\u{F727}' => (0x52, true, 0xff63),
        '\u{F729}' => (0x47, true, 0xff50),
        '\u{F72B}' => (0x4f, true, 0xff57),
        '\u{F72C}' => (0x49, true, 0xff55),
        '\u{F72D}' => (0x51, true, 0xff56),
        '\u{F72F}' => (0x46, false, 0xff14),
        '\u{F735}' => (0x5d, true, 0xff67),
        _ => return None,
    };
    Some(match proto {
        GfxProtocol::Rdp => (rdp, extended),
        GfxProtocol::Vnc => (vnc, false),
    })
}

/// Translate a printable/control character to a remote code.
fn key_code_for_text(text: &str, ctrl: bool, proto: GfxProtocol) -> Option<(u32, bool)> {
    if let Some(special) = special_key_code(text, proto) {
        return Some(special);
    }
    let mut it = text.chars();
    let ch = it.next()?;
    if it.next().is_some() {
        // Multi-character commits are not a single physical key.
        return None;
    }
    // Windows/winit normally strips Ctrl from logical_key; handle control
    // characters defensively (0x01..=0x1a => Ctrl+A..Ctrl+Z).
    let ch = if ctrl && ('\u{1}'..='\u{1a}').contains(&ch) {
        char::from_u32(b'a' as u32 + (ch as u32) - 1).unwrap_or(ch)
    } else {
        ch
    };
    match proto {
        GfxProtocol::Rdp => rdp_scan_for_char(ch).map(|code| (code, false)),
        GfxProtocol::Vnc => vnc_keysym_for_char(ch).map(|sym| (sym, false)),
    }
}

fn is_paste_key(text: &str, mods: GfxModifiers, proto: GfxProtocol) -> bool {
    if !mods.ctrl || mods.alt {
        return false;
    }
    match key_code_for_text(text, true, proto) {
        Some((code, _)) => match proto {
            GfxProtocol::Rdp => code == 0x2f, // V
            GfxProtocol::Vnc => code == 0x76, // 'v'
        },
        None => false,
    }
}

thread_local! {
    /// 自测注入的本机剪贴板文本（避免依赖真实系统剪贴板）。
    static CLIPBOARD_TEXT_OVERRIDE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// 自检：注入本机剪贴板文本（`None` 关闭注入，恢复真实读取）。
pub(crate) fn set_clipboard_text_for_test(text: Option<String>) {
    CLIPBOARD_TEXT_OVERRIDE.with(|c| *c.borrow_mut() = text);
}

fn read_clipboard_text() -> Option<String> {
    CLIPBOARD_TEXT_OVERRIDE
        .with(|c| c.borrow().clone())
        .or_else(|| jsh_clipboard::read_text().ok().flatten())
}

#[derive(Debug, Default)]
pub(crate) struct GfxInputState {
    proto: Option<GfxProtocol>,
    down_mods: BTreeSet<ModKind>,
    down_keys: BTreeSet<(u32, bool)>,
    pressed_buttons: BTreeSet<u8>,
    last_mouse: (u16, u16),
    last_remote_clipboard: Option<String>,
    last_synced_clipboard: Option<String>,
    last_sent_clipboard: Option<String>,
    clipboard_events_sent: u64,
    events_emitted: u64,
    release_events_emitted: u64,
}

impl GfxInputState {
    pub(crate) fn new(proto: GfxProtocol) -> Self {
        Self {
            proto: Some(proto),
            ..Self::default()
        }
    }

    pub(crate) fn set_protocol(&mut self, proto: GfxProtocol) {
        self.proto = Some(proto);
    }

    pub(crate) fn down_key_count(&self) -> usize {
        self.down_keys.len()
    }
    pub(crate) fn down_mod_count(&self) -> usize {
        self.down_mods.len()
    }
    pub(crate) fn pressed_button_count(&self) -> usize {
        self.pressed_buttons.len()
    }
    pub(crate) fn is_button_pressed(&self, button: u8) -> bool {
        self.pressed_buttons.contains(&button)
    }
    pub(crate) fn events_emitted(&self) -> u64 {
        self.events_emitted
    }
    pub(crate) fn release_events_emitted(&self) -> u64 {
        self.release_events_emitted
    }
    pub(crate) fn last_remote_clipboard(&self) -> Option<&str> {
        self.last_remote_clipboard.as_deref()
    }

    fn active_mod_mask(&self) -> u8 {
        let mut m = GfxModifiers::default();
        for k in &self.down_mods {
            match k.logical_group() {
                0 => m.shift = true,
                1 => m.ctrl = true,
                2 => m.alt = true,
                _ => m.meta = true,
            }
        }
        m.mask()
    }

    fn sync_logical_modifiers(
        &mut self,
        proto: GfxProtocol,
        mods: GfxModifiers,
        out: &mut Vec<InputEvent>,
    ) {
        let mask = mods.mask();
        let groups: [(u8, bool, ModKind, ModKind); 4] = [
            (0, mods.shift, ModKind::ShiftLeft, ModKind::ShiftRight),
            (1, mods.ctrl, ModKind::ControlLeft, ModKind::ControlRight),
            (2, mods.alt, ModKind::AltLeft, ModKind::AltRight),
            (3, mods.meta, ModKind::MetaLeft, ModKind::MetaRight),
        ];
        for (group, down_now, left, right) in groups {
            let any_down = self.down_mods.iter().any(|m| m.logical_group() == group);
            if down_now && !any_down {
                self.down_mods.insert(left);
                out.push(left.key_event(proto, true, mask));
            } else if !down_now && any_down {
                let held: Vec<ModKind> = self
                    .down_mods
                    .iter()
                    .copied()
                    .filter(|m| m.logical_group() == group)
                    .collect();
                for m in held {
                    self.down_mods.remove(&m);
                    out.push(m.key_event(proto, false, mask));
                }
            }
            let _ = right;
        }
    }

    /// Translate one Slint `key-pressed`/`key-released` event into ordered
    /// `InputEvent`s. `clipboard` is the local clipboard snapshot for Ctrl+V.
    pub(crate) fn handle_key(
        &mut self,
        text: &str,
        mods: GfxModifiers,
        pressed: bool,
        repeat: bool,
        clipboard: Option<&str>,
    ) -> Vec<InputEvent> {
        let Some(proto) = self.proto else {
            return Vec::new();
        };
        let _ = repeat;
        let mut out = Vec::new();
        if text.is_empty() {
            return out;
        }
        // 1) Physical modifier key events (left/right aware, EXTENDED for right mods).
        if let Some(kind) = modifier_from_text(text) {
            if pressed {
                if !self.down_mods.contains(&kind) {
                    self.down_mods.insert(kind);
                    out.push(kind.key_event(proto, true, mods.mask()));
                }
            } else if self.down_mods.remove(&kind) {
                out.push(kind.key_event(proto, false, mods.mask()));
            }
            self.events_emitted += out.len() as u64;
            return out;
        }

        // 2) Regular key: only single characters / special codes are supported.
        let Some((code, extended)) = key_code_for_text(text, mods.ctrl, proto) else {
            return out;
        };

        if pressed {
            self.sync_logical_modifiers(proto, mods, &mut out);
            // Ctrl+V clipboard sync: send text before the V key so the remote
            // clipboard buffer is updated first (ordered per-session channel).
            if is_paste_key(text, mods, proto) {
                if let Some(clip) = clipboard
                    .map(|c| c.trim_end_matches('\0'))
                    .filter(|c| !c.is_empty())
                {
                    let suppress_echo = self.last_remote_clipboard.as_deref() == Some(clip);
                    let already = self.last_synced_clipboard.as_deref() == Some(clip);
                    if !suppress_echo && !already {
                        self.last_synced_clipboard = Some(clip.to_string());
                        self.last_sent_clipboard = Some(clip.to_string());
                        self.clipboard_events_sent += 1;
                        out.push(InputEvent::Clipboard(clip.to_string()));
                    }
                }
            }
            self.down_keys.insert((code, extended));
            out.push(InputEvent::KeyDown {
                code,
                modifiers: mods.mask(),
                extended: proto == GfxProtocol::Rdp && extended,
            });
        } else {
            self.down_keys.remove(&(code, extended));
            out.push(InputEvent::KeyUp {
                code,
                modifiers: mods.mask(),
                extended: proto == GfxProtocol::Rdp && extended,
            });
            self.sync_logical_modifiers(proto, mods, &mut out);
        }
        self.events_emitted += out.len() as u64;
        out
    }

    pub(crate) fn record_remote_clipboard(&mut self, text: &str) {
        self.last_remote_clipboard = Some(text.to_string());
        self.last_synced_clipboard = Some(text.to_string());
    }

    pub(crate) fn mouse_move_event(&mut self, x: u16, y: u16) -> InputEvent {
        self.last_mouse = (x, y);
        self.events_emitted += 1;
        InputEvent::MouseMove { x, y }
    }

    pub(crate) fn mouse_button_event(
        &mut self,
        button: u8,
        pressed: bool,
        x: u16,
        y: u16,
    ) -> Option<InputEvent> {
        if button > 2 {
            return None;
        }
        self.last_mouse = (x, y);
        if pressed {
            self.pressed_buttons.insert(button);
        } else {
            self.pressed_buttons.remove(&button);
        }
        self.events_emitted += 1;
        Some(InputEvent::MouseButton {
            button,
            pressed,
            x,
            y,
        })
    }

    /// Wheel events: VNC uses RFB buttons 3 (up) / 4 (down) press+release;
    /// RDP has no wheel variant in `jsh_core::InputEvent` / the RDP input mapper.
    pub(crate) fn mouse_wheel_events(&mut self, delta_y: f32, x: u16, y: u16) -> Vec<InputEvent> {
        let Some(proto) = self.proto else {
            return Vec::new();
        };
        if !delta_y.is_finite() || delta_y == 0.0 {
            return Vec::new();
        }
        match proto {
            GfxProtocol::Rdp => Vec::new(),
            GfxProtocol::Vnc => {
                let button = if delta_y < 0.0 { 3 } else { 4 };
                self.last_mouse = (x, y);
                self.events_emitted += 2;
                vec![
                    InputEvent::MouseButton {
                        button,
                        pressed: true,
                        x,
                        y,
                    },
                    InputEvent::MouseButton {
                        button,
                        pressed: false,
                        x,
                        y,
                    },
                ]
            }
        }
    }

    /// Release every pressed mouse button, key and modifier (focus loss, window
    /// blur, mouse leaving, tab switch, close, shutdown).
    pub(crate) fn release_all(&mut self) -> Vec<InputEvent> {
        let Some(proto) = self.proto else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let buttons: Vec<u8> = self.pressed_buttons.iter().copied().collect();
        self.pressed_buttons.clear();
        for b in buttons {
            out.push(InputEvent::MouseButton {
                button: b,
                pressed: false,
                x: self.last_mouse.0,
                y: self.last_mouse.1,
            });
        }
        let mask = self.active_mod_mask();
        let keys: Vec<(u32, bool)> = self.down_keys.iter().copied().collect();
        self.down_keys.clear();
        for (code, extended) in keys {
            out.push(InputEvent::KeyUp {
                code,
                modifiers: mask,
                extended: proto == GfxProtocol::Rdp && extended,
            });
        }
        let mods: Vec<ModKind> = self.down_mods.iter().copied().collect();
        self.down_mods.clear();
        for m in mods {
            out.push(m.key_event(proto, false, 0));
        }
        self.release_events_emitted += out.len() as u64;
        self.events_emitted += out.len() as u64;
        out
    }

    /// Release only mouse buttons (pointer leave).
    pub(crate) fn release_buttons(&mut self) -> Vec<InputEvent> {
        let buttons: Vec<u8> = self.pressed_buttons.iter().copied().collect();
        self.pressed_buttons.clear();
        let mut out = Vec::new();
        for b in buttons {
            out.push(InputEvent::MouseButton {
                button: b,
                pressed: false,
                x: self.last_mouse.0,
                y: self.last_mouse.1,
            });
        }
        self.release_events_emitted += out.len() as u64;
        self.events_emitted += out.len() as u64;
        out
    }
}

// ── drag-out gesture state (RDP canvas → remote file request) ───────────────
//
// The legacy frontend treated a left-button drag inside the canvas that moved
// at least 8px and left the canvas/window as a request to drag a remote file
// out: it cancelled the remote drag (Esc + left release), then sent Ctrl+C to
// the remote so rdpclip would publish the selected files, and remembered the
// pending request for 15 seconds. When the files arrived it surfaced the
// "拖出文件" chip / started OLE drag only if the physical button was still down.
//
// The native path keeps the same request/pending semantics without ever
// grabbing the cursor, foreground window or blocking the UI thread on OLE.

/// Minimum logical drag distance before a pointer-leave counts as a drag-out.
pub(crate) const DRAG_OUT_THRESHOLD_PX: f32 = 8.0;
/// Delay before sending the remote copy shortcut after cancelling the drag.
pub(crate) const DRAG_OUT_REQUEST_DELAY: Duration = Duration::from_millis(120);
/// How long to wait for the remote `RdpFiles` response before giving up.
pub(crate) const DRAG_OUT_TIMEOUT: Duration = Duration::from_secs(15);
/// Lifetime of user-visible drag-out notices rendered through `gfx-status`.
pub(crate) const DRAG_OUT_NOTICE_TTL: Duration = Duration::from_secs(6);
/// Recent remote clipboard echoes are suppressed briefly across tab switches.
pub(crate) const RECENT_REMOTE_CLIPBOARD_TTL: Duration = Duration::from_secs(5);
pub(crate) const RECENT_REMOTE_FILES_TTL: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DragOutStatus {
    #[default]
    Idle,
    Pending,
    Ready,
    Failed,
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DragOutAction {
    RequestCopy,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DragOutFilesOutcome {
    Ignored,
    Ready(usize),
    NoFiles,
    Failed,
}

/// Pure state machine for the "drag out of RDP canvas" flow.
///
/// All transitions take `now` so unit tests are deterministic and never need
/// timers or a real pointer. Callers render `status_text_for` into the existing
/// `gfx-status` property and perform `RequestCopy` by sending scrolling Ctrl+C.
#[derive(Debug, Clone)]
pub(crate) struct DragOutTracker {
    sid: Option<String>,
    status: DragOutStatus,
    request_sent: bool,
    request_due: Option<Instant>,
    deadline: Option<Instant>,
    notice: Option<(String, Instant)>,
    pub requests_sent: u64,
    pub timeouts: u64,
    pub cancels: u64,
    pub ready_events: u64,
    pub failed_events: u64,
}

impl DragOutTracker {
    pub(crate) fn new() -> Self {
        Self {
            sid: None,
            status: DragOutStatus::Idle,
            request_sent: false,
            request_due: None,
            deadline: None,
            notice: None,
            requests_sent: 0,
            timeouts: 0,
            cancels: 0,
            ready_events: 0,
            failed_events: 0,
        }
    }

    pub(crate) fn sid(&self) -> Option<&str> {
        self.sid.as_deref()
    }

    pub(crate) fn status(&self) -> DragOutStatus {
        self.status
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.status == DragOutStatus::Pending
    }

    fn sid_matches(&self, sid: Option<&str>) -> bool {
        match sid {
            None => true,
            Some(want) => self.sid.as_deref() == Some(want),
        }
    }

    /// Start a pending gesture for `sid` (must already be validated as an
    /// active RDP session by the caller).
    pub(crate) fn begin(&mut self, sid: &str, now: Instant) {
        self.sid = Some(sid.to_string());
        self.status = DragOutStatus::Pending;
        self.request_sent = false;
        self.request_due = Some(now + DRAG_OUT_REQUEST_DELAY);
        self.deadline = Some(now + DRAG_OUT_TIMEOUT);
        self.notice = None;
    }

    /// Advance timers. Returns at most one action per call.
    pub(crate) fn poll(&mut self, now: Instant) -> Option<DragOutAction> {
        if self.status != DragOutStatus::Pending {
            return None;
        }
        if !self.request_sent {
            if self.request_due.is_some_and(|due| now >= due) {
                self.request_sent = true;
                self.request_due = None;
                self.requests_sent += 1;
                return Some(DragOutAction::RequestCopy);
            }
            return None;
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.timeouts += 1;
            self.status = DragOutStatus::TimedOut;
            self.deadline = None;
            self.request_due = None;
            self.notice = Some((
                format!(
                    "{} 秒内未收到可拖出的远端文件，已取消本次拖出（可重试或使用文件下载）",
                    DRAG_OUT_TIMEOUT.as_secs()
                ),
                now + DRAG_OUT_NOTICE_TTL,
            ));
            return Some(DragOutAction::TimedOut);
        }
        None
    }

    /// Cancel a pending request (user Esc/click, focus loss, window blur, tab
    /// switch or session close). Returns true when a pending request matched.
    pub(crate) fn cancel(&mut self, sid: Option<&str>, reason: &str, now: Instant) -> bool {
        if self.status != DragOutStatus::Pending || !self.sid_matches(sid) {
            return false;
        }
        self.cancels += 1;
        self.status = DragOutStatus::Cancelled;
        self.request_due = None;
        self.deadline = None;
        self.notice = Some((
            format!("已取消远端文件拖出（{reason}）"),
            now + DRAG_OUT_NOTICE_TTL,
        ));
        true
    }

    /// Feed an `RdpFilesReceived` result into a pending flow.
    pub(crate) fn on_files(
        &mut self,
        sid: &str,
        count: usize,
        error: Option<&str>,
        now: Instant,
    ) -> DragOutFilesOutcome {
        if self.status != DragOutStatus::Pending || !self.sid_matches(Some(sid)) {
            return DragOutFilesOutcome::Ignored;
        }
        self.request_due = None;
        self.deadline = None;
        if let Some(err) = error.map(str::trim).filter(|e| !e.is_empty()) {
            self.status = DragOutStatus::Failed;
            self.failed_events += 1;
            self.notice = Some((
                format!("远端文件拖出失败：{err}"),
                now + DRAG_OUT_NOTICE_TTL,
            ));
            return DragOutFilesOutcome::Failed;
        }
        if count == 0 {
            self.status = DragOutStatus::Failed;
            self.failed_events += 1;
            self.notice = Some((
                "远端未返回可拖出的文件（可能未选中文件，或接收目录不可读）".into(),
                now + DRAG_OUT_NOTICE_TTL,
            ));
            return DragOutFilesOutcome::NoFiles;
        }
        self.status = DragOutStatus::Ready;
        self.ready_events += 1;
        self.notice = Some((
            format!("已收到 {count} 项远端文件，可点击右上角「拖出文件」拖出"),
            now + DRAG_OUT_NOTICE_TTL,
        ));
        DragOutFilesOutcome::Ready(count)
    }

    /// Current user-facing status for the session `sid` only. Notices never
    /// leak onto another tab's `gfx-status`.
    pub(crate) fn status_text_for(&self, sid: &str, now: Instant) -> Option<String> {
        if self.sid.as_deref() != Some(sid) {
            return None;
        }
        if self.status == DragOutStatus::Pending {
            return Some(if self.request_sent {
                "正在等待远端返回文件（完成后点击「拖出文件」）…".into()
            } else {
                "正在请求远端复制所选文件（Ctrl+C）…".into()
            });
        }
        self.notice
            .as_ref()
            .filter(|(_, expires)| now < *expires)
            .map(|(text, _)| text.clone())
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }
}

impl Default for DragOutTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Default)]
struct DragGestureState {
    sid: Option<String>,
    start: Option<(f32, f32)>,
    last: (f32, f32),
}

impl DragGestureState {
    fn reset(&mut self) {
        self.sid = None;
        self.start = None;
        self.last = (0.0, 0.0);
    }

    fn begin(&mut self, sid: &str, x: f32, y: f32) {
        if !(x.is_finite() && y.is_finite()) {
            self.reset();
            return;
        }
        self.sid = Some(sid.to_string());
        self.start = Some((x, y));
        self.last = (x, y);
    }

    fn update(&mut self, sid: &str, x: f32, y: f32) {
        if self.start.is_some()
            && self.sid.as_deref() == Some(sid)
            && x.is_finite()
            && y.is_finite()
        {
            self.last = (x, y);
        }
    }

    fn current_for(&self, sid: &str) -> Option<((f32, f32), (f32, f32))> {
        if self.sid.as_deref() == Some(sid) {
            self.start.map(|start| (start, self.last))
        } else {
            None
        }
    }

    fn finish_for(&mut self, sid: &str) -> Option<((f32, f32), (f32, f32))> {
        let out = self.current_for(sid);
        self.reset();
        out
    }
}

/// True when a pointer coordinate (relative to the graphics canvas) has left
/// the canvas by more than a sub-pixel tolerance. Winit keeps delivering
/// captured moves outside the window while the left button is held, so this
/// is the primary "dragged out of the canvas" signal; pointer-leave on window
/// exit remains a fallback.
fn point_outside_canvas(g: GfxGeometry, x: f32, y: f32) -> bool {
    !(x.is_finite() && y.is_finite())
        || x < -0.5
        || y < -0.5
        || x > g.width + 0.5
        || y > g.height + 0.5
}

fn drag_distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    (dx * dx + dy * dy).sqrt()
}

/// Pure gesture eligibility check shared with unit tests. Only an RDP drag
/// with the left button held that moved past the threshold counts; plain
/// hover/movement or VNC pointer gestures never trigger a remote copy.
fn drag_out_gesture_eligible(
    proto: GfxProtocol,
    left_held: bool,
    start: (f32, f32),
    last: (f32, f32),
) -> bool {
    proto == GfxProtocol::Rdp
        && left_held
        && start.0.is_finite()
        && start.1.is_finite()
        && last.0.is_finite()
        && last.1.is_finite()
        && drag_distance(start, last) >= DRAG_OUT_THRESHOLD_PX
}

/// Build the ordered RDP Ctrl+C key events used to ask the remote clipboard
/// agent (rdpclip) to publish the currently selected files.
fn request_remote_copy_shortcut(input: &mut GfxInputState) -> Vec<InputEvent> {
    let ctrl = GfxModifiers {
        ctrl: true,
        ..Default::default()
    };
    let mut out = Vec::new();
    out.extend(input.handle_key("\u{11}", ctrl, true, false, None));
    out.extend(input.handle_key("c", ctrl, true, false, None));
    out.extend(input.handle_key("c", ctrl, false, false, None));
    out.extend(input.handle_key("\u{11}", ctrl, false, false, None));
    out
}

// ── coordinate mapping & image conversion ───────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GfxGeometry {
    pub width: f32,
    pub height: f32,
    pub origin_x: f32,
    pub origin_y: f32,
}

pub(crate) fn map_view_point_to_fb(
    view_width: f32,
    view_height: f32,
    fb_width: u16,
    fb_height: u16,
    x: f32,
    y: f32,
) -> Option<(u16, u16)> {
    if !(view_width.is_finite()
        && view_height.is_finite()
        && x.is_finite()
        && y.is_finite()
        && view_width > 0.0
        && view_height > 0.0
        && fb_width > 0
        && fb_height > 0)
    {
        return None;
    }
    let vw = view_width.floor().max(1.0) as u32;
    let vh = view_height.floor().max(1.0) as u32;
    let xi = (x.floor().max(0.0) as i32).min(vw as i32 - 1);
    let yi = (y.floor().max(0.0) as i32).min(vh as i32 - 1);
    DisplayTransform::fit(vw, vh, fb_width, fb_height).view_to_fb(xi, yi)
}

pub(crate) fn map_fb_point_to_view(
    view_width: f32,
    view_height: f32,
    fb_width: u16,
    fb_height: u16,
    fx: u16,
    fy: u16,
) -> Option<(i32, i32)> {
    if !(view_width.is_finite() && view_height.is_finite() && view_width > 0.0 && view_height > 0.0)
    {
        return None;
    }
    let vw = view_width.floor().max(1.0) as u32;
    let vh = view_height.floor().max(1.0) as u32;
    DisplayTransform::fit(vw, vh, fb_width, fb_height).fb_to_view(fx, fy)
}

/// Convert top-down tightly packed RGBA8 pixels to a Slint pixel buffer.
/// Slint `Image::from_rgba8` expects straight (non-premultiplied) alpha; we
/// force every alpha channel to 255 so remote frames are always opaque and the
/// Skia software renderer never blends stray transparent pixels.
pub(crate) fn rgba_to_slint_buffer(
    width: u16,
    height: u16,
    rgba: &[u8],
) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let w = usize::from(width);
    let h = usize::from(height);
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(u32::from(width), u32::from(height));
    {
        let dst = buffer.make_mut_bytes();
        dst.copy_from_slice(&rgba[..w * h * 4]);
        for px in dst.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }
    Some(buffer)
}

pub(crate) fn surface_to_slint_image(surface: &FrameSurface) -> Option<Image> {
    if surface.width() == 0 || surface.height() == 0 || surface.rgba().is_empty() {
        return None;
    }
    rgba_to_slint_buffer(surface.width(), surface.height(), surface.rgba()).map(Image::from_rgba8)
}

// ── UI-thread graphics manager ──────────────────────────────────────────────

pub(crate) struct GfxSessionUi {
    sid_num: u32,
    protocol: GfxProtocol,
    surface: FrameSurface,
    subscription: Option<u64>,
    subscribed: bool,
    input: GfxInputState,
    dirty: bool,
    last_full_frame_request: Option<Instant>,
    full_frame_requests: u64,
    frames_applied: u64,
    last_error: Option<String>,
    /// Per-session clipboard poll dedupe so switching tabs cannot inherit or
    /// suppress another session's clipboard state.
    last_polled_files: String,
    last_polled_text: String,
}

impl GfxSessionUi {
    fn new(_service_sid: &str, sid_num: u32, protocol: GfxProtocol) -> Self {
        Self {
            sid_num,
            protocol,
            surface: FrameSurface::new(),
            subscription: None,
            subscribed: false,
            input: GfxInputState::new(protocol),
            dirty: false,
            last_full_frame_request: None,
            full_frame_requests: 0,
            frames_applied: 0,
            last_error: None,
            last_polled_files: String::new(),
            last_polled_text: String::new(),
        }
    }

    fn has_pixels(&self) -> bool {
        self.surface.width() > 0 && self.surface.height() > 0 && !self.surface.rgba().is_empty()
    }

    /// Reset all per-connection buffers when a fresh subscription is created
    /// (first frame, reconnect reusing the same SID). Stale pixels/sequence
    /// numbers and clipboard dedupe from the previous connection must not leak
    /// into the new stream; the next packet is treated as frame 0 of a new
    /// stream and a full frame is requested.
    fn reset_for_resubscribe(&mut self, sid_num: u32, protocol: GfxProtocol) {
        self.sid_num = sid_num;
        self.protocol = protocol;
        self.surface = FrameSurface::new();
        self.input = GfxInputState::new(protocol);
        self.dirty = false;
        self.last_full_frame_request = None;
        self.last_error = None;
        self.last_polled_files.clear();
        self.last_polled_text.clear();
    }

    fn clear_clipboard_poll_state(&mut self) {
        self.last_polled_files.clear();
        self.last_polled_text.clear();
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RemoteFilesState {
    pub dir: String,
    pub files: Vec<String>,
}

/// Metadata for the latest `RdpFilesReceived` notification, used to render the
/// toast action that opens the local landing directory without touching the
/// clipboard again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReceivedFilesNotice {
    pub session_id: String,
    pub dir: String,
    pub files: usize,
    pub copied: u32,
    pub error: Option<String>,
    /// Non-zero toast action kind for this specific notification (0 when the
    /// directory is empty/unavailable); pass to app.rs `notify_action`.
    pub action_kind: i32,
}

/// Toast action kinds for "打开目录" occupy `BASE .. BASE + SLOTS` (above the
/// undo kind 1, strictly below the undo per-tab range `>= 10000`). Each
/// received-files notice gets its own slot so clicking an older toast opens
/// that notification's directory instead of the latest one.
pub(crate) const TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE: i32 = 1_000;
pub(crate) const GFX_OPEN_DIR_ACTION_SLOTS: i32 = 64;

/// Bounded ring of recent received-files directories keyed by toast action
/// kind, so several notifications in flight each open their own directory.
#[derive(Debug, Default)]
struct OpenDirActionSlots {
    actions: VecDeque<(i32, String)>,
    next_slot: i32,
    last_kind: i32,
}

impl OpenDirActionSlots {
    fn register(&mut self, dir: &str) -> i32 {
        if dir.trim().is_empty() {
            // Latest notification has no actionable directory; older slots
            // stay valid for their own already-visible toasts.
            self.last_kind = 0;
            return 0;
        }
        let slot = self.next_slot.rem_euclid(GFX_OPEN_DIR_ACTION_SLOTS);
        self.next_slot = (slot + 1).rem_euclid(GFX_OPEN_DIR_ACTION_SLOTS);
        let kind = TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE + slot;
        self.actions.retain(|(k, _)| *k != kind);
        self.actions.push_back((kind, dir.to_string()));
        while self.actions.len() > GFX_OPEN_DIR_ACTION_SLOTS as usize {
            self.actions.pop_front();
        }
        self.last_kind = kind;
        kind
    }

    fn last_kind(&self) -> i32 {
        self.last_kind
    }

    fn take(&mut self, kind: i32) -> Option<String> {
        let idx = self.actions.iter().position(|(k, _)| *k == kind)?;
        self.actions.remove(idx).map(|(_, dir)| dir)
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

pub(crate) struct GraphicsManager {
    sessions: HashMap<String, GfxSessionUi>,
    geometry: Option<GfxGeometry>,
    presented_sid: Option<String>,
    presented_size: Option<(u16, u16)>,
    status_text: String,
    focus_request_pending: bool,
    focus_request_seq: i32,
    unfocus_request_pending: bool,
    unfocus_request_seq: i32,
    input_focus_sid: Option<String>,
    viewport_pending: Option<(String, u16, u16)>,
    viewport_due: Option<Instant>,
    viewport_reported: Option<(String, u16, u16)>,
    clipboard_write_enabled: bool,
    clipboard_writes: u64,
    images_built: u64,
    bytes_copied: u64,
    last_mouse_move_at: Option<Instant>,
    mouse_moves_sent: u64,
    key_callbacks: u64,
    release_events_sent: u64,
    last_remote_clipboard: Option<(String, String)>,
    last_remote_clipboard_at: Option<Instant>,
    last_remote_files_key: Option<String>,
    last_remote_files_at: Option<Instant>,
    last_files_notice: Option<ReceivedFilesNotice>,
    /// Per-session received files (keyed by service SID) so background tabs
    /// do not overwrite the active tab's chip/drag source.
    remote_files: HashMap<String, RemoteFilesState>,
    /// 自动剪贴板轮询节流（上次轮询时间）。
    last_clipboard_poll: Option<Instant>,
    /// True after a window-level blur until focus/input resumes.
    window_blurred: bool,
    drag_gesture: DragGestureState,
    drag_out: DragOutTracker,
    /// After a drag-out trigger the remote left button was already released at
    /// the gesture origin; swallow the matching physical release so we do not
    /// emit a duplicate/clamped MouseButton(up) when the user lets go outside.
    swallow_left_up: bool,
    /// Throttles retries when `subscribe_gfx` fails for the same session.
    last_subscribe_attempt: Option<(String, Instant)>,
    /// Recent notification action slots → local landing directory.
    open_dir_actions: OpenDirActionSlots,
}

impl GraphicsManager {
    pub(crate) fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            geometry: None,
            presented_sid: None,
            presented_size: None,
            status_text: String::new(),
            focus_request_pending: false,
            focus_request_seq: 0,
            unfocus_request_pending: false,
            unfocus_request_seq: 0,
            input_focus_sid: None,
            viewport_pending: None,
            viewport_due: None,
            viewport_reported: None,
            clipboard_write_enabled: true,
            clipboard_writes: 0,
            images_built: 0,
            bytes_copied: 0,
            last_mouse_move_at: None,
            mouse_moves_sent: 0,
            key_callbacks: 0,
            release_events_sent: 0,
            last_remote_clipboard: None,
            last_remote_clipboard_at: None,
            last_remote_files_key: None,
            last_remote_files_at: None,
            last_files_notice: None,
            remote_files: HashMap::new(),
            last_clipboard_poll: None,
            window_blurred: false,
            drag_gesture: DragGestureState::default(),
            drag_out: DragOutTracker::new(),
            swallow_left_up: false,
            last_subscribe_attempt: None,
            open_dir_actions: OpenDirActionSlots::default(),
        }
    }
}

impl Default for GraphicsManager {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_sid_num(sid: &str) -> Option<u32> {
    sid.parse::<u64>().ok().map(|v| v as u32)
}

fn modal_open(st: &Inner) -> bool {
    st.settings_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
        || st.command_open
        || st.right_panel_input_focused
}

fn active_graphics_info(
    st: &Inner,
) -> Option<(Option<String>, Protocol, Phase, String, Option<String>)> {
    if st.page != 1 {
        return None;
    }
    let idx = st.active_index()?;
    let s = &st.sessions[idx];
    if !s.graphics() {
        return None;
    }
    Some((
        s.service_sid.clone(),
        s.protocol,
        s.phase,
        s.name.clone(),
        s.error.clone(),
    ))
}

fn active_gfx_sid(st: &Inner) -> Option<String> {
    let (sid, _, phase, _, _) = active_graphics_info(st)?;
    if phase == Phase::Ready {
        sid
    } else {
        None
    }
}

fn spawn_full_frame_request(st: &mut Inner, sid: &str) {
    let service = st.backend.service().clone();
    let sid_owned = sid.to_string();
    st.backend.handle().spawn(async move {
        // Errors (session gone / fake sid in selftest) are intentionally silent.
        let _ = service.request_full_frame(&sid_owned).await;
    });
}

fn schedule_full_frame_request(st: &mut Inner, sid: &str, force: bool) {
    let now = Instant::now();
    let Some(entry) = st.graphics.sessions.get_mut(sid) else {
        return;
    };
    if !force
        && entry
            .last_full_frame_request
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(600))
    {
        return;
    }
    entry.last_full_frame_request = Some(now);
    entry.full_frame_requests += 1;
    entry.surface.mark_full_frame_requested();
    spawn_full_frame_request(st, sid);
}

fn ensure_subscribed(st: &mut Inner, sid: &str, proto: GfxProtocol) {
    if st.graphics.sessions.get(sid).is_some_and(|g| g.subscribed) {
        return;
    }
    let now = Instant::now();
    if st
        .graphics
        .last_subscribe_attempt
        .as_ref()
        .is_some_and(|(s, t)| s == sid && now.duration_since(*t) < Duration::from_millis(500))
    {
        return;
    }
    st.graphics.last_subscribe_attempt = Some((sid.to_string(), now));
    let Some(sid_num) = parse_sid_num(sid) else {
        eprintln!("[gfx] 无效图形会话 id: {sid}");
        return;
    };
    let sink = Arc::new(DesktopFrameSink::new(
        st.backend.gfx_inbox().clone(),
        sid_num,
    ));
    match st.backend.service().subscribe_gfx(sid, sink) {
        Ok(sub) => {
            let resubscribe = st
                .graphics
                .sessions
                .get(sid)
                .is_some_and(|gs| !gs.subscribed);
            let entry = st
                .graphics
                .sessions
                .entry(sid.to_string())
                .or_insert_with(|| GfxSessionUi::new(sid, sid_num, proto));
            if resubscribe {
                entry.reset_for_resubscribe(sid_num, proto);
            }
            entry.protocol = proto;
            entry.input.set_protocol(proto);
            entry.subscription = Some(sub);
            entry.subscribed = true;
            if st
                .graphics
                .viewport_reported
                .as_ref()
                .is_some_and(|(s, _, _)| s == sid)
            {
                // New subscription/runtime needs its viewport reported again.
                st.graphics.viewport_reported = None;
            }
            st.graphics.remote_files.remove(sid);
            st.graphics.last_subscribe_attempt = None;
            // Initial complete frame (JGF1 seq starts at 0 for the new subscription).
            schedule_full_frame_request(st, sid, true);
        }
        Err(e) => {
            eprintln!("[gfx] 订阅会话 {sid} 图形帧失败：{e}");
            let entry = st
                .graphics
                .sessions
                .entry(sid.to_string())
                .or_insert_with(|| GfxSessionUi::new(sid, sid_num, proto));
            entry.protocol = proto;
            entry.input.set_protocol(proto);
            entry.subscribed = false;
        }
    }
}

/// Create the subscription + FrameSurface for a freshly-ready RDP/VNC session.
/// FTP/SMB/SERIAL/LOCAL/SSH sessions never enter the graphics path.
pub(crate) fn on_session_ready(st: &mut Inner, session_idx: usize) {
    let info = {
        let Some(s) = st.sessions.get(session_idx) else {
            return;
        };
        if !s.graphics() || s.phase != Phase::Ready {
            return;
        }
        let Some(sid) = s.service_sid.clone() else {
            return;
        };
        let Some(proto) = GfxProtocol::from_protocol(s.protocol) else {
            return;
        };
        (sid, proto)
    };
    let (sid, proto) = info;
    ensure_subscribed(st, &sid, proto);
}

fn ensure_active_subscription(st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let (ready_graphcis, sid, proto) = {
        let s = &st.sessions[idx];
        (
            s.graphics() && s.phase == Phase::Ready,
            s.service_sid.clone(),
            GfxProtocol::from_protocol(s.protocol),
        )
    };
    if ready_graphcis {
        if let (Some(sid), Some(proto)) = (sid, proto) {
            if st
                .graphics
                .sessions
                .get(&sid)
                .is_none_or(|gs| !gs.subscribed)
            {
                ensure_subscribed(st, &sid, proto);
            }
        }
    }
}

fn send_events(st: &mut Inner, sid: &str, proto: GfxProtocol, events: Vec<InputEvent>) -> usize {
    let count = events.len();
    if events.is_empty() {
        return 0;
    }
    let target = proto.target().to_string();
    for ev in events {
        st.backend
            .spawn_gfx_input(sid.to_string(), target.clone(), ev);
    }
    count
}

fn release_input_for(st: &mut Inner, sid: &str) {
    let (proto, events) = match st.graphics.sessions.get_mut(sid) {
        Some(gs) => {
            let proto = gs.protocol;
            (proto, gs.input.release_all())
        }
        None => return,
    };
    let n = send_events(st, sid, proto, events);
    st.graphics.release_events_sent += n as u64;
}

// ── frame pump & presentation ───────────────────────────────────────────────

/// Drain bounded frame inboxes into every session's CPU `FrameSurface`.
/// Background sessions are still composed (no Slint image is built for them).
pub(crate) fn pump_packets(st: &mut Inner) -> bool {
    let sids: Vec<String> = st.graphics.sessions.keys().cloned().collect();
    let mut changed = false;
    let mut request_full: Vec<String> = Vec::new();

    for sid in sids {
        let Some(sid_num) = parse_sid_num(&sid) else {
            continue;
        };
        let (packets, overflowed) = st.backend.gfx_inbox().take(sid_num);
        if packets.is_empty() && !overflowed {
            continue;
        }
        if overflowed {
            request_full.push(sid.clone());
        }
        let Some(gs) = st.graphics.sessions.get_mut(&sid) else {
            continue;
        };
        for packet in packets {
            match gs.surface.apply_packet(&packet) {
                Ok(outcome) => {
                    gs.frames_applied += 1;
                    gs.last_error = None;
                    if outcome.request_full_frame {
                        gs.surface.mark_full_frame_requested();
                        request_full.push(sid.clone());
                    }
                    if outcome.dirty.is_some() {
                        gs.dirty = true;
                        let _ = gs.surface.take_dirty();
                        changed = true;
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    if gs.last_error.as_deref() != Some(msg.as_str()) {
                        eprintln!("[gfx] 丢弃无效 JGF1 帧 (sid {sid}): {msg}");
                        gs.last_error = Some(msg);
                    }
                    request_full.push(sid.clone());
                }
            }
        }
    }

    request_full.sort();
    request_full.dedup();
    for sid in request_full {
        schedule_full_frame_request(st, &sid, true);
    }
    changed
}

fn clear_presented_image(ui: &AppWindow, st: &mut Inner) {
    if st.graphics.presented_sid.is_some()
        || ui.get_gfx_has_frame()
        || !st.graphics.status_text.is_empty()
    {
        if ui.get_gfx_has_frame() || st.graphics.presented_sid.is_some() {
            ui.set_gfx_image(Image::default());
            ui.set_gfx_has_frame(false);
            ui.set_gfx_fb_width(0);
            ui.set_gfx_fb_height(0);
        }
        st.graphics.presented_sid = None;
        st.graphics.presented_size = None;
    }
}

fn queue_viewport(st: &mut Inner, sid: &str) {
    let Some(geom) = st.graphics.geometry else {
        return;
    };
    let w = geom.width.round().clamp(1.0, u16::MAX as f32) as u16;
    let h = geom.height.round().clamp(1.0, u16::MAX as f32) as u16;
    let want = (sid.to_string(), w, h);
    if st.graphics.viewport_reported.as_ref() == Some(&want) {
        return;
    }
    if st.graphics.viewport_pending.as_ref() != Some(&want) {
        st.graphics.viewport_pending = Some(want);
        st.graphics.viewport_due = Some(Instant::now() + Duration::from_millis(300));
    }
}

fn process_due_viewport(st: &mut Inner) {
    let Some(due) = st.graphics.viewport_due else {
        return;
    };
    if Instant::now() < due {
        return;
    }
    let Some((sid, w, h)) = st.graphics.viewport_pending.take() else {
        st.graphics.viewport_due = None;
        return;
    };
    st.graphics.viewport_due = None;
    let proto = st
        .graphics
        .sessions
        .get(&sid)
        .map(|g| g.protocol)
        .or_else(|| {
            active_graphics_info(st)
                .filter(|(s, _, _, _, _)| s.as_deref() == Some(sid.as_str()))
                .and_then(|(_, p, _, _, _)| GfxProtocol::from_protocol(p))
        });
    let spec = st.backend.service().set_gfx_viewport(w, h, Some(&sid));
    st.graphics.viewport_reported = Some((sid.clone(), w, h));
    if let (Some(spec), Some(GfxProtocol::Rdp)) = (spec, proto) {
        let service = st.backend.service().clone();
        let sid_c = sid.clone();
        st.backend.handle().spawn(async move {
            let _ = service
                .resize_session_display(&sid_c, spec.width, spec.height)
                .await;
        });
    }
}

/// Present the active graphics session and push prop/focus updates to Slint.
/// Hidden sessions never build a Slint image; switching back rebuilds the full
/// image from the retained `FrameSurface` (and requests a full frame if absent).
pub(crate) fn sync(ui: &AppWindow, st: &mut Inner) {
    reconcile_drag_out(st);
    let active = active_graphics_info(st);
    let mut status = String::new();
    let mut desired_sid: Option<String> = None;

    match &active {
        None => {
            clear_presented_image(ui, st);
        }
        Some((sid_opt, proto, phase, name, error)) => {
            let proto_name = proto.as_str();
            let ready = *phase == Phase::Ready;
            if ready {
                ensure_active_subscription(st);
                if let Some(sid) = sid_opt.clone() {
                    desired_sid = Some(sid);
                }
            }
            let has_frame = desired_sid
                .as_ref()
                .and_then(|sid| st.graphics.sessions.get(sid))
                .is_some_and(|gs| gs.has_pixels());
            let drag_status = if ready {
                let now = Instant::now();
                desired_sid
                    .as_deref()
                    .and_then(|sid| st.graphics.drag_out.status_text_for(sid, now))
            } else {
                None
            };

            status = match phase {
                Phase::Connecting => {
                    format!("正在连接 {proto_name} 会话（TLS / NLA 认证中）…")
                }
                Phase::Failed => {
                    let detail = error
                        .as_deref()
                        .and_then(|e| e.lines().next())
                        .unwrap_or("连接失败");
                    if detail.is_empty() {
                        "连接失败，请检查地址与凭证".to_string()
                    } else {
                        format!("连接失败：{detail}")
                    }
                }
                Phase::Disconnected => format!("会话「{name}」已断开"),
                Phase::Ready => {
                    if has_frame {
                        // Transient drag-out progress/notice shares gfx-status;
                        // terminal_host renders it as an overlay above the frame.
                        drag_status.unwrap_or_default()
                    } else {
                        "等待远端画面…".to_string()
                    }
                }
            };

            let mut build_image: Option<Image> = None;
            let mut size: Option<(u16, u16)> = None;
            let mut want_full_frame = false;
            if let Some(sid) = desired_sid.as_deref() {
                if let Some(gs) = st.graphics.sessions.get_mut(sid) {
                    if gs.has_pixels()
                        && (gs.dirty || st.graphics.presented_sid.as_deref() != Some(sid))
                    {
                        build_image = surface_to_slint_image(&gs.surface);
                        size = Some((gs.surface.width(), gs.surface.height()));
                        gs.dirty = false;
                    } else if !gs.has_pixels() && gs.subscribed {
                        // Ask again (throttled) while visible and still waiting for a frame.
                        want_full_frame = gs
                            .last_full_frame_request
                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(1000));
                    }
                }
            }

            if let Some(image) = build_image {
                let (w, h) = size.unwrap_or((0, 0));
                ui.set_gfx_image(image);
                ui.set_gfx_has_frame(true);
                ui.set_gfx_fb_width(i32::from(w));
                ui.set_gfx_fb_height(i32::from(h));
                if let Some(sid) = desired_sid.clone() {
                    st.graphics.presented_sid = Some(sid);
                    st.graphics.presented_size = Some((w, h));
                    st.graphics.images_built += 1;
                    st.graphics.bytes_copied += u64::from(w) * u64::from(h) * 4;
                }
            } else if !has_frame {
                // Connecting / failed / waiting / no pixels: clear any previous image.
                clear_presented_image(ui, st);
                if want_full_frame {
                    if let Some(sid) = desired_sid.clone() {
                        schedule_full_frame_request(st, &sid, false);
                    }
                }
            } else if desired_sid.as_deref() != st.graphics.presented_sid.as_deref() {
                // Active switched to a session with pixels but image build failed (OOM) —
                // clear once; the next pump will retry via dirty/sid mismatch.
                clear_presented_image(ui, st);
            }

            if let Some(sid) = desired_sid.as_deref() {
                queue_viewport(st, sid);
            }
        }
    }

    if st.graphics.status_text != status {
        st.graphics.status_text = status.clone();
        ui.set_gfx_status(status.into());
    }

    if st.graphics.focus_request_pending {
        let allowed = st.page == 1
            && !modal_open(st)
            && active_graphics_info(st).is_some_and(|(_, _, phase, _, _)| phase == Phase::Ready);
        if allowed {
            st.graphics.focus_request_pending = false;
            st.graphics.focus_request_seq = st.graphics.focus_request_seq.wrapping_add(1);
            ui.set_gfx_focus_request(st.graphics.focus_request_seq);
        } else {
            st.graphics.focus_request_pending = false;
        }
    }
    if st.graphics.unfocus_request_pending {
        st.graphics.unfocus_request_pending = false;
        st.graphics.unfocus_request_seq = st.graphics.unfocus_request_seq.wrapping_add(1);
        ui.set_gfx_unfocus_request(st.graphics.unfocus_request_seq);
    }

    push_remote_files_count(ui, st);
    process_due_viewport(st);
}

// ── session lifecycle ───────────────────────────────────────────────────────

fn detach_subscription(st: &mut Inner, sid: &str, release_input: bool) {
    if release_input {
        release_input_for(st, sid);
    }
    if st.graphics.input_focus_sid.as_deref() == Some(sid) {
        st.graphics.input_focus_sid = None;
    }
    let sub = st.graphics.sessions.get_mut(sid).and_then(|gs| {
        gs.subscribed = false;
        gs.subscription.take()
    });
    if let Some(sub) = sub {
        let _ = st.backend.service().unsubscribe_gfx(sid, sub);
    }
    if let Some(gs) = st.graphics.sessions.get(sid) {
        st.backend.gfx_inbox().drop_session(gs.sid_num);
    }
    st.backend.close_gfx_input(sid);
    if st.graphics.presented_sid.as_deref() == Some(sid) {
        st.graphics.presented_sid = None;
        st.graphics.presented_size = None;
    }
    if st
        .graphics
        .viewport_pending
        .as_ref()
        .is_some_and(|(s, _, _)| s == sid)
    {
        st.graphics.viewport_pending = None;
        st.graphics.viewport_due = None;
    }
    if st
        .graphics
        .viewport_reported
        .as_ref()
        .is_some_and(|(s, _, _)| s == sid)
    {
        st.graphics.viewport_reported = None;
    }
}

/// Session disconnected/failed: stop frame subscription and release remote input.
pub(crate) fn on_session_state(st: &mut Inner, sid: &str, state: &str) {
    if matches!(state, "failed" | "disconnected") {
        detach_subscription(st, sid, true);
        st.graphics.remote_files.remove(sid);
        st.graphics.last_clipboard_poll = None;
        st.graphics
            .drag_out
            .cancel(Some(sid), "会话已断开", Instant::now());
        if st.graphics.drag_gesture.sid.as_deref() == Some(sid) {
            st.graphics.drag_gesture.reset();
        }
        if st.graphics.input_focus_sid.as_deref() == Some(sid) {
            st.graphics.input_focus_sid = None;
        }
        if active_gfx_sid(st).as_deref() == Some(sid) {
            st.graphics.unfocus_request_pending = true;
        }
    } else if matches!(state, "active" | "ready") {
        // Some external sessions transition without SessionReady; ensure a
        // subscription for a ready graphics session even if it is in a
        // background tab (or if an earlier subscribe attempt failed).
        let proto = st
            .sessions
            .iter()
            .find(|s| {
                s.service_sid.as_deref() == Some(sid) && s.graphics() && s.phase == Phase::Ready
            })
            .and_then(|s| GfxProtocol::from_protocol(s.protocol));
        if let Some(proto) = proto {
            ensure_subscribed(st, sid, proto);
        }
        ensure_active_subscription(st);
    }
}

/// Tab closed: release all queued input, unsubscribe, drop inbox queue and surface.
pub(crate) fn on_tab_closed(st: &mut Inner, service_sid: Option<&str>) {
    let Some(sid) = service_sid else {
        return;
    };
    let release = {
        let Some(gs) = st.graphics.sessions.get_mut(sid) else {
            st.backend.close_gfx_input(sid);
            return;
        };
        gs.input.release_all()
    };
    if let Some(gs) = st.graphics.sessions.get(sid) {
        let proto = gs.protocol;
        let n = send_events(st, sid, proto, release);
        st.graphics.release_events_sent += n as u64;
    }
    detach_subscription(st, sid, false);
    st.graphics
        .drag_out
        .cancel(Some(sid), "标签已关闭", Instant::now());
    if st.graphics.drag_gesture.sid.as_deref() == Some(sid) {
        st.graphics.drag_gesture.reset();
    }
    st.graphics.remote_files.remove(sid);
    st.graphics.last_clipboard_poll = None;
    if let Some(gs) = st.graphics.sessions.remove(sid) {
        st.backend.gfx_inbox().drop_session(gs.sid_num);
    }
    if st.graphics.input_focus_sid.as_deref() == Some(sid) {
        st.graphics.input_focus_sid = None;
    }
    if st.graphics.presented_sid.as_deref() == Some(sid) {
        st.graphics.presented_sid = None;
        st.graphics.presented_size = None;
    }
    if st
        .graphics
        .viewport_reported
        .as_ref()
        .is_some_and(|(s, _, _)| s == sid)
    {
        st.graphics.viewport_reported = None;
    }
    if st
        .graphics
        .viewport_pending
        .as_ref()
        .is_some_and(|(s, _, _)| s == sid)
    {
        st.graphics.viewport_pending = None;
        st.graphics.viewport_due = None;
    }
}

/// Release every graphics subscription/input before backend shutdown.
pub(crate) fn shutdown(st: &mut Inner) {
    let sids: Vec<String> = st.graphics.sessions.keys().cloned().collect();
    for sid in &sids {
        release_input_for(st, sid);
        let sub = st
            .graphics
            .sessions
            .get_mut(sid)
            .and_then(|gs| gs.subscription.take());
        if let Some(sub) = sub {
            let _ = st.backend.service().unsubscribe_gfx(sid, sub);
        }
        st.backend.close_gfx_input(sid);
    }
    for (_, gs) in st.graphics.sessions.drain() {
        st.backend.gfx_inbox().drop_session(gs.sid_num);
    }
    st.backend.gfx_inbox().clear();
    st.graphics.input_focus_sid = None;
    st.graphics.presented_sid = None;
    st.graphics.presented_size = None;
    st.graphics.focus_request_pending = false;
    st.graphics.unfocus_request_pending = false;
    st.graphics.viewport_pending = None;
    st.graphics.viewport_due = None;
    st.graphics.viewport_reported = None;
    st.graphics.remote_files.clear();
    st.graphics.last_files_notice = None;
    st.graphics.last_clipboard_poll = None;
    st.graphics.last_remote_clipboard = None;
    st.graphics.last_remote_clipboard_at = None;
    st.graphics.last_remote_files_key = None;
    st.graphics.last_remote_files_at = None;
    st.graphics.window_blurred = false;
    st.graphics.drag_gesture.reset();
    st.graphics.drag_out.reset();
    st.graphics.swallow_left_up = false;
    st.graphics.last_subscribe_attempt = None;
    st.graphics.open_dir_actions.clear();
}

// ── focus ───────────────────────────────────────────────────────────────────

/// Clear per-session clipboard poll/dedupe memory and the throttle timestamp.
/// Called on modal/focus transitions and window blur so no stale snapshot from
/// a previous focus period or tab suppresses the next sync.
fn clear_clipboard_bridge_memory(st: &mut Inner) {
    st.graphics.last_clipboard_poll = None;
    for gs in st.graphics.sessions.values_mut() {
        gs.clear_clipboard_poll_state();
    }
}

fn cancel_drag_out_unless_active(st: &mut Inner, reason: &str) {
    if !st.graphics.drag_out.is_pending() {
        return;
    }
    let active = active_gfx_sid(st);
    let still_matches = match (active.as_deref(), st.graphics.drag_out.sid()) {
        (Some(active_sid), Some(flow_sid)) => {
            active_sid == flow_sid
                && st
                    .graphics
                    .sessions
                    .get(active_sid)
                    .is_some_and(|gs| gs.protocol == GfxProtocol::Rdp)
        }
        _ => false,
    };
    if !still_matches {
        st.graphics.drag_out.cancel(None, reason, Instant::now());
    }
}

/// Called from `terminal::request_focus` (tab select / session ready / dialogs closed).
pub(crate) fn request_focus(st: &mut Inner) {
    cancel_drag_out_unless_active(st, "会话已切换");
    let Some(sid) = active_gfx_sid(st) else {
        // Active tab is a terminal/other session (or no graphics session): release
        // any remote keys/buttons held by the previously focused graphics tab.
        if let Some(old) = st.graphics.input_focus_sid.take() {
            release_input_for(st, &old);
        }
        st.graphics.focus_request_pending = false;
        st.graphics.drag_gesture.reset();
        st.graphics.last_clipboard_poll = None;
        return;
    };
    if st.graphics.input_focus_sid.as_deref() != Some(sid.as_str()) {
        if let Some(old) = st.graphics.input_focus_sid.take() {
            release_input_for(st, &old);
        }
        st.graphics.last_clipboard_poll = None;
    }
    if !modal_open(st) {
        st.graphics.focus_request_pending = true;
    }
}

/// Called from `terminal::clear_focus` (settings/search/dialog open, back home).
pub(crate) fn clear_focus(st: &mut Inner) {
    let sid = st
        .graphics
        .input_focus_sid
        .take()
        .or_else(|| active_gfx_sid(st));
    if let Some(sid) = sid {
        release_input_for(st, &sid);
    }
    st.graphics.focus_request_pending = false;
    st.graphics.unfocus_request_pending = true;
    st.graphics.drag_gesture.reset();
    st.graphics
        .drag_out
        .cancel(None, "焦点已转移到其他界面", Instant::now());
    clear_clipboard_bridge_memory(st);
}

pub(crate) fn on_focus_changed(st: &mut Inner, focused: bool) {
    if focused {
        // The graphics surface owns keyboard/pointer focus again.
        st.graphics.window_blurred = false;
        st.right_panel_input_focused = false;
        if let Some(sid) = active_gfx_sid(st) {
            if st.graphics.input_focus_sid.as_deref() != Some(sid.as_str()) {
                if let Some(old) = st.graphics.input_focus_sid.take() {
                    release_input_for(st, &old);
                }
                st.graphics.last_clipboard_poll = None;
            }
            st.graphics.input_focus_sid = Some(sid);
        }
    } else {
        if let Some(sid) = st.graphics.input_focus_sid.take() {
            release_input_for(st, &sid);
        }
        st.graphics.drag_gesture.reset();
        st.graphics
            .drag_out
            .cancel(None, "画布失去焦点", Instant::now());
        st.graphics.last_clipboard_poll = None;
        for gs in st.graphics.sessions.values_mut() {
            gs.clear_clipboard_poll_state();
        }
    }
}

/// Window focus lost (from slint_term host Focus event): release remote keys/buttons,
/// pause clipboard polling/writes, cancel a pending drag-out and reset poll memory.
pub(crate) fn on_window_blur(st: &mut Inner) {
    st.graphics.window_blurred = true;
    let sids: Vec<String> = st.graphics.sessions.keys().cloned().collect();
    for sid in sids {
        release_input_for(st, &sid);
    }
    st.graphics.drag_gesture.reset();
    st.graphics
        .drag_out
        .cancel(None, "窗口失去焦点", Instant::now());
    clear_clipboard_bridge_memory(st);
}

/// Optional app.rs hook for `HostInputEvent::Focus(true)`: resume the clipboard
/// bridge promptly. Without this hook, the next pointer/key/focus event on the
/// graphics surface resumes it as well.
#[allow(dead_code)]
pub(crate) fn on_window_focus(st: &mut Inner) {
    st.graphics.window_blurred = false;
    st.graphics.last_clipboard_poll = None;
    clear_clipboard_bridge_memory(st);
}

// ── pointer / wheel / keyboard callbacks ────────────────────────────────────

fn current_fb(st: &Inner, sid: &str) -> Option<(u16, u16)> {
    let gs = st.graphics.sessions.get(sid)?;
    if gs.has_pixels() {
        Some((gs.surface.width(), gs.surface.height()))
    } else {
        None
    }
}

fn map_client_point(st: &Inner, sid: &str, x: f32, y: f32) -> Option<(u16, u16)> {
    let geom = st.graphics.geometry?;
    let (fw, fh) = current_fb(st, sid)?;
    map_view_point_to_fb(geom.width, geom.height, fw, fh, x, y)
}

fn ready_active_gfx(st: &Inner) -> Option<(String, GfxProtocol)> {
    if modal_open(st) {
        return None;
    }
    let (sid, proto, phase, _, _) = active_graphics_info(st)?;
    if phase != Phase::Ready {
        return None;
    }
    let sid = sid?;
    Some((sid, GfxProtocol::from_protocol(proto)?))
}

fn ensure_session_entry(st: &mut Inner, sid: &str, proto: GfxProtocol) -> bool {
    if let Some(gs) = st.graphics.sessions.get_mut(sid) {
        gs.protocol = proto;
        gs.input.set_protocol(proto);
        return true;
    }
    // No subscription yet (e.g. should not happen for ready sessions); still allow input.
    st.graphics.sessions.insert(
        sid.to_string(),
        GfxSessionUi::new(sid, parse_sid_num(sid).unwrap_or(0), proto),
    );
    true
}

fn advance_drag_out(st: &mut Inner) {
    let now = Instant::now();
    while let Some(action) = st.graphics.drag_out.poll(now) {
        match action {
            DragOutAction::RequestCopy => {
                let Some(sid) = st.graphics.drag_out.sid().map(str::to_string) else {
                    break;
                };
                let proto = st.graphics.sessions.get(&sid).map(|gs| gs.protocol);
                if proto != Some(GfxProtocol::Rdp) {
                    st.graphics
                        .drag_out
                        .cancel(Some(&sid), "当前会话不支持文件拖出", now);
                    continue;
                }
                let events = match st.graphics.sessions.get_mut(&sid) {
                    Some(gs) => request_remote_copy_shortcut(&mut gs.input),
                    None => Vec::new(),
                };
                if events.is_empty() {
                    st.graphics.drag_out.cancel(Some(&sid), "会话未就绪", now);
                    continue;
                }
                send_events(st, &sid, GfxProtocol::Rdp, events);
                break;
            }
            DragOutAction::TimedOut => break,
        }
    }
}

fn reconcile_drag_out(st: &mut Inner) {
    cancel_drag_out_unless_active(st, "会话已切换");
    advance_drag_out(st);
}

/// Release the remote drag (Esc + left up at the gesture origin) and arm the
/// asynchronous remote copy request. Returns true when the gesture qualified.
fn trigger_drag_out(
    st: &mut Inner,
    sid: &str,
    proto: GfxProtocol,
    start: (f32, f32),
    last: (f32, f32),
) -> bool {
    let left_held = st
        .graphics
        .sessions
        .get(sid)
        .is_some_and(|gs| gs.input.is_button_pressed(0));
    if !drag_out_gesture_eligible(proto, left_held, start, last) {
        return false;
    }
    let start_fb = map_client_point(st, sid, start.0, start.1);
    let events = match st.graphics.sessions.get_mut(sid) {
        Some(gs) => {
            // Same sequence as the legacy canvas leave handler: Esc cancels the
            // remote drag, then the held left button is released at the gesture
            // origin so the remote selection stays intact for Ctrl+C.
            let mut events = Vec::new();
            let no_mods = GfxModifiers::default();
            events.extend(gs.input.handle_key("\u{1b}", no_mods, true, false, None));
            events.extend(gs.input.handle_key("\u{1b}", no_mods, false, false, None));
            if gs.input.is_button_pressed(0) {
                let (fx, fy) = start_fb.unwrap_or(gs.input.last_mouse);
                if let Some(ev) = gs.input.mouse_button_event(0, false, fx, fy) {
                    events.push(ev);
                }
            }
            events.extend(gs.input.release_buttons());
            events
        }
        None => return false,
    };
    let n = send_events(st, sid, proto, events);
    st.graphics.release_events_sent += n as u64;
    st.graphics.drag_out.begin(sid, Instant::now());
    st.graphics.swallow_left_up = true;
    true
}

/// Primary drag-out trigger: captured moves keep arriving with canvas-relative
/// coordinates after the pointer leaves the graphics area (and even the
/// window), so crossing the canvas bounds while the left drag exceeds the
/// threshold is detected without waiting for a leave event.
fn check_drag_out_motion(st: &mut Inner, sid: &str, proto: GfxProtocol, x: f32, y: f32) -> bool {
    let Some(geom) = st.graphics.geometry else {
        return false;
    };
    if !point_outside_canvas(geom, x, y) {
        return false;
    }
    let Some((start, last)) = st.graphics.drag_gesture.current_for(sid) else {
        return false;
    };
    if !drag_out_gesture_eligible(proto, true, start, last) {
        return false;
    }
    let _ = st.graphics.drag_gesture.finish_for(sid);
    trigger_drag_out(st, sid, proto, start, last)
}

/// Slint pointer event: kind 0=down 1=up 2=move 3=cancel; button 0=left 1=middle 2=right
/// (3=back 4=forward -> ignored, InputEvent supports 0..2 only).
pub(crate) fn on_pointer(st: &mut Inner, x: f32, y: f32, kind: i32, button: i32) {
    st.right_panel_input_focused = false;
    st.graphics.window_blurred = false;
    let Some((sid, proto)) = ready_active_gfx(st) else {
        st.graphics.drag_gesture.reset();
        return;
    };
    ensure_session_entry(st, &sid, proto);
    if kind == 0 {
        // A new click while waiting for remote files cancels the old request.
        if st.graphics.drag_out.is_pending() {
            st.graphics
                .drag_out
                .cancel(None, "重新点击画布", Instant::now());
        }
        st.graphics.drag_gesture.reset();
        st.graphics.swallow_left_up = false;
    }
    let swallow_left = kind == 1 && button == 0 && st.graphics.swallow_left_up;
    if swallow_left {
        st.graphics.swallow_left_up = false;
    }
    if st.graphics.input_focus_sid.as_deref() != Some(sid.as_str()) {
        if let Some(old) = st.graphics.input_focus_sid.take() {
            release_input_for(st, &old);
        }
        st.graphics.input_focus_sid = Some(sid.clone());
    }
    let mapped = map_client_point(st, &sid, x, y);
    let events = if swallow_left {
        // The remote left button was already released at the drag-out origin;
        // ignore the matching physical release so no clamped duplicate is sent.
        Vec::new()
    } else {
        let Some(gs) = st.graphics.sessions.get_mut(&sid) else {
            return;
        };
        match kind {
            0 => {
                // down
                if (0..=2).contains(&button) {
                    if let Some((fx, fy)) = mapped {
                        gs.input
                            .mouse_button_event(button as u8, true, fx, fy)
                            .into_iter()
                            .collect::<Vec<_>>()
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            }
            1 => {
                // up: use mapped position, or last known position for a drag that
                // left the image/letterbox; never emit an up for a button that was
                // not pressed (e.g. click wholly inside the letterbox black bars).
                if (0..=2).contains(&button)
                    && (mapped.is_some() || gs.input.is_button_pressed(button as u8))
                {
                    let (fx, fy) = mapped.unwrap_or(gs.input.last_mouse);
                    gs.input
                        .mouse_button_event(button as u8, false, fx, fy)
                        .into_iter()
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                }
            }
            3 => {
                // cancel: release every pressed button
                gs.input.release_buttons()
            }
            _ => Vec::new(),
        }
    };
    match kind {
        0 => {
            if button == 0 && mapped.is_some() {
                st.graphics.drag_gesture.begin(&sid, x, y);
            }
        }
        1 => {
            if button == 0 {
                let _ = st.graphics.drag_gesture.finish_for(&sid);
            }
        }
        2 => {
            st.graphics.drag_gesture.update(&sid, x, y);
            let _ = check_drag_out_motion(st, &sid, proto, x, y);
        }
        3 => {
            st.graphics.swallow_left_up = false;
            let _ = st.graphics.drag_gesture.finish_for(&sid);
        }
        _ => {}
    }
    let _ = send_events(st, &sid, proto, events);
}

pub(crate) fn on_pointer_leave(st: &mut Inner) {
    let Some((sid, proto)) = ready_active_gfx(st) else {
        st.graphics.drag_gesture.reset();
        return;
    };
    let gesture = st.graphics.drag_gesture.finish_for(&sid);
    if let Some((start, last)) = gesture {
        if trigger_drag_out(st, &sid, proto, start, last) {
            return;
        }
    }
    let events = match st.graphics.sessions.get_mut(&sid) {
        Some(gs) => gs.input.release_buttons(),
        None => Vec::new(),
    };
    let n = send_events(st, &sid, proto, events);
    st.graphics.release_events_sent += n as u64;
}

pub(crate) fn on_motion(st: &mut Inner, x: f32, y: f32) {
    st.graphics.window_blurred = false;
    let Some((sid, proto)) = ready_active_gfx(st) else {
        return;
    };
    // Track the raw (possibly out-of-viewport) drag position before motion
    // throttling so the drag-out gesture is never missed on fast drags.
    st.graphics.drag_gesture.update(&sid, x, y);
    if check_drag_out_motion(st, &sid, proto, x, y) {
        return;
    }
    let min_interval = match proto {
        GfxProtocol::Vnc => Duration::from_millis(16),
        GfxProtocol::Rdp => Duration::from_millis(25),
    };
    let now = Instant::now();
    if st
        .graphics
        .last_mouse_move_at
        .is_some_and(|t| now.duration_since(t) < min_interval)
    {
        return;
    }
    let Some((fx, fy)) = map_client_point(st, &sid, x, y) else {
        return;
    };
    let event = match st.graphics.sessions.get_mut(&sid) {
        Some(gs) => gs.input.mouse_move_event(fx, fy),
        None => return,
    };
    st.graphics.last_mouse_move_at = Some(now);
    st.graphics.mouse_moves_sent += 1;
    send_events(st, &sid, proto, vec![event]);
}

pub(crate) fn on_wheel(st: &mut Inner, x: f32, y: f32, delta_y: f32) {
    st.graphics.window_blurred = false;
    let Some((sid, proto)) = ready_active_gfx(st) else {
        return;
    };
    let Some((fx, fy)) = map_client_point(st, &sid, x, y) else {
        return;
    };
    let events = match st.graphics.sessions.get_mut(&sid) {
        Some(gs) => gs.input.mouse_wheel_events(delta_y, fx, fy),
        None => return,
    };
    send_events(st, &sid, proto, events);
}

pub(crate) fn on_key(
    st: &mut Inner,
    text: &str,
    ctrl: bool,
    shift: bool,
    alt: bool,
    meta: bool,
    pressed: bool,
    repeat: bool,
) {
    if pressed {
        st.graphics.window_blurred = false;
        if text == "\u{1b}" && st.graphics.drag_out.is_pending() {
            st.graphics
                .drag_out
                .cancel(None, "用户按 Esc", Instant::now());
        }
    }
    let Some((sid, proto)) = ready_active_gfx(st) else {
        return;
    };
    ensure_session_entry(st, &sid, proto);
    if st.graphics.input_focus_sid.as_deref() != Some(sid.as_str()) {
        if let Some(old) = st.graphics.input_focus_sid.take() {
            release_input_for(st, &old);
        }
        st.graphics.input_focus_sid = Some(sid.clone());
    }
    st.graphics.key_callbacks += 1;
    let mods = GfxModifiers {
        shift,
        ctrl,
        alt,
        meta,
    };
    let paste_clipboard = if pressed && is_paste_key(text, mods, proto) {
        read_clipboard_text()
    } else {
        None
    };
    let events = match st.graphics.sessions.get_mut(&sid) {
        Some(gs) => gs
            .input
            .handle_key(text, mods, pressed, repeat, paste_clipboard.as_deref()),
        None => return,
    };
    send_events(st, &sid, proto, events);
}

pub(crate) fn on_geometry(
    ui: &AppWindow,
    st: &mut Inner,
    width: f32,
    height: f32,
    origin_x: f32,
    origin_y: f32,
) {
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return;
    }
    let geom = GfxGeometry {
        width,
        height,
        origin_x,
        origin_y,
    };
    if st.graphics.geometry.is_some_and(|old| {
        (old.width - geom.width).abs() < 0.5
            && (old.height - geom.height).abs() < 0.5
            && (old.origin_x - geom.origin_x).abs() < 0.5
            && (old.origin_y - geom.origin_y).abs() < 0.5
    }) {
        return;
    }
    st.graphics.geometry = Some(geom);
    if let Some(sid) = active_gfx_sid(st) {
        queue_viewport(st, &sid);
    }
    sync(ui, st);
}

// ── clipboard / remote file events ──────────────────────────────────────────

fn recent_remote_clipboard_matches(st: &Inner, text: &str, now: Instant) -> bool {
    st.graphics
        .last_remote_clipboard_at
        .is_some_and(|at| now.duration_since(at) < RECENT_REMOTE_CLIPBOARD_TTL)
        && st
            .graphics
            .last_remote_clipboard
            .as_ref()
            .is_some_and(|(_, last)| last == text)
}

fn recent_remote_files_matches(st: &Inner, key: &str, now: Instant) -> bool {
    st.graphics
        .last_remote_files_at
        .is_some_and(|at| now.duration_since(at) < RECENT_REMOTE_FILES_TTL)
        && st.graphics.last_remote_files_key.as_deref() == Some(key)
}

/// Whether remote clipboard/files output is allowed to affect this app right
/// now: RDP tab active, graphics surface owns focus, no modal/file/right-panel
/// input focused and the window is not known to be blurred.
fn clipboard_bridge_session(st: &Inner) -> Option<(String, GfxProtocol)> {
    // `modal_open` already covers right-panel input focus; file-panel inputs
    // clear `input_focus_sid` through the graphics FocusScope focus event.
    if st.page != 1 || modal_open(st) || st.graphics.window_blurred {
        return None;
    }
    let sid = active_gfx_sid(st)?;
    if st.graphics.input_focus_sid.as_deref() != Some(sid.as_str()) {
        return None;
    }
    let gs = st.graphics.sessions.get(&sid)?;
    if gs.protocol != GfxProtocol::Rdp {
        return None;
    }
    Some((sid, gs.protocol))
}

/// `Event::RdpClipboard` → write remote text to the local system clipboard.
/// Only the currently active, focused RDP graphics session may write; when a
/// modal/file panel has focus or the window is blurred the event is ignored so
/// a background RDP session cannot overwrite the user's clipboard.
pub(crate) fn on_remote_clipboard(st: &mut Inner, session_id: &str, text: &str) {
    let active = active_gfx_sid(st);
    if active.as_deref() != Some(session_id) {
        return;
    }
    let now = Instant::now();
    let Some(gs) = st.graphics.sessions.get_mut(session_id) else {
        return;
    };
    // Remote state is still recorded per session for Ctrl+V echo suppression.
    gs.input.record_remote_clipboard(text);
    gs.last_polled_text = text.to_string();
    gs.last_polled_files.clear();
    st.graphics.last_remote_clipboard = Some((session_id.to_string(), text.to_string()));
    st.graphics.last_remote_clipboard_at = Some(now);

    let allowed = !st.graphics.window_blurred
        && !modal_open(st)
        && st.graphics.input_focus_sid.as_deref() == Some(session_id);
    if !allowed {
        eprintln!("[gfx] 忽略非聚焦/失焦图形会话的剪贴板写入 (sid {session_id})");
        return;
    }
    if st.graphics.clipboard_write_enabled {
        match jsh_clipboard::write_text(text) {
            Ok(()) => st.graphics.clipboard_writes += 1,
            Err(e) => eprintln!("[gfx] 写入系统剪贴板失败: {e}"),
        }
    }
}

/// Build the user-facing notice for a received-files event, distinguishing
/// clipboard write failure, zero files and partial clipboard write-back.
fn format_remote_files_message(
    count: usize,
    copied: u32,
    error: Option<&str>,
    dir: &str,
) -> String {
    let err = error.map(str::trim).filter(|e| !e.is_empty());
    if let Some(e) = err {
        if count == 0 {
            return format!("未收到可拖出的远端文件：{e}（落地目录：{dir}）");
        }
        return format!(
            "已接收远端文件 {count} 项，但写入本机剪贴板失败：{e}（落地目录：{dir}，仍可点击「拖出文件」手动拖出）"
        );
    }
    if count == 0 {
        return format!("未收到可拖出的远端文件（落地目录为空或不可读：{dir}）");
    }
    let copied_n = copied as usize;
    if copied_n < count {
        let missing = count - copied_n;
        return format!(
            "已接收远端文件 {count} 项：{copied_n} 项已写入本机剪贴板，{missing} 项未写入（落地目录：{dir}）"
        );
    }
    format!("已接收远端文件 {count} 项（已写入本机剪贴板 {copied} 项，目录：{dir}）")
}

/// `Event::RdpFilesReceived`: record per-session received files and outcome.
/// Does not touch the clipboard itself (the service already attempted the
/// write once); returns the user-facing notice.
pub(crate) fn on_remote_files(
    st: &mut Inner,
    session_id: &str,
    dir: &str,
    files: &[String],
    copied: u32,
    error: Option<&str>,
) -> String {
    let count = files.len();
    let now = Instant::now();
    let clean_error = error
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_string);
    let msg = format_remote_files_message(count, copied, clean_error.as_deref(), dir);
    eprintln!("[gfx] {msg} (sid {session_id})");

    let _ = st
        .graphics
        .drag_out
        .on_files(session_id, count, clean_error.as_deref(), now);

    if files.is_empty() {
        // Never keep stale files from an earlier transfer of the same session.
        st.graphics.remote_files.remove(session_id);
    } else {
        st.graphics.remote_files.insert(
            session_id.to_string(),
            RemoteFilesState {
                dir: dir.to_string(),
                files: files.to_vec(),
            },
        );
        // Suppress the automatic poll from immediately announcing the files
        // that the service just wrote into the local clipboard back to remote.
        st.graphics.last_remote_files_key = Some(files.join("\n"));
        st.graphics.last_remote_files_at = Some(now);
    }
    let action_kind = st.graphics.open_dir_actions.register(dir);
    st.graphics.last_files_notice = Some(ReceivedFilesNotice {
        session_id: session_id.to_string(),
        dir: dir.to_string(),
        files: count,
        copied,
        error: clean_error,
        action_kind,
    });
    msg
}

/// The latest received-files notice can expose an "打开目录" toast action
/// whenever it carries a non-empty local directory.
#[allow(dead_code)]
pub(crate) fn received_files_notice_can_open_dir(st: &Inner) -> bool {
    st.graphics.open_dir_actions.last_kind() != 0
}

/// Action kind to pass to app.rs `notify_action` for the most recent received
/// files notice (0 means no directory action is available).
#[allow(dead_code)]
pub(crate) fn received_files_open_dir_action_kind(st: &Inner) -> i32 {
    st.graphics.open_dir_actions.last_kind()
}

#[allow(dead_code)]
pub(crate) fn received_files_notice_for_session<'a>(
    st: &'a Inner,
    sid: &str,
) -> Option<&'a ReceivedFilesNotice> {
    st.graphics
        .last_files_notice
        .as_ref()
        .filter(|n| n.session_id == sid)
}

fn received_files_open_target(notice: Option<&ReceivedFilesNotice>) -> Result<String, String> {
    let Some(notice) = notice else {
        return Err("没有可打开的远端文件接收目录".into());
    };
    let dir = notice.dir.trim();
    if dir.is_empty() {
        return Err("远端文件接收目录为空，无法打开".into());
    }
    Ok(dir.to_string())
}

fn open_directory_external(dir: &str) -> Result<(), String> {
    let path = std::path::Path::new(dir);
    if !path.is_dir() {
        return Err(format!("接收目录不存在或不可访问：{dir}"));
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg(path);
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.spawn().map_err(|e| format!("打开接收目录失败：{e}"))?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("打开接收目录失败：{e}"))?;
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("打开接收目录失败：{e}"))?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Err("当前平台不支持打开目录".into())
}

/// Open the landing directory of the latest received-files notification in
/// the OS file manager. Only invoked from an explicit user action (toast
/// button/callback); never called automatically on file receipt.
#[allow(dead_code)]
pub(crate) fn open_received_files_dir(ui: &AppWindow, st: &mut Inner) -> String {
    let _ = ui;
    let target = received_files_open_target(st.graphics.last_files_notice.as_ref());
    match target {
        Ok(dir) => match open_directory_external(&dir) {
            Ok(()) => format!("已打开远端文件接收目录：{dir}"),
            Err(e) => e,
        },
        Err(e) => e,
    }
}

/// Open the directory attached to a specific toast action kind produced by
/// `received_files_open_dir_action_kind`. Older toasts open their own directory
/// even if a newer files notification has arrived in the meantime.
#[allow(dead_code)]
pub(crate) fn open_received_files_dir_action(
    ui: &AppWindow,
    st: &mut Inner,
    action_kind: i32,
) -> String {
    let _ = ui;
    let Some(dir) = st.graphics.open_dir_actions.take(action_kind) else {
        return "该远端文件通知已过期或已被替换，无法打开原接收目录".into();
    };
    match open_directory_external(&dir) {
        Ok(()) => format!("已打开远端文件接收目录：{dir}"),
        Err(e) => e,
    }
}

/// 窗口逻辑坐标是否落在当前图形视口矩形内（拖入目标命中判断）。
pub(crate) fn point_in_viewport(st: &Inner, pos: (f32, f32)) -> bool {
    st.graphics.geometry.is_some_and(|g| {
        pos.0 >= g.origin_x
            && pos.1 >= g.origin_y
            && pos.0 <= g.origin_x + g.width
            && pos.1 <= g.origin_y + g.height
    })
}

/// 已接收的远端文件（用于真实 OLE 拖出）：返回 (文件列表, 目录)。
pub(crate) fn remote_files_for_drag(st: &Inner) -> Option<(Vec<String>, String)> {
    let sid = active_gfx_sid(st)?;
    let state = st.graphics.remote_files.get(&sid)?;
    if state.files.is_empty() {
        return None;
    }
    Some((state.files.clone(), state.dir.clone()))
}

/// 计算窗口逻辑坐标对应的远端帧坐标（用于文件拖入落点聚焦点击）。
pub(crate) fn drop_focus_point(st: &Inner, sid: &str, pos: (f32, f32)) -> Option<(u16, u16)> {
    let g = st.graphics.geometry?;
    let gs = st.graphics.sessions.get(sid)?;
    if !gs.has_pixels() {
        return None;
    }
    let (px, py) = pos;
    if px < g.origin_x || py < g.origin_y || px > g.origin_x + g.width || py > g.origin_y + g.height
    {
        return None;
    }
    map_view_point_to_fb(
        g.width,
        g.height,
        gs.surface.width(),
        gs.surface.height(),
        px - g.origin_x,
        py - g.origin_y,
    )
}

/// 当前活动图形会话已接收的远端文件数量（工具栏「拖出文件 (N)」徽标）。
pub(crate) fn active_remote_files_count(st: &Inner) -> i32 {
    let Some(active) = active_gfx_sid(st) else {
        return 0;
    };
    st.graphics
        .remote_files
        .get(&active)
        .map(|r| r.files.len() as i32)
        .unwrap_or(0)
}

/// 把活动会话的远端文件数量同步给 UI。
pub(crate) fn push_remote_files_count(ui: &AppWindow, st: &Inner) {
    let n = active_remote_files_count(st);
    if ui.get_gfx_files_count() != n {
        ui.set_gfx_files_count(n);
    }
}

/// 发送一份剪贴板快照到远端（文件优先，其次文本），带去重与回声抑制。
/// 返回 "files" / "text" / "unchanged"。
fn send_clipboard_snapshot(
    st: &mut Inner,
    sid: &str,
    proto: GfxProtocol,
    files: Vec<String>,
    text: Option<String>,
    force: bool,
) -> &'static str {
    if proto != GfxProtocol::Rdp {
        return "unchanged";
    }
    let now = Instant::now();
    if !files.is_empty() {
        let key = files.join("\n");
        let remote_same = st
            .graphics
            .remote_files
            .get(sid)
            .is_some_and(|r| r.files == files);
        let session_dup = st
            .graphics
            .sessions
            .get(sid)
            .is_some_and(|gs| gs.last_polled_files == key);
        let recent_echo = recent_remote_files_matches(st, &key, now);
        if !force && (session_dup || remote_same || recent_echo) {
            if let Some(gs) = st.graphics.sessions.get_mut(sid) {
                gs.last_polled_text.clear();
            }
            return "unchanged";
        }
        if let Some(gs) = st.graphics.sessions.get_mut(sid) {
            gs.last_polled_files = key;
            gs.last_polled_text.clear();
        }
        send_events(st, sid, proto, vec![InputEvent::ClipboardFiles(files)]);
        return "files";
    }
    if let Some(gs) = st.graphics.sessions.get_mut(sid) {
        gs.last_polled_files.clear();
    }
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return "unchanged";
    };
    let (session_dup, remote_same) = match st.graphics.sessions.get(sid) {
        Some(gs) => (
            gs.last_polled_text == text,
            gs.input.last_remote_clipboard() == Some(text.as_str()),
        ),
        None => (false, false),
    };
    let recent_echo = recent_remote_clipboard_matches(st, &text, now);
    if !force && (session_dup || remote_same || recent_echo) {
        if let Some(gs) = st.graphics.sessions.get_mut(sid) {
            gs.last_polled_text = text;
        }
        return "unchanged";
    }
    if let Some(gs) = st.graphics.sessions.get_mut(sid) {
        gs.last_polled_text = text.clone();
        gs.input.last_synced_clipboard = Some(text.clone());
    }
    send_events(st, sid, proto, vec![InputEvent::Clipboard(text)]);
    "text"
}

/// 自动轮询：RDP 图形会话激活且拥有焦点时读取本机剪贴板，仅在与该会话
/// 上次同步/远端回声不同时发送（每会话独立去重）。
pub(crate) fn poll_rdp_clipboard(st: &mut Inner) {
    let Some((sid, proto)) = clipboard_bridge_session(st) else {
        return;
    };
    let files = match jsh_clipboard::read_files() {
        Ok(files) => files,
        Err(e) => {
            // File-list access can be unavailable on some platforms while text
            // still works; fall through to text and keep the failure non-fatal.
            let _ = e;
            Vec::new()
        }
    };
    let text = if files.is_empty() {
        jsh_clipboard::read_text().ok().flatten()
    } else {
        None
    };
    let _ = send_clipboard_snapshot(st, &sid, proto, files, text, false);
}

/// 自检：使用注入快照驱动自动同步/去重逻辑（不读写系统剪贴板）。
pub(crate) fn poll_clipboard_snapshot_for_test(
    st: &mut Inner,
    files: Vec<String>,
    text: Option<String>,
) -> &'static str {
    let Some(sid) = active_gfx_sid(st) else {
        return "unchanged";
    };
    let proto = match st.graphics.sessions.get(&sid) {
        Some(gs) if gs.protocol == GfxProtocol::Rdp => gs.protocol,
        _ => return "unchanged",
    };
    send_clipboard_snapshot(st, &sid, proto, files, text, false)
}

/// 自检：切换自动轮询禁用状态。
/// 每秒轮询一次本机剪贴板并同步到活动 RDP 会话。
pub(crate) fn maybe_poll_rdp_clipboard(st: &mut Inner) {
    // Keep the drag-out state machine advancing even if clipboard polling is
    // disabled for tests; `sync` also calls reconcile, this is just redundant.
    if st.graphics.drag_out.is_pending() {
        reconcile_drag_out(st);
    }
    let Some(_) = clipboard_bridge_session(st) else {
        return;
    };
    let now = Instant::now();
    if st
        .graphics
        .last_clipboard_poll
        .is_some_and(|t| now.duration_since(t) < Duration::from_secs(1))
    {
        return;
    }
    st.graphics.last_clipboard_poll = Some(now);
    poll_rdp_clipboard(st);
}

/// 本机 → 远端剪贴板同步（RDP）：优先文件列表，其次文本；返回结果文案。
pub(crate) fn sync_local_clipboard(ui: &AppWindow, st: &mut Inner) -> String {
    let _ = ui;
    let Some(sid) = active_gfx_sid(st) else {
        return "当前没有活动的 RDP 图形会话".into();
    };
    let proto = match st.graphics.sessions.get(&sid) {
        Some(gs) if gs.protocol == GfxProtocol::Rdp => gs.protocol,
        Some(_) => return "仅 RDP 图形会话支持剪贴板同步".into(),
        None => return "当前没有活动的 RDP 图形会话".into(),
    };
    let files = match jsh_clipboard::read_files() {
        Ok(files) => files,
        Err(e) => return format!("读取本机文件剪贴板失败：{e}"),
    };
    if !files.is_empty() {
        let count = files.len();
        match send_clipboard_snapshot(st, &sid, proto, files, None, true) {
            "files" => return format!("已同步本机剪贴板文件（{count} 项），可在远端 Ctrl+V 粘贴"),
            _ => return "本机剪贴板文件未同步".into(),
        }
    }
    match jsh_clipboard::read_text() {
        Ok(Some(text)) if !text.is_empty() => {
            let len = text.chars().count();
            match send_clipboard_snapshot(st, &sid, proto, Vec::new(), Some(text), true) {
                "text" => {
                    format!("已同步本机剪贴板文本（{len} 字符），可在远端 Ctrl+V 粘贴")
                }
                _ => "本机剪贴板文本未同步".into(),
            }
        }
        Ok(_) => "本机剪贴板为空，无可同步内容".into(),
        Err(e) => format!("读取本机文本剪贴板失败：{e}"),
    }
}

/// 远端 → 本机：把当前会话收到的远端文件写入系统文件剪贴板（CF_HDROP 等，可直接粘贴到资源管理器）。
pub(crate) fn copy_remote_files_to_clipboard(ui: &AppWindow, st: &mut Inner) -> String {
    let _ = ui;
    let Some(sid) = active_gfx_sid(st) else {
        return "当前没有活动的 RDP 图形会话".into();
    };
    let Some(state) = st.graphics.remote_files.get(&sid).cloned() else {
        return "没有可拖出的远端文件".into();
    };
    if state.files.is_empty() {
        return "没有可拖出的远端文件".into();
    }
    match jsh_clipboard::write_files(&state.files) {
        Ok(n) => {
            // 记录本次写入的远端文件列表，避免剪贴板轮询将其回声发回 RDP 引发死循环。
            let key = state.files.join("\n");
            if let Some(gs) = st.graphics.sessions.get_mut(&sid) {
                gs.last_polled_files = key;
                gs.last_polled_text.clear();
            }
            format!(
                "已复制 {n} 项远端文件到本机剪贴板，可直接粘贴到资源管理器（目录：{}）",
                state.dir
            )
        }
        Err(e) => format!("写入本机文件剪贴板失败：{e}"),
    }
}

// ── debug / selftest helpers ────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
#[allow(dead_code)] // extended diagnostics kept for future graphics acceptance hooks
pub(crate) struct GfxDebugInfo {
    pub session_count: usize,
    pub subscribed_count: usize,
    pub active_session: Option<String>,
    pub surface_size: Option<(u16, u16)>,
    pub has_frame_prop: bool,
    pub image_size: Option<(u32, u32)>,
    pub fb_prop: (i32, i32),
    pub focused_sid: Option<String>,
    pub pressed_keys: usize,
    pub pressed_mods: usize,
    pub pressed_buttons: usize,
    pub input_events: u64,
    pub release_events_emitted: u64,
    pub images_built: u64,
    pub frames_applied: u64,
    pub full_frame_requests: u64,
    pub bytes_copied: u64,
    pub mouse_moves_sent: u64,
    pub key_callbacks: u64,
    pub release_events_sent: u64,
    pub clipboard_writes: u64,
    pub last_remote_clipboard: Option<(String, String)>,
    pub last_sent_clipboard: Option<String>,
    pub clipboard_events_sent: u64,
    pub status_text: String,
    pub inbox: GfxInboxStats,
    pub viewport_reported: Option<(String, u16, u16)>,
    pub geometry: Option<GfxGeometry>,
    pub presented_size: Option<(u16, u16)>,
    pub drag_out_status: DragOutStatus,
    pub drag_out_pending: bool,
    pub drag_out_requests: u64,
    pub drag_out_cancels: u64,
    pub drag_out_timeouts: u64,
    pub remote_files_sessions: usize,
    pub active_remote_files: usize,
    pub clipboard_bridge_allowed: bool,
    pub window_blurred: bool,
    pub last_files_notice_dir: Option<String>,
}

pub(crate) fn debug_info(ui: &AppWindow, st: &Inner) -> GfxDebugInfo {
    let active = active_gfx_sid(st);
    let gs = active
        .as_ref()
        .and_then(|sid| st.graphics.sessions.get(sid));
    let (surface_size, frames_applied, full_frame_requests) = match gs {
        Some(gs) if gs.has_pixels() => (
            Some((gs.surface.width(), gs.surface.height())),
            gs.frames_applied,
            gs.full_frame_requests,
        ),
        Some(gs) => (None, gs.frames_applied, gs.full_frame_requests),
        None => (None, 0, 0),
    };
    let image_size = if ui.get_gfx_has_frame() {
        let s = ui.get_gfx_image().size();
        Some((s.width, s.height))
    } else {
        None
    };
    let (pressed_keys, pressed_mods, pressed_buttons, input_events, release_events_emitted) =
        match gs {
            Some(gs) => (
                gs.input.down_key_count(),
                gs.input.down_mod_count(),
                gs.input.pressed_button_count(),
                gs.input.events_emitted(),
                gs.input.release_events_emitted(),
            ),
            None => (0, 0, 0, 0, 0),
        };
    GfxDebugInfo {
        session_count: st.graphics.sessions.len(),
        subscribed_count: st
            .graphics
            .sessions
            .values()
            .filter(|gs| gs.subscribed)
            .count(),
        active_session: active,
        surface_size,
        has_frame_prop: ui.get_gfx_has_frame(),
        image_size,
        fb_prop: (ui.get_gfx_fb_width(), ui.get_gfx_fb_height()),
        focused_sid: st.graphics.input_focus_sid.clone(),
        pressed_keys,
        pressed_mods,
        pressed_buttons,
        input_events,
        release_events_emitted,
        images_built: st.graphics.images_built,
        frames_applied,
        full_frame_requests,
        bytes_copied: st.graphics.bytes_copied,
        mouse_moves_sent: st.graphics.mouse_moves_sent,
        key_callbacks: st.graphics.key_callbacks,
        release_events_sent: st.graphics.release_events_sent,
        clipboard_writes: st.graphics.clipboard_writes,
        last_remote_clipboard: st.graphics.last_remote_clipboard.clone(),
        last_sent_clipboard: st
            .graphics
            .sessions
            .values()
            .find_map(|gs| gs.input.last_sent_clipboard.clone()),
        clipboard_events_sent: st
            .graphics
            .sessions
            .values()
            .map(|gs| gs.input.clipboard_events_sent)
            .sum(),
        status_text: st.graphics.status_text.clone(),
        inbox: st.backend.gfx_inbox().stats(),
        viewport_reported: st.graphics.viewport_reported.clone(),
        geometry: st.graphics.geometry,
        presented_size: st.graphics.presented_size,
        drag_out_status: st.graphics.drag_out.status(),
        drag_out_pending: st.graphics.drag_out.is_pending(),
        drag_out_requests: st.graphics.drag_out.requests_sent,
        drag_out_cancels: st.graphics.drag_out.cancels,
        drag_out_timeouts: st.graphics.drag_out.timeouts,
        remote_files_sessions: st.graphics.remote_files.len(),
        active_remote_files: active_remote_files_count(st).max(0) as usize,
        clipboard_bridge_allowed: clipboard_bridge_session(st).is_some(),
        window_blurred: st.graphics.window_blurred,
        last_files_notice_dir: st
            .graphics
            .last_files_notice
            .as_ref()
            .map(|n| n.dir.clone()),
    }
}

/// Selftest helper: read back one RGBA pixel from a session's CPU FrameSurface.
pub(crate) fn debug_pixel(st: &Inner, sid: &str, x: u16, y: u16) -> Option<[u8; 4]> {
    let gs = st.graphics.sessions.get(sid)?;
    if x >= gs.surface.width() || y >= gs.surface.height() {
        return None;
    }
    let idx = (usize::from(y) * usize::from(gs.surface.width()) + usize::from(x)) * 4;
    let px = gs.surface.rgba().get(idx..idx + 4)?;
    Some([px[0], px[1], px[2], px[3]])
}

/// Selftest helper: disable actual system clipboard writes (still records the event)
/// so automated tests never overwrite the user's clipboard.
pub(crate) fn set_clipboard_write_enabled(st: &mut Inner, enabled: bool) {
    st.graphics.clipboard_write_enabled = enabled;
}

/// Selftest helper: force queued viewport report immediately.
pub(crate) fn flush_viewport(st: &mut Inner) {
    if st.graphics.viewport_pending.is_some() {
        st.graphics.viewport_due = Some(Instant::now());
    }
}

/// Selftest helper: expose session count by service sid presence.
pub(crate) fn has_session(st: &Inner, sid: &str) -> bool {
    st.graphics.sessions.contains_key(sid)
}

pub(crate) fn session_pixel_present(st: &Inner, sid: &str) -> bool {
    st.graphics
        .sessions
        .get(sid)
        .is_some_and(|gs| gs.has_pixels())
}

pub(crate) fn session_surface_size(st: &Inner, sid: &str) -> Option<(u16, u16)> {
    let gs = st.graphics.sessions.get(sid)?;
    gs.has_pixels()
        .then_some((gs.surface.width(), gs.surface.height()))
}

pub(crate) fn session_surface_pixels(st: &Inner, sid: &str) -> Option<Vec<u8>> {
    st.graphics
        .sessions
        .get(sid)
        .filter(|gs| gs.has_pixels())
        .map(|gs| gs.surface.rgba().to_vec())
}

// ── synthetic test frame (selftest / --gfx-test-frame screenshot hook) ──────

const FONT_5X7: &[(char, [u8; 5])] = &[
    ('A', [0x7e, 0x11, 0x11, 0x11, 0x7e]),
    ('C', [0x3e, 0x41, 0x41, 0x41, 0x22]),
    ('D', [0x7f, 0x41, 0x41, 0x41, 0x3e]),
    ('E', [0x7f, 0x49, 0x49, 0x49, 0x41]),
    ('F', [0x7f, 0x09, 0x09, 0x09, 0x01]),
    ('H', [0x7f, 0x08, 0x08, 0x08, 0x7f]),
    ('I', [0x00, 0x41, 0x7f, 0x41, 0x00]),
    ('J', [0x20, 0x40, 0x41, 0x3f, 0x01]),
    ('K', [0x7f, 0x08, 0x14, 0x22, 0x41]),
    ('L', [0x7f, 0x40, 0x40, 0x40, 0x40]),
    ('M', [0x7f, 0x02, 0x0c, 0x02, 0x7f]),
    ('N', [0x7f, 0x04, 0x08, 0x10, 0x7f]),
    ('O', [0x3e, 0x41, 0x41, 0x41, 0x3e]),
    ('P', [0x7f, 0x09, 0x09, 0x09, 0x06]),
    ('R', [0x7f, 0x09, 0x19, 0x29, 0x46]),
    ('S', [0x46, 0x49, 0x49, 0x49, 0x31]),
    ('T', [0x01, 0x01, 0x7f, 0x01, 0x01]),
    ('U', [0x3f, 0x40, 0x40, 0x40, 0x3f]),
    ('V', [0x1f, 0x20, 0x40, 0x20, 0x1f]),
    ('X', [0x63, 0x14, 0x08, 0x14, 0x63]),
    ('Y', [0x07, 0x08, 0x70, 0x08, 0x07]),
    ('0', [0x3e, 0x51, 0x49, 0x45, 0x3e]),
    ('1', [0x00, 0x42, 0x7f, 0x40, 0x00]),
    ('2', [0x42, 0x61, 0x51, 0x49, 0x46]),
    ('7', [0x01, 0x71, 0x09, 0x05, 0x03]),
    ('8', [0x36, 0x49, 0x49, 0x49, 0x36]),
    ('-', [0x08, 0x08, 0x08, 0x08, 0x08]),
    (' ', [0; 5]),
];

fn glyph(c: char) -> [u8; 5] {
    FONT_5X7
        .iter()
        .find(|(ch, _)| *ch == c.to_ascii_uppercase())
        .map(|(_, cols)| *cols)
        .unwrap_or([0; 5])
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    buf: &mut [u8],
    w: usize,
    h: usize,
    mut x: i32,
    y: i32,
    scale: i32,
    text: &str,
    color: [u8; 3],
) {
    for ch in text.chars() {
        let cols = glyph(ch);
        for (cx, col) in cols.iter().enumerate() {
            for cy in 0..7 {
                if (col >> cy) & 1 == 0 {
                    continue;
                }
                for sy in 0..scale {
                    for sx in 0..scale {
                        let px = x + cx as i32 * scale + sx;
                        let py = y + cy * scale + sy;
                        if px >= 0 && py >= 0 && (px as usize) < w && (py as usize) < h {
                            let idx = (py as usize * w + px as usize) * 4;
                            buf[idx] = color[0];
                            buf[idx + 1] = color[1];
                            buf[idx + 2] = color[2];
                            buf[idx + 3] = 255;
                        }
                    }
                }
            }
        }
        x += 6 * scale;
    }
}

/// Deterministic synthetic "remote desktop" frame used only by selftest and the
/// explicit `--gfx-test-frame` screenshot hook (never part of normal product data).
pub fn synthetic_test_frame(width: u16, height: u16) -> Vec<u8> {
    let w = usize::from(width.max(1));
    let h = usize::from(height.max(1));
    let mut buf = vec![0u8; w * h * 4];
    // Background gradient + grid.
    for y in 0..h {
        for x in 0..w {
            let t = (y * 255 / h.max(1)) as u8;
            let mut r = 10 + t / 5;
            let mut g = 22 + t / 4;
            let mut b = 40 + t / 2;
            if (x % 64 == 0) || (y % 64 == 0) {
                r = r.saturating_add(8);
                g = g.saturating_add(10);
                b = b.saturating_add(14);
            }
            let idx = (y * w + x) * 4;
            buf[idx] = r;
            buf[idx + 1] = g;
            buf[idx + 2] = b;
            buf[idx + 3] = 255;
        }
    }
    // Top panel bar.
    let fill_rect = |buf: &mut [u8], x0: usize, y0: usize, rw: usize, rh: usize, c: [u8; 4]| {
        let x1 = (x0 + rw).min(w);
        let y1 = (y0 + rh).min(h);
        for y in y0.min(h)..y1 {
            for x in x0.min(w)..x1 {
                let idx = (y * w + x) * 4;
                buf[idx..idx + 4].copy_from_slice(&c);
            }
        }
    };
    fill_rect(&mut buf, 0, 0, w, 34, [16, 30, 46, 255]);
    fill_rect(&mut buf, 14, 10, 14, 14, [45, 212, 167, 255]);
    fill_rect(&mut buf, 38, 13, 120, 8, [60, 84, 104, 255]);
    fill_rect(
        &mut buf,
        w.saturating_sub(120),
        13,
        24,
        8,
        [90, 120, 140, 255],
    );
    fill_rect(
        &mut buf,
        w.saturating_sub(86),
        13,
        24,
        8,
        [90, 120, 140, 255],
    );
    fill_rect(
        &mut buf,
        w.saturating_sub(52),
        13,
        36,
        8,
        [45, 212, 167, 200],
    );

    // Fake window with title bar + dashboard tiles.
    let wx = (w / 12).max(16);
    let wy = 84;
    let ww = w.saturating_sub(wx * 2).max(64);
    let wh = h.saturating_sub(wy + 60).max(64);
    fill_rect(&mut buf, wx, wy, ww, wh, [14, 22, 34, 255]);
    fill_rect(&mut buf, wx, wy, ww, 32, [28, 44, 62, 255]);
    fill_rect(&mut buf, wx + 12, wy + 12, 10, 10, [248, 113, 113, 255]);
    fill_rect(&mut buf, wx + 28, wy + 12, 10, 10, [251, 191, 36, 255]);
    fill_rect(&mut buf, wx + 44, wy + 12, 10, 10, [74, 222, 128, 255]);
    // Sidebar.
    let sidebar_w = (ww / 5).max(40);
    fill_rect(&mut buf, wx, wy + 32, sidebar_w, wh - 32, [18, 28, 42, 255]);
    for i in 0..6 {
        let row = wy + 48 + i * 26;
        if row + 16 < wy + wh {
            fill_rect(
                &mut buf,
                wx + 10,
                row,
                sidebar_w.saturating_sub(20),
                12,
                if i == 1 {
                    [45, 212, 167, 255]
                } else {
                    [42, 60, 82, 255]
                },
            );
        }
    }
    // Tile grid.
    let gx0 = wx + sidebar_w + 16;
    let gxw = (wx + ww).saturating_sub(16 + gx0);
    let cols = 3usize;
    let gap = 12usize;
    let tile_w = (gxw.saturating_sub(gap * (cols - 1))) / cols;
    let tile_h = 88usize;
    let palette = [
        [28, 66, 86, 255],
        [48, 52, 90, 255],
        [58, 74, 52, 255],
        [74, 52, 60, 255],
        [34, 78, 72, 255],
        [70, 62, 40, 255],
    ];
    for i in 0..6 {
        let col = i % cols;
        let row = i / cols;
        let tx = gx0 + col * (tile_w + gap);
        let ty = wy + 48 + row * (tile_h + gap);
        if tx + tile_w <= wx + ww && ty + tile_h <= wy + wh {
            let c = palette[i % palette.len()];
            fill_rect(&mut buf, tx, ty, tile_w, tile_h, c);
            fill_rect(
                &mut buf,
                tx + 10,
                ty + 10,
                tile_w.saturating_sub(20),
                8,
                [200, 224, 236, 255],
            );
            fill_rect(
                &mut buf,
                tx + 10,
                ty + 26,
                tile_w / 2,
                6,
                [140, 170, 190, 255],
            );
            // tiny bar chart
            for b in 0..5 {
                let bh = 8 + ((i * 7 + b * 5) % 30);
                let bx = tx + 12 + b * 14;
                let by = ty + tile_h.saturating_sub(12 + bh);
                if bx + 8 < tx + tile_w && ty + tile_h > by + bh {
                    fill_rect(&mut buf, bx, by, 8, bh, [45, 212, 167, 255]);
                }
            }
        }
    }
    // Clearly synthetic label.
    let label = "JOKERSHELL SYNTHETIC RDP FRAME 1280-720";
    let scale = (w / 480).clamp(2, 4) as i32;
    draw_text(
        &mut buf,
        w,
        h,
        24,
        (h as i32 - 34).max(40),
        scale,
        label,
        [180, 236, 220],
    );
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_mapping_matches_letterboxed_display_transform() {
        // 800x600 view, 1280x720 remote -> image 800x450 centered vertically at y=75.
        assert_eq!(
            map_view_point_to_fb(800.0, 600.0, 1280, 720, 400.0, 10.0),
            None
        );
        assert_eq!(
            map_view_point_to_fb(800.0, 600.0, 1280, 720, 400.0, 300.0),
            Some((640, 360))
        );
        let (vx, vy) = map_fb_point_to_view(800.0, 600.0, 1280, 720, 640, 360).unwrap();
        assert_eq!(
            map_view_point_to_fb(800.0, 600.0, 1280, 720, vx as f32, vy as f32),
            Some((640, 360))
        );
    }

    #[test]
    fn slint_buffer_forces_opaque_alpha_and_dimensions() {
        let pixels = vec![10, 20, 30, 0, 40, 50, 60, 128];
        let buf = rgba_to_slint_buffer(2, 1, &pixels).unwrap();
        assert_eq!(buf.width(), 2);
        assert_eq!(buf.height(), 1);
        let bytes = buf.as_bytes();
        assert_eq!(&bytes[0..4], &[10, 20, 30, 255]);
        assert_eq!(&bytes[4..8], &[40, 50, 60, 255]);
    }

    #[test]
    fn rdp_key_translation_and_modifiers_release() {
        let mut s = GfxInputState::new(GfxProtocol::Rdp);
        let down = s.handle_key("a", GfxModifiers::default(), true, false, None);
        assert_eq!(
            down,
            vec![InputEvent::KeyDown {
                code: 0x1e,
                modifiers: 0,
                extended: false
            }]
        );
        let up = s.handle_key("a", GfxModifiers::default(), false, false, None);
        assert_eq!(
            up,
            vec![InputEvent::KeyUp {
                code: 0x1e,
                modifiers: 0,
                extended: false
            }]
        );
        // Arrow keys use EXTENDED.
        let arrow = s.handle_key("\u{F700}", GfxModifiers::default(), true, false, None);
        assert!(matches!(
            arrow[0],
            InputEvent::KeyDown {
                code: 0x48,
                extended: true,
                ..
            }
        ));
        // Ctrl+V clipboard then V key; Ctrl pressed physically first.
        let ctrl_down = s.handle_key(
            "\u{11}",
            GfxModifiers {
                ctrl: true,
                ..Default::default()
            },
            true,
            false,
            None,
        );
        assert!(matches!(
            ctrl_down[0],
            InputEvent::KeyDown {
                code: 0x1d,
                modifiers: 2,
                extended: false
            }
        ));
        let paste = s.handle_key(
            "v",
            GfxModifiers {
                ctrl: true,
                ..Default::default()
            },
            true,
            false,
            Some("clip-body"),
        );
        assert_eq!(paste[0], InputEvent::Clipboard("clip-body".into()));
        assert!(matches!(
            paste[1],
            InputEvent::KeyDown {
                code: 0x2f,
                modifiers: 2,
                ..
            }
        ));
        let released = s.release_all();
        assert!(released
            .iter()
            .any(|e| matches!(e, InputEvent::KeyUp { code: 0x2f, .. })));
        assert!(released.iter().any(|e| matches!(
            e,
            InputEvent::KeyUp {
                code: 0x1d,
                modifiers: 0,
                ..
            }
        )));
        assert_eq!(s.down_key_count(), 0);
        assert_eq!(s.down_mod_count(), 0);
    }

    #[test]
    fn vnc_keysyms_wheel_and_windows_blur_release() {
        let mut s = GfxInputState::new(GfxProtocol::Vnc);
        let down = s.handle_key("A", GfxModifiers::default(), true, false, None);
        assert!(matches!(down[0], InputEvent::KeyDown { code: 0x61, .. }));
        let enter = s.handle_key("\u{a}", GfxModifiers::default(), true, false, None);
        assert!(matches!(enter[0], InputEvent::KeyDown { code: 0xff0d, .. }));
        let btn = s.mouse_button_event(2, true, 10, 20).unwrap();
        assert!(matches!(
            btn,
            InputEvent::MouseButton {
                button: 2,
                pressed: true,
                x: 10,
                y: 20
            }
        ));
        let wheel = s.mouse_wheel_events(-1.0, 10, 20);
        assert_eq!(wheel.len(), 2);
        assert!(matches!(
            wheel[0],
            InputEvent::MouseButton {
                button: 3,
                pressed: true,
                ..
            }
        ));
        let released = s.release_all();
        assert!(released.iter().any(|e| matches!(
            e,
            InputEvent::MouseButton {
                button: 2,
                pressed: false,
                x: 10,
                y: 20
            }
        )));
        assert!(released
            .iter()
            .any(|e| matches!(e, InputEvent::KeyUp { code: 0x61, .. })));
        // RDP wheel has no InputEvent variant.
        let mut r = GfxInputState::new(GfxProtocol::Rdp);
        assert!(r.mouse_wheel_events(-1.0, 1, 1).is_empty());
    }

    #[test]
    fn inbox_overflow_is_flagged_and_bounded() {
        let inbox = GfxInbox::new();
        // Push one oversize packet: dropped but overflow flagged so UI requests full frame.
        inbox.push(7, vec![0u8; MAX_QUEUED_BYTES_PER_SESSION + 1]);
        let (pkts, overflowed) = inbox.take(7);
        assert!(pkts.is_empty());
        assert!(overflowed);
        assert_eq!(inbox.stats().total_bytes, 0);
        // Normal packets queue and drain.
        inbox.push(7, vec![1u8; 16]);
        inbox.push(7, vec![2u8; 16]);
        let (pkts, overflowed) = inbox.take(7);
        assert_eq!(pkts.len(), 2);
        assert!(!overflowed);
    }

    #[test]
    fn drag_out_tracker_requests_copy_then_times_out_with_status() {
        let t0 = Instant::now();
        let mut tracker = DragOutTracker::new();
        assert_eq!(tracker.status(), DragOutStatus::Idle);
        tracker.begin("sid-a", t0);
        assert!(tracker.is_pending());
        assert_eq!(
            tracker.status_text_for("sid-a", t0).as_deref(),
            Some("正在请求远端复制所选文件（Ctrl+C）…")
        );
        // Pending status is scoped to the originating session only.
        assert!(tracker.status_text_for("sid-b", t0).is_none());
        // Before the 120 ms delay no copy request is emitted.
        assert!(tracker.poll(t0 + Duration::from_millis(119)).is_none());
        assert_eq!(
            tracker.poll(t0 + DRAG_OUT_REQUEST_DELAY),
            Some(DragOutAction::RequestCopy)
        );
        // Duplicate polls never resend the shortcut.
        assert!(tracker.poll(t0 + Duration::from_millis(200)).is_none());
        assert_eq!(tracker.requests_sent, 1);
        assert_eq!(
            tracker
                .status_text_for("sid-a", t0 + Duration::from_millis(200))
                .as_deref(),
            Some("正在等待远端返回文件（完成后点击「拖出文件」）…")
        );
        // 15s deadline expires with a visible timeout notice.
        let deadline = t0 + DRAG_OUT_TIMEOUT;
        assert_eq!(tracker.poll(deadline), Some(DragOutAction::TimedOut));
        assert_eq!(tracker.status(), DragOutStatus::TimedOut);
        assert!(!tracker.is_pending());
        assert_eq!(tracker.timeouts, 1);
        let text = tracker.status_text_for("sid-a", deadline).unwrap();
        assert!(text.contains("未收到可拖出的远端文件"));
        // Notice expires after its TTL and cannot leak to another session.
        assert!(tracker
            .status_text_for("sid-a", deadline + DRAG_OUT_NOTICE_TTL)
            .is_none());
        assert!(tracker.status_text_for("sid-b", deadline).is_none());
        // Late files after timeout are ignored by the flow state.
        assert_eq!(
            tracker.on_files("sid-a", 2, None, deadline + Duration::from_secs(1)),
            DragOutFilesOutcome::Ignored
        );
    }

    #[test]
    fn drag_out_tracker_handles_files_cancel_and_failures() {
        let t0 = Instant::now();
        let mut tracker = DragOutTracker::new();
        tracker.begin("sid-a", t0);
        // Files for another session do not resolve this flow.
        assert_eq!(
            tracker.on_files("sid-b", 1, None, t0),
            DragOutFilesOutcome::Ignored
        );
        assert!(tracker.is_pending());
        // Real files -> ready notice and no automatic OLE call.
        assert_eq!(
            tracker.on_files("sid-a", 2, None, t0 + Duration::from_millis(50)),
            DragOutFilesOutcome::Ready(2)
        );
        assert_eq!(tracker.status(), DragOutStatus::Ready);
        assert!(tracker
            .status_text_for("sid-a", t0 + Duration::from_millis(60))
            .unwrap()
            .contains("2 项"));
        assert!(tracker.poll(t0 + DRAG_OUT_TIMEOUT).is_none());

        // Zero files is a distinct failure state.
        tracker.begin("sid-a", t0);
        assert_eq!(
            tracker.on_files("sid-a", 0, None, t0),
            DragOutFilesOutcome::NoFiles
        );
        assert_eq!(tracker.status(), DragOutStatus::Failed);
        assert!(tracker
            .status_text_for("sid-a", t0)
            .unwrap()
            .contains("未返回可拖出的文件"));

        // Clipboard write-back error is surfaced verbatim.
        tracker.begin("sid-a", t0);
        assert_eq!(
            tracker.on_files("sid-a", 1, Some("剪贴板被占用"), t0),
            DragOutFilesOutcome::Failed
        );
        assert!(tracker
            .status_text_for("sid-a", t0)
            .unwrap()
            .contains("剪贴板被占用"));

        // User cancel is explicit and counted; wrong-sid cancel is ignored.
        tracker.begin("sid-a", t0);
        assert!(!tracker.cancel(Some("sid-b"), "x", t0));
        assert!(tracker.cancel(Some("sid-a"), "用户按 Esc", t0));
        assert_eq!(tracker.status(), DragOutStatus::Cancelled);
        assert_eq!(tracker.cancels, 1);
        assert!(tracker
            .status_text_for("sid-a", t0)
            .unwrap()
            .contains("已取消远端文件拖出"));
        // Already-cancelled tracker ignores late files.
        assert_eq!(
            tracker.on_files("sid-a", 3, None, t0),
            DragOutFilesOutcome::Ignored
        );
        assert_eq!(tracker.ready_events, 1);
        assert_eq!(tracker.failed_events, 2);
    }

    #[test]
    fn drag_out_gesture_requires_rdp_left_drag_past_threshold() {
        let start = (100.0, 100.0);
        assert!(!drag_out_gesture_eligible(
            GfxProtocol::Rdp,
            false,
            start,
            (500.0, 400.0)
        ));
        assert!(!drag_out_gesture_eligible(
            GfxProtocol::Rdp,
            true,
            start,
            (105.0, 105.0)
        ));
        assert!(drag_out_gesture_eligible(
            GfxProtocol::Rdp,
            true,
            start,
            (110.0, 100.0)
        ));
        // VNC has no CLIPRDR file copy channel: leave only releases buttons.
        assert!(!drag_out_gesture_eligible(
            GfxProtocol::Vnc,
            true,
            start,
            (500.0, 400.0)
        ));
        assert!(drag_out_gesture_eligible(
            GfxProtocol::Rdp,
            true,
            start,
            (-20.0, 100.0)
        ));

        // Gesture coordinates are bound to the session they started in.
        let mut g = DragGestureState::default();
        g.begin("sid-a", 10.0, 20.0);
        g.update("sid-b", 300.0, 300.0); // ignored
        assert_eq!(g.finish_for("sid-b"), None);
        g.begin("sid-a", 10.0, 20.0);
        g.update("sid-a", 40.0, 20.0);
        assert_eq!(g.finish_for("sid-a"), Some(((10.0, 20.0), (40.0, 20.0))));
        assert_eq!(g.finish_for("sid-a"), None);

        // Captured moves outside the canvas are the primary leave signal;
        // sub-pixel edge jitter and points still inside the canvas do not count.
        let geom = GfxGeometry {
            width: 400.0,
            height: 300.0,
            origin_x: 50.0,
            origin_y: 20.0,
        };
        assert!(!point_outside_canvas(geom, 0.0, 0.0));
        assert!(!point_outside_canvas(geom, 400.0, 300.0));
        assert!(!point_outside_canvas(geom, -0.4, 299.6));
        assert!(point_outside_canvas(geom, -1.0, 100.0));
        assert!(point_outside_canvas(geom, 401.0, 100.0));
        assert!(point_outside_canvas(geom, 100.0, 301.0));
        assert!(point_outside_canvas(geom, f32::NAN, 100.0));
        // A plain hover move never becomes a gesture because no drag started.
        assert!(g.current_for("sid-a").is_none());
    }

    #[test]
    fn remote_copy_shortcut_sends_ctrl_c_and_releases_state() {
        let mut s = GfxInputState::new(GfxProtocol::Rdp);
        let events = request_remote_copy_shortcut(&mut s);
        assert_eq!(
            events,
            vec![
                InputEvent::KeyDown {
                    code: 0x1d,
                    modifiers: 2,
                    extended: false
                },
                InputEvent::KeyDown {
                    code: 0x2e,
                    modifiers: 2,
                    extended: false
                },
                InputEvent::KeyUp {
                    code: 0x2e,
                    modifiers: 2,
                    extended: false
                },
                InputEvent::KeyUp {
                    code: 0x1d,
                    modifiers: 2,
                    extended: false
                },
            ]
        );
        assert_eq!(s.down_key_count(), 0);
        assert_eq!(s.down_mod_count(), 0);
        assert!(s.release_all().is_empty());
    }

    #[test]
    fn received_files_messages_explain_partial_failure_and_empty() {
        let ok = format_remote_files_message(2, 2, None, "C:/drop");
        assert!(ok.contains("已接收远端文件 2 项") && ok.contains("2 项"));
        let partial = format_remote_files_message(3, 1, None, "C:/drop");
        assert!(partial.contains("3 项"));
        assert!(partial.contains("1 项已写入本机剪贴板"));
        assert!(partial.contains("2 项未写入"));
        let failed = format_remote_files_message(2, 0, Some(" 写入被拒绝 "), "C:/drop");
        assert!(failed.contains("写入本机剪贴板失败"));
        assert!(failed.contains("写入被拒绝"));
        assert!(failed.contains("C:/drop"));
        let zero = format_remote_files_message(0, 0, None, "C:/drop");
        assert!(zero.contains("未收到可拖出的远端文件"));
        let zero_err = format_remote_files_message(0, 0, Some("目录为空或不可读"), "C:/drop");
        assert!(zero_err.contains("未收到可拖出的远端文件"));
        assert!(zero_err.contains("目录为空或不可读"));

        // Open-directory target validation never invents a directory or
        // touches the clipboard; actual explorer spawning stays user-triggered.
        let notice = ReceivedFilesNotice {
            session_id: "1".into(),
            dir: " C:/drop ".into(),
            files: 1,
            copied: 1,
            error: None,
            action_kind: TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE,
        };
        assert_eq!(
            received_files_open_target(Some(&notice)),
            Ok("C:/drop".to_string())
        );
        assert!(received_files_open_target(None).is_err());
        let empty = ReceivedFilesNotice {
            dir: "   ".into(),
            ..notice.clone()
        };
        assert!(received_files_open_target(Some(&empty)).is_err());
        assert!(open_directory_external("").is_err());
        // Action kinds stay below the per-tab undo range (`>= 10000`).
        assert!(TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE + GFX_OPEN_DIR_ACTION_SLOTS < 10_000);
        assert!(TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE > 1);
    }

    #[test]
    fn received_files_action_slots_keep_each_notification_directory() {
        let mut slots = OpenDirActionSlots::default();
        assert_eq!(slots.last_kind(), 0);
        assert_eq!(slots.take(0), None);
        // Empty directories never get an action, and clear `last_kind`.
        assert_eq!(slots.register("   "), 0);
        assert_eq!(slots.last_kind(), 0);
        let a = slots.register("C:/drop/a");
        let b = slots.register("C:/drop/b");
        assert_eq!(a, TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE);
        assert_eq!(b, TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE + 1);
        assert_eq!(slots.last_kind(), b);
        // Clicking the older toast opens its own directory, not the latest.
        assert_eq!(slots.take(a).as_deref(), Some("C:/drop/a"));
        assert_eq!(slots.take(a), None);
        assert_eq!(slots.take(b).as_deref(), Some("C:/drop/b"));

        // An empty-dir notice clears the "latest action" but an older toast's
        // already-registered slot still resolves to its own directory.
        let old = slots.register("C:/drop/old");
        assert_eq!(slots.register(""), 0);
        assert_eq!(slots.last_kind(), 0);
        assert_eq!(slots.take(old).as_deref(), Some("C:/drop/old"));
        // Slots stay bounded and wrap without escaping the action range.
        for i in 0..(GFX_OPEN_DIR_ACTION_SLOTS * 2) {
            let kind = slots.register(&format!("C:/drop/{i}"));
            assert!(kind >= TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE);
            assert!(kind < TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE + GFX_OPEN_DIR_ACTION_SLOTS);
        }
        assert!(slots.actions.len() <= GFX_OPEN_DIR_ACTION_SLOTS as usize);
        slots.clear();
        assert_eq!(slots.last_kind(), 0);
        assert!(slots.actions.is_empty());
    }

    #[test]
    fn resubscribe_resets_surface_input_and_clipboard_dedupe() {
        let mut session = GfxSessionUi::new("990001", 990001, GfxProtocol::Rdp);
        session.last_polled_files = "a.txt".into();
        session.last_polled_text = "hello".into();
        let _ = session
            .input
            .handle_key("a", GfxModifiers::default(), true, false, None);
        let packet = jsh_frame_view::encode_packet(
            990001,
            0,
            jsh_frame_view::Rect::new(0, 0, 2, 2),
            2,
            2,
            8,
            &[7u8; 16],
            jsh_frame_view::FLAG_FULL_REFRESH,
            0,
        );
        session.surface.apply_packet(&packet).unwrap();
        session.dirty = true;
        assert!(session.has_pixels());
        assert_eq!(session.input.down_key_count(), 1);

        session.reset_for_resubscribe(990001, GfxProtocol::Rdp);
        assert!(!session.has_pixels());
        assert!(!session.dirty);
        assert!(session.last_polled_files.is_empty());
        assert!(session.last_polled_text.is_empty());
        assert_eq!(session.input.down_key_count(), 0);
        assert_eq!(session.input.down_mod_count(), 0);
        assert!(session.surface.needs_full_frame(990001));
        assert!(session.last_full_frame_request.is_none());
    }

    #[test]
    fn scaled_view_mapping_matches_logical_coordinate_space() {
        // Host passes logical (Slint) view coordinates and geometry. At 125%
        // and 150% display scaling the same logical point still maps to the
        // same remote pixel, including letterbox offsets.
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            let vw = 800.0;
            let vh = 600.0;
            let (logical, _) = (
                map_view_point_to_fb(vw, vh, 1280, 720, 400.0, 300.0).unwrap(),
                scale,
            );
            assert_eq!(logical, (640, 360));
            // Physical pixels are handled inside Slint/winit; the drop-event
            // bridge converts physical -> logical by dividing by scale.
            let logical_drop_x = (400.0 * scale) / scale;
            let logical_drop_y = (300.0 * scale) / scale;
            assert_eq!(
                map_view_point_to_fb(vw, vh, 1280, 720, logical_drop_x, logical_drop_y),
                Some((640, 360))
            );
        }
        // A wide remote frame letterboxes vertically; clicks in top/bottom
        // bars must not be sent as remote mouse input.
        assert_eq!(
            map_view_point_to_fb(800.0, 600.0, 1280, 720, 400.0, 74.0),
            None
        );
        assert_eq!(
            map_view_point_to_fb(800.0, 600.0, 1280, 720, 400.0, 75.0),
            Some((640, 0))
        );
        assert_eq!(
            map_view_point_to_fb(800.0, 600.0, 1280, 720, 400.0, 524.0),
            Some((640, 718))
        );
        assert_eq!(
            map_view_point_to_fb(800.0, 600.0, 1280, 720, 400.0, 525.0),
            None
        );
    }
}
