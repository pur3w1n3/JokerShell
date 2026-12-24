//! Shortcut normalization, conflict detection and platform annotations.
//!
//! Mirrors `ui/src/lib/shortcuts.ts`:
//! - Editable action IDs and default combos.
//! - Fixed (non-editable) combos that custom bindings must not collide with.
//! - Legacy modifier normalization (`control`/`ctrl`, `shift`, `alt`, `meta`/`cmd`/`command`).
//! - macOS records the primary modifier as `Ctrl` in the legacy web UI (Cmd is
//!   mapped onto `Ctrl` by `formatKeyCombo`); native callers use
//!   [`shortcut_for_platform`] to label the binding as `Cmd` on macOS.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// localStorage key of the legacy custom shortcut map.
pub const CUSTOM_SHORTCUTS_KEY: &str = "jsh.shortcuts.custom.v1";

/// Editable action IDs, in the exact order used by `sanitizeCustomShortcuts`
/// (conflict resolution is deterministic in this order).
pub const EDITABLE_SHORTCUT_IDS: [&str; 7] = [
    "command-palette",
    "quit-app",
    "shortcuts-help",
    "new-terminal",
    "close-tab",
    "undo-close",
    "split-pane",
];

/// Default editable combos (`DEFAULT_EDITABLE_COMBOS`).
pub const DEFAULT_EDITABLE_COMBOS: [(&str, &[&str]); 7] = [
    ("command-palette", &["Ctrl+K", "Ctrl+Shift+K"]),
    ("quit-app", &["Ctrl+Shift+Q"]),
    ("shortcuts-help", &["Ctrl+Shift+/"]),
    ("new-terminal", &["Ctrl+T"]),
    ("close-tab", &["Ctrl+W", "Ctrl+Shift+W"]),
    ("undo-close", &["Ctrl+Shift+T"]),
    ("split-pane", &["Ctrl+Shift+D"]),
];

/// Fixed (non-editable) combos (`FIXED_SHORTCUT_COMBOS`).
pub const FIXED_SHORTCUT_COMBOS: [(&str, &str); 17] = [
    ("Ctrl+Tab", "下一个标签"),
    ("Ctrl+Shift+Tab", "上一个标签"),
    ("Ctrl+1", "跳到第 1 个标签"),
    ("Ctrl+2", "跳到第 2 个标签"),
    ("Ctrl+3", "跳到第 3 个标签"),
    ("Ctrl+4", "跳到第 4 个标签"),
    ("Ctrl+5", "跳到第 5 个标签"),
    ("Ctrl+6", "跳到第 6 个标签"),
    ("Ctrl+7", "跳到第 7 个标签"),
    ("Ctrl+8", "跳到第 8 个标签"),
    ("Ctrl+9", "跳到第 9 个标签"),
    ("Alt+ArrowLeft", "窗格焦点向左移动"),
    ("Alt+ArrowRight", "窗格焦点向右移动"),
    ("Alt+ArrowUp", "窗格焦点向上移动"),
    ("Alt+ArrowDown", "窗格焦点向下移动"),
    ("Ctrl+F", "终端内搜索"),
    ("Alt+F4", "退出应用（系统窗口关闭）"),
];

/// Human-readable label for an editable action ID.
pub fn shortcut_action_label(id: &str) -> &'static str {
    match id {
        "command-palette" => "打开命令面板",
        "quit-app" => "退出应用",
        "shortcuts-help" => "快捷键总览",
        "new-terminal" => "新建本地终端",
        "close-tab" => "关闭当前标签",
        "undo-close" => "撤销关闭标签",
        "split-pane" => "水平拆分当前窗格",
        _ => "未知动作",
    }
}

/// Default combos for an editable action ID (empty for unknown IDs).
pub fn default_combos_for(id: &str) -> &'static [&'static str] {
    for (action, combos) in DEFAULT_EDITABLE_COMBOS {
        if action == id {
            return combos;
        }
    }
    &[]
}

/// Platform used for shortcut validation / annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    #[serde(rename = "windows")]
    Windows,
    #[serde(rename = "macos")]
    MacOs,
    #[serde(rename = "linux")]
    Linux,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "windows") {
            Platform::Windows
        } else {
            Platform::Linux
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Platform::Windows => "windows",
            Platform::MacOs => "macos",
            Platform::Linux => "linux",
        })
    }
}

/// Normalize a shortcut combo exactly like `normalizeShortcutCombo` in shortcuts.ts:
/// trim, strip modifier prefixes case-insensitively, dedupe modifiers and emit
/// them in `Ctrl+Shift+Alt+Meta` order, uppercase a single-character key.
pub fn normalize_shortcut_combo(combo: &str) -> String {
    let mut rest = combo.trim();
    let mut mods: Vec<&'static str> = Vec::new();
    const PREFIXES: [(&str, &str); 7] = [
        ("control", "Ctrl"),
        ("ctrl", "Ctrl"),
        ("shift", "Shift"),
        ("alt", "Alt"),
        ("meta", "Meta"),
        ("cmd", "Meta"),
        ("command", "Meta"),
    ];
    loop {
        let mut changed = false;
        let lower = rest.to_ascii_lowercase();
        for (prefix, label) in PREFIXES {
            let needle = format!("{prefix}+");
            if lower.starts_with(&needle) {
                if !mods.contains(&label) {
                    mods.push(label);
                }
                rest = &rest[needle.len()..];
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    let ordered = ["Ctrl", "Shift", "Alt", "Meta"];
    let mut parts: Vec<String> = ordered
        .iter()
        .filter(|m| mods.contains(*m))
        .map(|m| (*m).to_string())
        .collect();
    let key = if rest.chars().count() == 1 {
        rest.to_uppercase()
    } else {
        rest.to_string()
    };
    if !key.is_empty() || !parts.is_empty() {
        parts.push(key);
    }
    parts.join("+")
}

/// Case-insensitive combo comparison (same as `sameShortcutCombo`).
pub fn shortcuts_equal(a: &str, b: &str) -> bool {
    let na = normalize_shortcut_combo(a).to_lowercase();
    let nb = normalize_shortcut_combo(b).to_lowercase();
    !na.is_empty() && na == nb
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParsedCombo<'a> {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
    pub key: &'a str,
}

pub(crate) fn split_normalized_combo(normalized: &str) -> ParsedCombo<'_> {
    let mut rest = normalized;
    let (mut ctrl, mut shift, mut alt, mut meta) = (false, false, false, false);
    loop {
        if let Some(r) = rest.strip_prefix("Ctrl+") {
            ctrl = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("Shift+") {
            shift = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("Alt+") {
            alt = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("Meta+") {
            meta = true;
            rest = r;
        } else {
            break;
        }
    }
    ParsedCombo {
        ctrl,
        shift,
        alt,
        meta,
        key: rest,
    }
}

fn is_function_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.len() < 2 || bytes.len() > 3 || bytes[0] != b'F' {
        return false;
    }
    if !bytes[1..].iter().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match key[1..].parse::<u32>() {
        Ok(n) => (1..=12).contains(&n),
        Err(_) => false,
    }
}

/// Reasons a shortcut combo is rejected for migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutComboError {
    Empty,
    MissingKey,
    ModifierOnlyKey,
    InvalidKey,
    RequiresModifierOrFunctionKey,
    MetaReservedOnPlatform,
}

impl fmt::Display for ShortcutComboError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ShortcutComboError::Empty => "shortcut combo is empty",
            ShortcutComboError::MissingKey => "shortcut combo has no key after modifiers",
            ShortcutComboError::ModifierOnlyKey => "shortcut key cannot be a bare modifier",
            ShortcutComboError::InvalidKey => "shortcut key is malformed",
            ShortcutComboError::RequiresModifierOrFunctionKey => {
                "shortcut needs Ctrl, Alt, Meta or an F1-F12 key"
            }
            ShortcutComboError::MetaReservedOnPlatform => {
                "Meta/Cmd (Super) is reserved by the OS on Windows/Linux"
            }
        })
    }
}

/// Platform-independent syntax validation (used for stored native preferences).
pub fn validate_shortcut_syntax(combo: &str) -> Result<(), ShortcutComboError> {
    let normalized = normalize_shortcut_combo(combo);
    if normalized.trim().is_empty() {
        return Err(ShortcutComboError::Empty);
    }
    let parsed = split_normalized_combo(&normalized);
    if parsed.key.is_empty() {
        return Err(ShortcutComboError::MissingKey);
    }
    let key_lower = parsed.key.to_lowercase();
    if matches!(
        key_lower.as_str(),
        "ctrl" | "control" | "shift" | "alt" | "meta" | "cmd" | "command"
    ) {
        return Err(ShortcutComboError::ModifierOnlyKey);
    }
    if parsed.key.chars().any(|c| c.is_whitespace()) || parsed.key.chars().count() > 24 {
        return Err(ShortcutComboError::InvalidKey);
    }
    let f_key = is_function_key(parsed.key);
    // Mirrors `formatKeyCombo`: primary (Ctrl/Meta) or Alt or an F-key is required.
    if !(parsed.ctrl || parsed.alt || parsed.meta || f_key) {
        return Err(ShortcutComboError::RequiresModifierOrFunctionKey);
    }
    Ok(())
}

/// Validate a combo for a specific platform. On Windows/Linux Meta/Super is
/// reserved by the OS (the legacy web UI refuses to record it there too).
pub fn validate_shortcut_combo(combo: &str, platform: Platform) -> Result<(), ShortcutComboError> {
    validate_shortcut_syntax(combo)?;
    let normalized = normalize_shortcut_combo(combo);
    let parsed = split_normalized_combo(&normalized);
    if parsed.meta && !matches!(platform, Platform::MacOs) {
        return Err(ShortcutComboError::MetaReservedOnPlatform);
    }
    Ok(())
}

/// Conflict descriptor (matches `ShortcutConflict` in shortcuts.ts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutConflict {
    /// `"custom"`, `"builtin"` or `"fixed"`.
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    pub label: String,
    pub combo: String,
}

/// Check if binding `combo` to `action_id` conflicts with another accepted
/// custom binding, another editable action's default combo, or a fixed combo.
/// A binding never conflicts with its own default / own previous value.
pub fn find_shortcut_conflict(
    action_id: &str,
    combo: &str,
    accepted: &BTreeMap<String, String>,
) -> Option<ShortcutConflict> {
    let normalized = normalize_shortcut_combo(combo);
    if normalized.trim().is_empty() {
        return None;
    }
    for id in EDITABLE_SHORTCUT_IDS {
        if id == action_id {
            continue;
        }
        if let Some(bound) = accepted.get(id) {
            if shortcuts_equal(bound, &normalized) {
                return Some(ShortcutConflict {
                    source: "custom".to_string(),
                    action_id: Some(id.to_string()),
                    label: shortcut_action_label(id).to_string(),
                    combo: normalize_shortcut_combo(bound),
                });
            }
        }
    }
    for id in EDITABLE_SHORTCUT_IDS {
        if id == action_id {
            continue;
        }
        if default_combos_for(id)
            .iter()
            .any(|c| shortcuts_equal(c, &normalized))
        {
            return Some(ShortcutConflict {
                source: "builtin".to_string(),
                action_id: Some(id.to_string()),
                label: shortcut_action_label(id).to_string(),
                combo: normalized,
            });
        }
    }
    for (fixed, label) in FIXED_SHORTCUT_COMBOS {
        if shortcuts_equal(fixed, &normalized) {
            return Some(ShortcutConflict {
                source: "fixed".to_string(),
                action_id: None,
                label: label.to_string(),
                combo: normalized,
            });
        }
    }
    None
}

/// A stored shortcut annotated for a concrete native platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformShortcut {
    pub action_id: String,
    /// Canonical legacy/native stored combo (e.g. `Ctrl+Shift+K`).
    pub stored_combo: String,
    /// Combo label to show / bind on the target platform (e.g. `Cmd+Shift+K` on macOS).
    pub native_combo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Simple platform annotation policy:
/// - macOS: legacy `Ctrl` is the primary modifier recorded by the web UI; it is
///   shown as `Cmd` (Command) in native UI and a note explains the mapping.
/// - Linux: Meta/Super is reserved by the desktop; combos containing Meta are
///   rejected on import; if encountered later a note is attached.
/// - Windows: combos are passed through unchanged.
pub fn shortcut_for_platform(
    action_id: &str,
    stored_combo: &str,
    platform: Platform,
) -> PlatformShortcut {
    let stored = normalize_shortcut_combo(stored_combo);
    match platform {
        Platform::MacOs => {
            let native = match stored.strip_prefix("Ctrl") {
                Some(rest) if rest.is_empty() || rest.starts_with('+') => {
                    format!("Cmd{rest}")
                }
                _ => stored.clone(),
            };
            PlatformShortcut {
                action_id: action_id.to_string(),
                stored_combo: stored,
                native_combo: native,
                note: Some(
                    "Legacy web UI records Cmd (Command) as Ctrl on macOS; native shows and uses Cmd for the same binding."
                        .to_string(),
                ),
            }
        }
        Platform::Linux => {
            let has_meta = split_normalized_combo(&stored).meta;
            PlatformShortcut {
                action_id: action_id.to_string(),
                stored_combo: stored.clone(),
                native_combo: stored,
                note: if has_meta {
                    Some(
                        "Meta/Super is reserved by the Linux desktop and is not delivered to the app; prefer Ctrl or Alt."
                            .to_string(),
                    )
                } else {
                    None
                },
            }
        }
        Platform::Windows => PlatformShortcut {
            action_id: action_id.to_string(),
            stored_combo: stored.clone(),
            native_combo: stored,
            note: None,
        },
    }
}
