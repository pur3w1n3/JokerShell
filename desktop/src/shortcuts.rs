//! 应用级快捷键：与现版 WebView `ui/src/lib/shortcuts.ts` 对齐的目录、匹配与校验。
//!
//! - 匹配规则（自定义绑定优先、内置默认回退、终端内外两档 `in-terminal`）逐条对应原版
//!   `matchShortcut`；
//! - 冲突/规范性校验复用 `jsh-prefs`（与旧端迁移共用同一实现），自定义绑定保存在
//!   `NativePreferences.shortcuts.custom`。

use std::collections::BTreeMap;

use jsh_prefs::{
    find_shortcut_conflict, normalize_shortcut_combo, shortcuts_equal, validate_shortcut_combo,
    Platform, ShortcutConflict,
};

use jsh_terminal_view::{Key, Modifiers};

/// 快捷键总览中的一行（`SHORTCUT_CATALOG` 原样对应）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogRow {
    /// 可自定义动作 id；固定/终端内置组合为 `None`。
    pub id: Option<&'static str>,
    pub keys: &'static str,
    pub label: &'static str,
    /// 生效范围："全局" / "终端内" / "终端外"。
    pub scope: &'static str,
}

/// 与 `ui/src/lib/shortcuts.ts` 的 `SHORTCUT_CATALOG` 完全一致（顺序也保持一致）。
pub const SHORTCUT_CATALOG: &[CatalogRow] = &[
    CatalogRow {
        id: Some("command-palette"),
        keys: "Ctrl+K / Ctrl+Shift+K",
        label: "打开命令面板",
        scope: "全局",
    },
    CatalogRow {
        id: Some("quit-app"),
        keys: "Ctrl+Shift+Q",
        label: "退出应用",
        scope: "全局",
    },
    CatalogRow {
        id: None,
        keys: "Alt+F4",
        label: "退出应用（系统窗口关闭）",
        scope: "全局",
    },
    CatalogRow {
        id: Some("shortcuts-help"),
        keys: "Ctrl+Shift+/",
        label: "快捷键总览",
        scope: "全局",
    },
    CatalogRow {
        id: Some("new-terminal"),
        keys: "Ctrl+T",
        label: "新建本地终端",
        scope: "终端外",
    },
    CatalogRow {
        id: Some("close-tab"),
        keys: "Ctrl+W / Ctrl+Shift+W",
        label: "关闭当前标签",
        scope: "全局",
    },
    CatalogRow {
        id: Some("undo-close"),
        keys: "Ctrl+Shift+T",
        label: "撤销关闭标签",
        scope: "全局",
    },
    CatalogRow {
        id: None,
        keys: "Ctrl+Tab / Ctrl+Shift+Tab",
        label: "下一个 / 上一个标签",
        scope: "终端内",
    },
    CatalogRow {
        id: None,
        keys: "Ctrl+1…9",
        label: "跳到第 N 个标签",
        scope: "终端内",
    },
    CatalogRow {
        id: Some("split-pane"),
        keys: "Ctrl+Shift+D",
        label: "水平拆分当前窗格",
        scope: "终端内",
    },
    CatalogRow {
        id: None,
        keys: "Alt+方向键",
        label: "在分屏窗格间移动焦点",
        scope: "终端外",
    },
    CatalogRow {
        id: None,
        keys: "Ctrl+F",
        label: "终端内搜索",
        scope: "终端内",
    },
    CatalogRow {
        id: None,
        keys: "Ctrl+C / Ctrl+Shift+C · Ctrl+V / Ctrl+Shift+V",
        label: "复制（有选区时 Ctrl+C 复制，无选区发中断）/ 粘贴（多行自动确认）",
        scope: "终端内",
    },
    CatalogRow {
        id: None,
        keys: "Ctrl+= / Ctrl+- / Ctrl+0",
        label: "放大 / 缩小 / 重置终端字号",
        scope: "终端内",
    },
    CatalogRow {
        id: None,
        keys: "Ctrl+滚轮",
        label: "临时缩放终端字号",
        scope: "终端内",
    },
    CatalogRow {
        id: None,
        keys: "Esc",
        label: "关闭弹框 / 命令面板 / 菜单",
        scope: "全局",
    },
];

/// 自定义快捷键可绑定的动作（对应 `EDITABLE_SHORTCUT_IDS`）。
pub const EDITABLE_ACTIONS: [&str; 7] = [
    "command-palette",
    "quit-app",
    "shortcuts-help",
    "new-terminal",
    "close-tab",
    "undo-close",
    "split-pane",
];

/// 自定义绑定匹配后的元数据：`(是否终端内也拦截, 可选参数)`。
fn editable_meta(id: &str) -> Option<(bool, Option<&'static str>)> {
    match id {
        "command-palette" => Some((true, None)),
        "quit-app" => Some((true, None)),
        "shortcuts-help" => Some((true, None)),
        "new-terminal" => Some((false, None)),
        "close-tab" => Some((true, None)),
        "undo-close" => Some((true, None)),
        // 与原版一致：可自定义的 split-pane 始终对应「水平拆分」。
        "split-pane" => Some((true, Some("horizontal"))),
        _ => None,
    }
}

/// 一次按键匹配出的动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedShortcut {
    pub id: &'static str,
    /// 是否在终端/图形画布焦点下也拦截（`inTerminal`）。
    pub in_terminal: bool,
    /// 方向类参数（"horizontal" / "vertical" / "left" / "right" / "up" / "down"）。
    pub arg: Option<&'static str>,
    /// 标签序号（1..=9）。
    pub num: Option<i32>,
}

impl MatchedShortcut {
    fn simple(id: &'static str, in_terminal: bool) -> Self {
        Self {
            id,
            in_terminal,
            arg: None,
            num: None,
        }
    }
}

/// 把传给 `--selftest`/快捷键模块的按键名规范化为 Combo 中的键名部分。
fn key_name(key: &Key, shift: bool) -> Option<String> {
    let raw = match key {
        Key::Text(s) => s.trim().to_string(),
        Key::Tab => "Tab".to_string(),
        Key::Enter => "Enter".to_string(),
        Key::Escape => "Escape".to_string(),
        Key::Backspace => "Backspace".to_string(),
        Key::Delete => "Delete".to_string(),
        Key::Insert => "Insert".to_string(),
        Key::Up => "ArrowUp".to_string(),
        Key::Down => "ArrowDown".to_string(),
        Key::Left => "ArrowLeft".to_string(),
        Key::Right => "ArrowRight".to_string(),
        Key::Home => "Home".to_string(),
        Key::End => "End".to_string(),
        Key::PageUp => "PageUp".to_string(),
        Key::PageDown => "PageDown".to_string(),
        Key::Function(n) => format!("F{n}"),
    };
    if raw.is_empty() {
        return None;
    }
    // 原版 formatKeyCombo：Shift+/ 上报 "?"、Shift+, 上报 "<"，统一还原为 / 与 ,。
    if shift && raw == "?" {
        return Some("/".into());
    }
    if shift && raw == "<" {
        return Some(",".into());
    }
    let mut chars = raw.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Some(c.to_uppercase().collect());
    }
    Some(raw)
}

fn is_function_key(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 2 || bytes.len() > 3 || bytes[0] != b'F' {
        return false;
    }
    bytes[1..].iter().all(|b| b.is_ascii_digit()) && matches!(name[1..].parse::<u32>(), Ok(1..=12))
}

/// 由按键事件生成规范化组合键文本；不构成应用快捷键时返回 `None`。
///
/// 规则与 `formatKeyFromEvent` / `formatKeyCombo` 一致：macOS 的 Cmd 与 Ctrl 都视为
/// 主修饰键（内部统一写作 `Ctrl`）；Windows/Linux 的 Win/Meta 保留给系统。
pub fn combo_from_event(key: &Key, mods: &Modifiers, meta: bool, shift: bool) -> Option<String> {
    let mac = cfg!(target_os = "macos");
    if !mac && meta {
        return None;
    }
    let primary = if mac { mods.ctrl || meta } else { mods.ctrl };
    let name = key_name(key, shift || mods.shift)?;
    if !primary && !mods.alt && !is_function_key(&name) {
        return None;
    }
    let mut parts = Vec::new();
    if primary {
        parts.push("Ctrl".to_string());
    }
    if shift || mods.shift {
        parts.push("Shift".to_string());
    }
    if mods.alt {
        parts.push("Alt".to_string());
    }
    parts.push(name);
    Some(parts.join("+"))
}

/// 判断 `id` 是否已有自定义绑定（有则原版禁用该动作的内置默认键）。
fn overridden(custom: &BTreeMap<String, String>, id: &str) -> bool {
    custom.get(id).is_some_and(|v| !v.trim().is_empty())
}

/// 按原版 `matchShortcut` 的优先级匹配一次按键：自定义绑定 → 内置默认组合。
pub fn match_shortcut(
    custom: &BTreeMap<String, String>,
    key: &Key,
    mods: &Modifiers,
    meta: bool,
) -> Option<MatchedShortcut> {
    // 原版 Shift 通过 e.shiftKey 判断；这里的 Modifiers 已包含 shift。
    let combo = combo_from_event(key, mods, meta, mods.shift)?;

    // 1) 用户自定义绑定优先（大小写/规范化后比较）。
    for (id, bound) in custom {
        if bound.trim().is_empty() {
            continue;
        }
        if shortcuts_equal(bound, &combo) {
            if let Some((in_terminal, arg)) = editable_meta(id) {
                let static_id = EDITABLE_ACTIONS
                    .iter()
                    .copied()
                    .find(|candidate| *candidate == id.as_str())?;
                return Some(MatchedShortcut {
                    id: static_id,
                    in_terminal,
                    arg,
                    num: None,
                });
            }
        }
    }

    let shift = mods.shift;
    let ctrl = mods.ctrl || (cfg!(target_os = "macos") && meta);
    let alt = mods.alt;

    // 组合键的键名部分（已处理 Shift+? / Shift+, 与单个字母大写）。
    let raw_name = key_name(key, shift)?;
    let lower = raw_name.to_ascii_lowercase();

    // 2) Ctrl+Shift 组合：终端里也安全，全部拦截。
    if ctrl && shift && !alt {
        if lower == "t" && !overridden(custom, "undo-close") {
            return Some(MatchedShortcut::simple("undo-close", true));
        }
        if lower == "d" && !overridden(custom, "split-pane") {
            return Some(MatchedShortcut {
                id: "split-pane",
                in_terminal: true,
                arg: Some("horizontal"),
                num: None,
            });
        }
        if lower == "k" && !overridden(custom, "command-palette") {
            return Some(MatchedShortcut::simple("command-palette", true));
        }
        if lower == "w" && !overridden(custom, "close-tab") {
            return Some(MatchedShortcut::simple("close-tab", true));
        }
        if lower == "q" && !overridden(custom, "quit-app") {
            return Some(MatchedShortcut::simple("quit-app", true));
        }
        if lower == "tab" {
            return Some(MatchedShortcut {
                id: "cycle-tab",
                in_terminal: true,
                arg: None,
                num: Some(-1),
            });
        }
        if (raw_name == "/" || raw_name == "?") && !overridden(custom, "shortcuts-help") {
            return Some(MatchedShortcut::simple("shortcuts-help", true));
        }
        return None;
    }

    // 3) Ctrl+Tab / Ctrl+1..9：终端通常不把它们当作有意义的输入。
    if ctrl && !shift && !alt {
        if lower == "tab" {
            return Some(MatchedShortcut {
                id: "cycle-tab",
                in_terminal: true,
                arg: None,
                num: Some(1),
            });
        }
        if raw_name.len() == 1 && raw_name.as_bytes()[0].is_ascii_digit() {
            let n = raw_name.as_bytes()[0] - b'0';
            if (1..=9).contains(&n) {
                return Some(MatchedShortcut {
                    id: "goto-tab",
                    in_terminal: true,
                    arg: None,
                    num: Some(n as i32),
                });
            }
        }
    }

    // 4) 以下组合终端自己有语义，只在终端外生效。
    if ctrl && !shift && !alt {
        if lower == "t" && !overridden(custom, "new-terminal") {
            return Some(MatchedShortcut::simple("new-terminal", false));
        }
        if lower == "w" && !overridden(custom, "close-tab") {
            return Some(MatchedShortcut::simple("close-tab", false));
        }
        if lower == "k" && !overridden(custom, "command-palette") {
            return Some(MatchedShortcut::simple("command-palette", false));
        }
    }
    if alt && !ctrl && !shift {
        let dir = match lower.as_str() {
            "arrowleft" => Some("left"),
            "arrowright" => Some("right"),
            "arrowup" => Some("up"),
            "arrowdown" => Some("down"),
            _ => None,
        };
        if let Some(dir) = dir {
            return Some(MatchedShortcut {
                id: "focus-pane",
                in_terminal: false,
                arg: Some(dir),
                num: None,
            });
        }
    }
    None
}

/// 原版 `shortcutConflictMessage` 的中文提示。
pub fn conflict_message(conflict: &ShortcutConflict) -> String {
    match conflict.source.as_str() {
        "custom" => format!(
            "快捷键 {} 已被「{}」自定义占用",
            conflict.combo, conflict.label
        ),
        "builtin" => format!(
            "快捷键 {} 与「{}」内置快捷键冲突",
            conflict.combo, conflict.label
        ),
        _ => format!("快捷键 {} 与{}冲突", conflict.combo, conflict.label),
    }
}

/// 尝试把录制到的组合键绑定到 `action_id`；成功返回规范化后的组合键，并把结果写入
/// `custom`（与原版一致：只修改该动作自身，不清理其它绑定）。
pub fn bind_recorded_combo(
    custom: &mut BTreeMap<String, String>,
    action_id: &str,
    combo: &str,
) -> Result<String, String> {
    if !EDITABLE_ACTIONS.contains(&action_id) {
        return Err("未知的可自定义快捷键动作".into());
    }
    validate_shortcut_combo(combo, Platform::current()).map_err(|e| e.to_string())?;
    let normalized = normalize_shortcut_combo(combo);
    if let Some(conflict) = find_shortcut_conflict(action_id, &normalized, custom) {
        return Err(conflict_message(&conflict));
    }
    custom.insert(action_id.to_string(), normalized.clone());
    Ok(normalized)
}

/// 读取某动作当前展示的组合键：自定义优先，否则回退到默认目录文本。
pub fn display_keys(custom: &BTreeMap<String, String>, action_id: &str) -> String {
    if let Some(bound) = custom.get(action_id) {
        if !bound.trim().is_empty() {
            // macOS 上按原版语义把主修饰键显示为 Cmd。
            if cfg!(target_os = "macos") {
                return jsh_prefs::shortcut_for_platform(action_id, bound, Platform::MacOs)
                    .native_combo;
            }
            return normalize_shortcut_combo(bound);
        }
    }
    SHORTCUT_CATALOG
        .iter()
        .find(|row| row.id == Some(action_id))
        .map(|row| row.keys.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, shift: bool, alt: bool) -> Modifiers {
        Modifiers { ctrl, shift, alt }
    }

    #[test]
    fn matches_default_shortcuts_and_terminal_tiers() {
        let custom = BTreeMap::new();
        let m = match_shortcut(
            &custom,
            &Key::Text("k".into()),
            &mods(true, false, false),
            false,
        )
        .expect("Ctrl+K");
        assert_eq!(m.id, "command-palette");
        assert!(!m.in_terminal);

        let m = match_shortcut(
            &custom,
            &Key::Text("K".into()),
            &mods(true, true, false),
            false,
        )
        .expect("Ctrl+Shift+K");
        assert_eq!(m.id, "command-palette");
        assert!(m.in_terminal);

        let m = match_shortcut(
            &custom,
            &Key::Text("?".into()),
            &mods(true, true, false),
            false,
        )
        .expect("Ctrl+Shift+?");
        assert_eq!(m.id, "shortcuts-help");

        let m = match_shortcut(
            &custom,
            &Key::Text("d".into()),
            &mods(true, true, false),
            false,
        )
        .expect("Ctrl+Shift+D");
        assert_eq!(m.id, "split-pane");
        assert_eq!(m.arg, Some("horizontal"));
        assert!(m.in_terminal);

        let m =
            match_shortcut(&custom, &Key::Tab, &mods(true, false, false), false).expect("Ctrl+Tab");
        assert_eq!((m.id, m.num), ("cycle-tab", Some(1)));
        let m = match_shortcut(&custom, &Key::Tab, &mods(true, true, false), false)
            .expect("Ctrl+Shift+Tab");
        assert_eq!((m.id, m.num), ("cycle-tab", Some(-1)));
        let m = match_shortcut(
            &custom,
            &Key::Text("3".into()),
            &mods(true, false, false),
            false,
        )
        .expect("Ctrl+3");
        assert_eq!((m.id, m.num), ("goto-tab", Some(3)));
        let m = match_shortcut(&custom, &Key::Left, &mods(false, false, true), false)
            .expect("Alt+Left");
        assert_eq!((m.id, m.arg), ("focus-pane", Some("left")));
        assert!(!m.in_terminal);
    }

    #[test]
    fn custom_binding_overrides_default_and_validates_conflicts() {
        let mut custom = BTreeMap::new();
        let bound = bind_recorded_combo(&mut custom, "undo-close", "Ctrl+Shift+Y").unwrap();
        assert_eq!(bound, "Ctrl+Shift+Y");
        // 默认 Ctrl+Shift+T 因该动作被自定义而停用。
        assert!(match_shortcut(
            &custom,
            &Key::Text("T".into()),
            &mods(true, true, false),
            false
        )
        .is_none());
        let m = match_shortcut(
            &custom,
            &Key::Text("y".into()),
            &mods(true, true, false),
            false,
        )
        .expect("自定义撤销快捷键");
        assert_eq!(m.id, "undo-close");
        assert!(m.in_terminal);

        // 与内置冲突、与固定组合冲突、与自定义冲突都要给出原版提示。
        let err = bind_recorded_combo(&mut custom, "close-tab", "Ctrl+Shift+T").unwrap_err();
        assert!(err.contains("内置快捷键冲突"), "err={err}");
        let err = bind_recorded_combo(&mut custom, "close-tab", "Ctrl+F").unwrap_err();
        assert!(err.contains("Ctrl+F"), "err={err}");
        let err = bind_recorded_combo(&mut custom, "close-tab", "Ctrl+Shift+Y").unwrap_err();
        assert!(err.contains("自定义占用"), "err={err}");
        assert_eq!(custom.get("close-tab"), None);
    }

    #[test]
    fn combo_from_event_normalizes_and_rejects_reserved() {
        let m = mods(true, true, false);
        assert_eq!(
            combo_from_event(&Key::Text("?".into()), &m, false, true).as_deref(),
            Some("Ctrl+Shift+/")
        );
        assert_eq!(
            combo_from_event(
                &Key::Text("T".into()),
                &mods(true, false, false),
                false,
                false
            )
            .as_deref(),
            Some("Ctrl+T")
        );
        assert!(combo_from_event(
            &Key::Text("a".into()),
            &mods(false, false, false),
            false,
            false
        )
        .is_none());
        assert!(combo_from_event(
            &Key::Text("k".into()),
            &mods(false, false, false),
            true,
            false
        )
        .is_none());
    }

    #[test]
    fn catalog_matches_legacy_editable_ids() {
        for id in EDITABLE_ACTIONS {
            assert!(
                SHORTCUT_CATALOG.iter().any(|r| r.id == Some(id)),
                "目录缺少 {id}"
            );
            assert!(SHORTCUT_CATALOG
                .iter()
                .any(|r| r.id == Some(id) && !r.label.is_empty()));
        }
        assert_eq!(SHORTCUT_CATALOG.len(), 16);
    }
}
