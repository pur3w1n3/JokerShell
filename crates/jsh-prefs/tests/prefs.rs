use jsh_prefs::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn ls(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn export(local: &[(&str, &str)]) -> String {
    export_from_local_storage(&ls(local)).expect("export should succeed")
}

fn import(local: &[(&str, &str)]) -> ImportedLegacy {
    import_from_legacy_json(&export(local)).expect("import should succeed")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "jsh-prefs-test-{}-{}-{}",
        std::process::id(),
        name,
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn split_tree(splits: usize) -> Value {
    if splits == 0 {
        json!({"kind": "leaf"})
    } else {
        json!({
            "kind": "split",
            "direction": "horizontal",
            "ratio": 0.5,
            "first": split_tree(splits - 1),
            "second": {"kind": "leaf"}
        })
    }
}

#[test]
fn full_export_import_roundtrip_all_nine_keys() {
    let pane_layout = json!({
        "version": 1,
        "byProfile": {
            "p1": {
                "kind": "split",
                "direction": "horizontal",
                "ratio": 0.4,
                "first": {"kind": "leaf", "id": "pane-1", "sessionId": 7},
                "second": {
                    "kind": "split",
                    "direction": "vertical",
                    "ratio": 0.6,
                    "first": {"kind": "leaf"},
                    "second": {"kind": "leaf"}
                }
            },
            "p2": {"kind": "leaf"}
        }
    })
    .to_string();
    let shortcuts = json!({
        "command-palette": "control+shift+p",
        "undo-close": "Ctrl+Alt+Z"
    })
    .to_string();
    let local = vec![
        (LEGACY_GROUPS_KEY, r#"["空分组"," 生产 ","生产","研发"]"#),
        (LEGACY_GROUP_SEL_KEY, "g:生产"),
        (LEGACY_DENSITY_KEY, "compact"),
        (LEGACY_PANE_LAYOUT_KEY, pane_layout.as_str()),
        (LEGACY_SHORTCUTS_KEY, shortcuts.as_str()),
        (LEGACY_FILE_PANEL_WIDTH_KEY, "320"),
        (LEGACY_SETTINGS_SIZE_KEY, r#"{"w":1000,"h":700}"#),
        (LEGACY_CLOSE_ACTION_KEY, "tray"),
        (LEGACY_GFX_RENDERER_KEY, "canvas2d"),
    ];

    let exported = export(&local);
    // Stable/deterministic export and whitelist-only envelope.
    assert_eq!(exported, export(&local));
    assert!(exported.contains("\"schemaVersion\": 1"));
    assert!(exported.contains(LEGACY_EXPORT_KIND));
    assert!(exported.contains("\"localStorage\""));
    assert!(!exported.contains("\"exportedAt\""));

    let imported = import_from_legacy_json(&exported).unwrap();
    let prefs = &imported.preferences;
    let report = &imported.report;

    assert_eq!(prefs.schema_version, SCHEMA_VERSION);
    assert_eq!(prefs.groups, vec!["空分组", "生产", "研发"]);
    assert_eq!(
        prefs.connections.group_sel,
        GroupSelection::Custom("生产".to_string())
    );
    assert_eq!(prefs.connections.density, ListDensity::Compact);
    assert_eq!(prefs.pane_layout.by_profile.len(), 2);
    match prefs.pane_layout.by_profile.get("p1").unwrap() {
        PaneTemplate::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            assert_eq!(*direction, PaneDirection::Horizontal);
            assert!((*ratio - 0.4).abs() < f64::EPSILON);
            assert_eq!(**first, PaneTemplate::Leaf);
            match &**second {
                PaneTemplate::Split {
                    direction, ratio, ..
                } => {
                    assert_eq!(*direction, PaneDirection::Vertical);
                    assert!((*ratio - 0.6).abs() < f64::EPSILON);
                }
                _ => panic!("expected nested split"),
            }
        }
        _ => panic!("expected split template"),
    }
    assert_eq!(
        prefs.pane_layout.by_profile.get("p2"),
        Some(&PaneTemplate::Leaf)
    );
    assert_eq!(
        prefs
            .shortcuts
            .custom
            .get("command-palette")
            .map(String::as_str),
        Some("Ctrl+Shift+P")
    );
    assert_eq!(
        prefs.shortcuts.custom.get("undo-close").map(String::as_str),
        Some("Ctrl+Alt+Z")
    );
    assert_eq!(prefs.file_panel_width, 320);
    assert_eq!(
        prefs.settings_dialog_size,
        DialogSize {
            w: 1000.0,
            h: 700.0
        }
    );
    assert_eq!(prefs.close_action, CloseAction::Tray);
    assert_eq!(prefs.legacy_gfx_renderer.as_deref(), Some("canvas2d"));
    assert!(prefs
        .migration
        .as_ref()
        .unwrap()
        .source_fingerprint
        .starts_with("fnv1a64:"));

    assert_eq!(report.missing_keys.len(), 0);
    assert_eq!(report.imported_keys.len(), 8);
    assert!(!report
        .imported_keys
        .iter()
        .any(|k| k == LEGACY_GFX_RENDERER_KEY));
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("non-persisted fields on leaf")));
    assert_eq!(report.legacy_gfx_renderer.as_deref(), Some("canvas2d"));
    assert_eq!(report.explained_differences.len(), 1);
    let diff = &report.explained_differences[0];
    assert_eq!(diff.key, LEGACY_GFX_RENDERER_KEY);
    assert_eq!(diff.legacy_value.as_deref(), Some("canvas2d"));
    assert!(diff.disposition.contains("reselect-in-native"));
    assert!(diff.reason.contains("native"));
    assert!(report
        .discarded
        .iter()
        .any(|d| d.key == LEGACY_GROUPS_KEY && d.reason.contains("duplicate group")));
}

#[test]
fn missing_keys_apply_defaults() {
    let exported = export(&[]);
    let imported = import_from_legacy_json(&exported).unwrap();
    let prefs = imported.preferences;
    let defaults = NativePreferences::new();
    assert_eq!(prefs.schema_version, defaults.schema_version);
    assert_eq!(prefs.groups, defaults.groups);
    assert_eq!(prefs.connections, defaults.connections);
    assert_eq!(prefs.pane_layout, defaults.pane_layout);
    assert_eq!(prefs.shortcuts, defaults.shortcuts);
    assert_eq!(prefs.file_panel_width, FILE_PANEL_WIDTH_DEFAULT);
    assert_eq!(prefs.settings_dialog_size, DialogSize::default());
    assert_eq!(prefs.close_action, CloseAction::Ask);
    assert_eq!(prefs.legacy_gfx_renderer, None);
    assert_eq!(imported.report.missing_keys.len(), 9);
    assert!(imported.report.imported_keys.is_empty());
    assert!(imported.report.defaulted_keys.is_empty());
    assert!(imported.report.explained_differences.is_empty());
    assert!(imported.report.discarded.is_empty());
}

#[test]
fn groups_normalize_preserve_empty_and_dedupe() {
    let long = "x".repeat(60);
    let raw = json!(["", "   ", 42, " 空分组 ", "空分组", "A", " B ", "A", long]).to_string();
    let imported = import(&[(LEGACY_GROUPS_KEY, raw.as_str())]);
    let groups = &imported.preferences.groups;
    assert_eq!(groups.len(), 4);
    assert_eq!(groups[0], "空分组");
    assert_eq!(groups[1], "A");
    assert_eq!(groups[2], "B");
    assert_eq!(groups[3].chars().count(), 40);
    assert!(groups
        .iter()
        .all(|g| g == "空分组" || g == "A" || g == "B" || g.chars().count() == 40));

    let discarded = &imported.report.discarded;
    assert!(discarded.iter().any(|d| d.reason.contains("not a string")));
    assert!(discarded.iter().any(|d| d.reason.contains("empty group")));
    assert!(discarded
        .iter()
        .any(|d| d.reason.contains("duplicate group")));

    // Invalid JSON -> empty defaults with recorded reason.
    let bad = import(&[(LEGACY_GROUPS_KEY, "not-json")]);
    assert!(bad.preferences.groups.is_empty());
    assert!(bad
        .report
        .defaulted_keys
        .contains(&LEGACY_GROUPS_KEY.to_string()));
    assert!(bad
        .report
        .discarded
        .iter()
        .any(|d| d.key == LEGACY_GROUPS_KEY && d.reason.contains("invalid JSON array")));

    // Non-array JSON also falls back.
    let non_array = import(&[(LEGACY_GROUPS_KEY, r#"{"a":1}"#)]);
    assert!(non_array.preferences.groups.is_empty());
    assert!(non_array
        .report
        .defaulted_keys
        .contains(&LEGACY_GROUPS_KEY.to_string()));
}

#[test]
fn combine_groups_with_associated_dedupes() {
    let primary = vec![
        "空分组".to_string(),
        " 开发 ".to_string(),
        "开发".to_string(),
    ];
    let associated = vec!["开发".to_string(), "生产".to_string(), "  ".to_string()];
    assert_eq!(
        combine_groups(&primary, &associated),
        vec!["空分组", "开发", "生产"]
    );

    // Associated group satisfies a custom group selection not in localStorage groups.
    let exported = export(&[
        (LEGACY_GROUPS_KEY, r#"["空分组"]"#),
        (LEGACY_GROUP_SEL_KEY, "g:生产"),
    ]);
    let options = ImportOptions {
        platform: Platform::Linux,
        associated_groups: vec!["生产".to_string()],
        workspace_size: None,
    };
    let imported = import_from_legacy_json_with_options(&exported, &options).unwrap();
    assert_eq!(imported.preferences.groups, vec!["空分组", "生产"]);
    assert_eq!(
        imported.preferences.connections.group_sel,
        GroupSelection::Custom("生产".to_string())
    );
    assert!(imported
        .report
        .imported_keys
        .contains(&LEGACY_GROUP_SEL_KEY.to_string()));

    // Runtime reconcile API combines later DB groups and falls back when selected group vanished.
    let mut prefs = imported.preferences;
    assert!(prefs.reconcile_group_selection(&["生产".to_string(), "研发".to_string()]));
    assert_eq!(prefs.groups, vec!["空分组", "生产", "研发"]);
    assert!(!prefs.reconcile_group_selection(&["生产".to_string(), "研发".to_string()]));
    let mut orphan = prefs.clone();
    orphan.groups = vec!["空分组".to_string()];
    orphan.connections.group_sel = GroupSelection::Custom("已删除".to_string());
    assert!(orphan.reconcile_group_selection(&[]));
    assert_eq!(orphan.connections.group_sel, GroupSelection::All);
}

#[test]
fn group_sel_validation_and_deleted_fallback() {
    for builtin in ["all", "fav", "recent"] {
        let imported = import(&[(LEGACY_GROUP_SEL_KEY, builtin)]);
        assert_eq!(
            imported.preferences.connections.group_sel,
            GroupSelection::parse(builtin).unwrap()
        );
        assert!(imported
            .report
            .imported_keys
            .contains(&LEGACY_GROUP_SEL_KEY.to_string()));
    }

    let custom = import(&[
        (LEGACY_GROUPS_KEY, r#"["生产"]"#),
        (LEGACY_GROUP_SEL_KEY, "g:生产"),
    ]);
    assert_eq!(
        custom.preferences.connections.group_sel,
        GroupSelection::Custom("生产".to_string())
    );

    let too_long = format!("g:{}", "x".repeat(41));
    for invalid in [
        "bogus",
        "g:",
        "g:   ",
        "g: padded ",
        "fav ",
        too_long.as_str(),
    ] {
        let imported = import(&[
            (LEGACY_GROUPS_KEY, r#"["生产"]"#),
            (LEGACY_GROUP_SEL_KEY, invalid),
        ]);
        assert_eq!(
            imported.preferences.connections.group_sel,
            GroupSelection::All
        );
        assert!(imported
            .report
            .defaulted_keys
            .contains(&LEGACY_GROUP_SEL_KEY.to_string()));
        assert!(
            imported
                .report
                .discarded
                .iter()
                .any(|d| d.key == LEGACY_GROUP_SEL_KEY
                    && d.reason.contains("invalid group selection"))
        );
    }

    // Syntactically valid custom group that no longer exists -> fallback all.
    let deleted = import(&[
        (LEGACY_GROUPS_KEY, r#"["生产"]"#),
        (LEGACY_GROUP_SEL_KEY, "g:已删除"),
    ]);
    assert_eq!(
        deleted.preferences.connections.group_sel,
        GroupSelection::All
    );
    assert!(deleted
        .report
        .discarded
        .iter()
        .any(|d| d.key == LEGACY_GROUP_SEL_KEY && d.reason.contains("no longer exists")));
    assert!(deleted
        .report
        .defaulted_keys
        .contains(&LEGACY_GROUP_SEL_KEY.to_string()));
}

#[test]
fn density_validation_and_default() {
    let compact = import(&[(LEGACY_DENSITY_KEY, "compact")]);
    assert_eq!(
        compact.preferences.connections.density,
        ListDensity::Compact
    );
    assert!(compact
        .report
        .imported_keys
        .contains(&LEGACY_DENSITY_KEY.to_string()));

    let comfortable = import(&[(LEGACY_DENSITY_KEY, "comfortable")]);
    assert_eq!(
        comfortable.preferences.connections.density,
        ListDensity::Comfortable
    );
    assert!(comfortable
        .report
        .imported_keys
        .contains(&LEGACY_DENSITY_KEY.to_string()));

    for invalid in ["Compact", " compact", "dense", ""] {
        let imported = import(&[(LEGACY_DENSITY_KEY, invalid)]);
        assert_eq!(
            imported.preferences.connections.density,
            ListDensity::Comfortable
        );
        assert!(imported
            .report
            .defaulted_keys
            .contains(&LEGACY_DENSITY_KEY.to_string()));
        assert!(imported
            .report
            .discarded
            .iter()
            .any(|d| d.key == LEGACY_DENSITY_KEY && d.reason.contains("invalid list density")));
    }
}

#[test]
fn pane_layout_sanitize_ratio_direction_and_depth() {
    let by_profile = json!({
        "p_clamp": {
            "kind": "split",
            "direction": "horizontal",
            "ratio": 0.01,
            "first": {"kind": "leaf"},
            "second": {
                "kind": "split",
                "direction": "vertical",
                "ratio": 0.99,
                "first": {"kind": "leaf"},
                "second": {"kind": "leaf"}
            }
        },
        "p_missing_ratio": {
            "kind": "split",
            "direction": "vertical",
            "first": {"kind": "leaf"},
            "second": {"kind": "leaf"}
        },
        "p_bad_dir": {
            "kind": "split",
            "direction": "diagonal",
            "ratio": 0.5,
            "first": {"kind": "leaf"},
            "second": {"kind": "leaf"}
        },
        "p_row_alias_not_accepted": {
            "kind": "split",
            "direction": "row",
            "ratio": 0.5,
            "first": {"kind": "leaf"},
            "second": {"kind": "leaf"}
        },
        "p_leaf_with_session": {"kind": "leaf", "id": "pane-9", "sessionId": 42},
        "p_depth8": split_tree(8),
        "p_depth9": split_tree(9),
        "": {"kind": "leaf"}
    });
    let raw = json!({"version": 1, "byProfile": by_profile}).to_string();
    let imported = import(&[(LEGACY_PANE_LAYOUT_KEY, raw.as_str())]);
    let map = &imported.preferences.pane_layout.by_profile;

    assert_eq!(map.len(), 4);
    match map.get("p_clamp").unwrap() {
        PaneTemplate::Split { ratio, second, .. } => {
            assert!((*ratio - PANE_RATIO_MIN).abs() < f64::EPSILON);
            match &**second {
                PaneTemplate::Split { ratio, .. } => {
                    assert!((*ratio - PANE_RATIO_MAX).abs() < f64::EPSILON);
                }
                _ => panic!("expected nested split"),
            }
        }
        _ => panic!("expected split"),
    }
    match map.get("p_missing_ratio").unwrap() {
        PaneTemplate::Split { ratio, .. } => {
            assert!((*ratio - PANE_RATIO_DEFAULT).abs() < f64::EPSILON);
        }
        _ => panic!("expected split"),
    }
    assert_eq!(map.get("p_leaf_with_session"), Some(&PaneTemplate::Leaf));
    // 8 splits accepted, 9 splits rejected (matches `depth > 8` rule).
    assert!(matches!(
        map.get("p_depth8"),
        Some(PaneTemplate::Split { .. })
    ));
    assert!(!map.contains_key("p_depth9"));
    assert!(!map.contains_key("p_bad_dir"));
    assert!(!map.contains_key("p_row_alias_not_accepted"));
    assert!(!map.contains_key(""));

    let discarded = &imported.report.discarded;
    assert!(discarded
        .iter()
        .any(|d| d.item.as_deref() == Some("p_depth9") && d.reason.contains("depth")));
    assert!(discarded
        .iter()
        .any(|d| d.item.as_deref() == Some("p_bad_dir") && d.reason.contains("direction")));
    assert!(discarded
        .iter()
        .any(|d| d.item.as_deref() == Some("p_row_alias_not_accepted")));
    assert!(discarded
        .iter()
        .any(|d| d.item.as_deref() == Some("") && d.reason.contains("profile id")));
    assert!(imported
        .report
        .warnings
        .iter()
        .any(|w| w.contains("ratio") && w.contains("clamped")));
    assert!(imported
        .report
        .warnings
        .iter()
        .any(|w| w.contains("missing or non-numeric ratio")));
    assert!(imported
        .report
        .warnings
        .iter()
        .any(|w| w.contains("non-persisted fields on leaf")));
    // Never persist sessionId in serialized output.
    let json = imported.preferences.to_json_pretty().unwrap();
    assert!(!json.contains("sessionId"));
    assert!(!json.contains("pane-9"));

    // Unsupported version and invalid JSON fall back to empty layout.
    for bad in [
        json!({"version": 2, "byProfile": {"p": {"kind": "leaf"}}}).to_string(),
        "{not-json".to_string(),
        json!({"version": 1}).to_string(),
    ] {
        let imported = import(&[(LEGACY_PANE_LAYOUT_KEY, bad.as_str())]);
        assert!(imported.preferences.pane_layout.by_profile.is_empty());
        assert!(imported
            .report
            .defaulted_keys
            .contains(&LEGACY_PANE_LAYOUT_KEY.to_string()));
    }
}

#[test]
fn shortcuts_whitelist_normalize_and_conflicts() {
    let raw = json!({
        "command-palette": "control+shift+p",
        "quit-app": "Ctrl+Shift+P",
        "shortcuts-help": "Ctrl+T",
        "new-terminal": "Ctrl+Tab",
        "close-tab": "Shift+Tab",
        "undo-close": "Ctrl+Alt+Z",
        "split-pane": "Ctrl+Shift+D",
        "not-an-action": "Ctrl+Alt+Q"
    })
    .to_string();
    let imported = import(&[(LEGACY_SHORTCUTS_KEY, raw.as_str())]);
    let custom = &imported.preferences.shortcuts.custom;
    assert_eq!(custom.len(), 3);
    assert_eq!(
        custom.get("command-palette").map(String::as_str),
        Some("Ctrl+Shift+P")
    );
    assert_eq!(
        custom.get("undo-close").map(String::as_str),
        Some("Ctrl+Alt+Z")
    );
    // Own default combo is allowed (explicit override, no conflict with itself).
    assert_eq!(
        custom.get("split-pane").map(String::as_str),
        Some("Ctrl+Shift+D")
    );

    let discarded = &imported.report.discarded;
    assert!(discarded.iter().any(
        |d| d.item.as_deref() == Some("quit-app") && d.reason.contains("conflicts with custom")
    ));
    assert!(discarded
        .iter()
        .any(|d| d.item.as_deref() == Some("shortcuts-help")
            && d.reason.contains("conflicts with builtin")));
    assert!(discarded
        .iter()
        .any(|d| d.item.as_deref() == Some("new-terminal")
            && d.reason.contains("conflicts with fixed")));
    assert!(discarded
        .iter()
        .any(|d| d.item.as_deref() == Some("close-tab")
            && d.reason.contains("invalid shortcut combo")));
    assert!(discarded
        .iter()
        .any(|d| d.item.as_deref() == Some("not-an-action")
            && d.reason.contains("unknown shortcut action")));

    // Non-object / non-string entries.
    let bad_type = import(&[(
        LEGACY_SHORTCUTS_KEY,
        r#"{"new-terminal": 5, "close-tab": ""}"#,
    )]);
    assert!(bad_type.preferences.shortcuts.custom.is_empty());
    assert_eq!(bad_type.report.discarded.len(), 2);
    let bad_json = import(&[(LEGACY_SHORTCUTS_KEY, "[]")]);
    assert!(bad_json.preferences.shortcuts.custom.is_empty());
    assert!(bad_json
        .report
        .defaulted_keys
        .contains(&LEGACY_SHORTCUTS_KEY.to_string()));
}

#[test]
fn shortcuts_platform_validation_and_annotation() {
    // macOS: legacy Ctrl primary modifier is annotated as Cmd.
    let exported = export(&[(LEGACY_SHORTCUTS_KEY, r#"{"new-terminal":"Ctrl+Alt+T"}"#)]);
    let mac = import_from_legacy_json_with_options(
        &exported,
        &ImportOptions {
            platform: Platform::MacOs,
            associated_groups: vec![],
            workspace_size: None,
        },
    )
    .unwrap();
    let annotated = mac.preferences.platform_shortcuts(Platform::MacOs);
    assert_eq!(annotated.len(), 1);
    assert_eq!(annotated[0].action_id, "new-terminal");
    assert_eq!(annotated[0].stored_combo, "Ctrl+Alt+T");
    assert_eq!(annotated[0].native_combo, "Cmd+Alt+T");
    assert!(annotated[0].note.as_deref().unwrap().contains("Cmd"));

    let win = shortcut_for_platform("new-terminal", "Ctrl+Alt+T", Platform::Windows);
    assert_eq!(win.native_combo, "Ctrl+Alt+T");
    assert!(win.note.is_none());

    // macOS allows Cmd/Meta (normalized to Meta).
    let mac_meta = import_from_legacy_json_with_options(
        &export(&[(LEGACY_SHORTCUTS_KEY, r#"{"command-palette":"cmd+shift+p"}"#)]),
        &ImportOptions {
            platform: Platform::MacOs,
            associated_groups: vec![],
            workspace_size: None,
        },
    )
    .unwrap();
    assert_eq!(
        mac_meta
            .preferences
            .shortcuts
            .custom
            .get("command-palette")
            .map(String::as_str),
        Some("Shift+Meta+P")
    );

    // Linux / Windows reject Meta (Super reserved by OS).
    for platform in [Platform::Linux, Platform::Windows] {
        let result = import_from_legacy_json_with_options(
            &export(&[(LEGACY_SHORTCUTS_KEY, r#"{"new-terminal":"Meta+Alt+T"}"#)]),
            &ImportOptions {
                platform,
                associated_groups: vec![],
                workspace_size: None,
            },
        )
        .unwrap();
        assert!(result.preferences.shortcuts.custom.is_empty());
        assert!(result
            .report
            .discarded
            .iter()
            .any(|d| d.item.as_deref() == Some("new-terminal") && d.reason.contains("reserved")));
    }

    assert_eq!(
        validate_shortcut_combo("Meta+K", Platform::Linux),
        Err(ShortcutComboError::MetaReservedOnPlatform)
    );
    assert_eq!(
        validate_shortcut_combo("Meta+K", Platform::Windows),
        Err(ShortcutComboError::MetaReservedOnPlatform)
    );
    assert!(validate_shortcut_combo("Ctrl+Shift+K", Platform::Linux).is_ok());
    assert_eq!(
        validate_shortcut_combo("Shift+Tab", Platform::Windows),
        Err(ShortcutComboError::RequiresModifierOrFunctionKey)
    );
    assert_eq!(
        validate_shortcut_combo("Ctrl+", Platform::Windows),
        Err(ShortcutComboError::MissingKey)
    );
    assert!(validate_shortcut_combo("F5", Platform::Windows).is_ok());
    assert!(validate_shortcut_combo("Alt+F4", Platform::Windows).is_ok());
    assert_eq!(normalize_shortcut_combo("command+alt+x"), "Alt+Meta+X");
}

#[test]
fn file_panel_width_boundaries() {
    for (raw, expected) in [("220", 220), ("640", 640), (" 300 ", 300)] {
        let imported = import(&[(LEGACY_FILE_PANEL_WIDTH_KEY, raw)]);
        assert_eq!(imported.preferences.file_panel_width, expected);
        assert!(imported
            .report
            .imported_keys
            .contains(&LEGACY_FILE_PANEL_WIDTH_KEY.to_string()));
    }
    // Fractional values inside range round to nearest logical pixel.
    let rounded = import(&[(LEGACY_FILE_PANEL_WIDTH_KEY, "300.6")]);
    assert_eq!(rounded.preferences.file_panel_width, 301);
    assert!(rounded
        .report
        .warnings
        .iter()
        .any(|w| w.contains("rounded")));

    for invalid in [
        "219", "641", "abc", "", "0", "-1", "NaN", "inf", "640.4", "219.9",
    ] {
        let imported = import(&[(LEGACY_FILE_PANEL_WIDTH_KEY, invalid)]);
        assert_eq!(
            imported.preferences.file_panel_width, 272,
            "raw={invalid:?}"
        );
        assert!(imported
            .report
            .defaulted_keys
            .contains(&LEGACY_FILE_PANEL_WIDTH_KEY.to_string()));
        assert!(imported
            .report
            .discarded
            .iter()
            .any(|d| d.key == LEGACY_FILE_PANEL_WIDTH_KEY && d.reason.contains("220-640")));
    }

    // Missing -> default, but reported as missing rather than invalid.
    let missing = import(&[]);
    assert_eq!(missing.preferences.file_panel_width, 272);
    assert!(missing
        .report
        .missing_keys
        .contains(&LEGACY_FILE_PANEL_WIDTH_KEY.to_string()));
}

#[test]
fn settings_dialog_size_clamp() {
    // No workspace: valid size kept inside reasonable range.
    let kept = import(&[(LEGACY_SETTINGS_SIZE_KEY, r#"{"w":1000,"h":700}"#)]);
    assert_eq!(
        kept.preferences.settings_dialog_size,
        DialogSize {
            w: 1000.0,
            h: 700.0
        }
    );

    // No workspace: too small -> min 720x520; huge -> 8192 cap.
    let small = import(&[(LEGACY_SETTINGS_SIZE_KEY, r#"{"w":100,"h":50}"#)]);
    assert_eq!(
        small.preferences.settings_dialog_size,
        DialogSize { w: 720.0, h: 520.0 }
    );
    assert!(small.report.warnings.iter().any(|w| w.contains("clamped")));
    let huge = import(&[(LEGACY_SETTINGS_SIZE_KEY, r#"{"w":99999,"h":99999}"#)]);
    assert_eq!(
        huge.preferences.settings_dialog_size,
        DialogSize {
            w: 8192.0,
            h: 8192.0
        }
    );

    // Invalid size -> default 960x720.
    for invalid in [
        r#"{"w":0,"h":700}"#,
        r#"{"w":"960","h":700}"#,
        r#"{"w":-10,"h":700}"#,
        r#"{"h":700}"#,
        "null",
    ] {
        let imported = import(&[(LEGACY_SETTINGS_SIZE_KEY, invalid)]);
        assert_eq!(
            imported.preferences.settings_dialog_size,
            DialogSize::default()
        );
        assert!(imported
            .report
            .defaulted_keys
            .contains(&LEGACY_SETTINGS_SIZE_KEY.to_string()));
    }

    // Workspace provided: matches clampDialogRect formula (min(720, maxW) .. maxW).
    let exported = export(&[(LEGACY_SETTINGS_SIZE_KEY, r#"{"w":2000,"h":1500}"#)]);
    let clamped = import_from_legacy_json_with_options(
        &exported,
        &ImportOptions {
            platform: Platform::Windows,
            associated_groups: vec![],
            workspace_size: Some((1280.0, 720.0)),
        },
    )
    .unwrap();
    assert_eq!(
        clamped.preferences.settings_dialog_size,
        DialogSize {
            w: 1256.0,
            h: 696.0
        }
    );
    // Tiny viewport: min clamps to viewport max.
    let tiny = import_from_legacy_json_with_options(
        &export(&[(LEGACY_SETTINGS_SIZE_KEY, r#"{"w":960,"h":720}"#)]),
        &ImportOptions {
            platform: Platform::Windows,
            associated_groups: vec![],
            workspace_size: Some((600.0, 500.0)),
        },
    )
    .unwrap();
    assert_eq!(
        tiny.preferences.settings_dialog_size,
        DialogSize { w: 576.0, h: 476.0 }
    );

    // Direct helper + runtime clamp API.
    assert_eq!(
        clamp_dialog_size(DialogSize { w: 960.0, h: 720.0 }, Some((1440.0, 900.0))),
        DialogSize { w: 960.0, h: 720.0 }
    );
    let mut prefs = NativePreferences::new();
    prefs.settings_dialog_size = DialogSize {
        w: 2000.0,
        h: 1500.0,
    };
    assert!(prefs.clamp_settings_dialog_size(Some((1440.0, 900.0))));
    assert_eq!(
        prefs.settings_dialog_size,
        DialogSize {
            w: 1416.0,
            h: 876.0
        }
    );
    assert!(!prefs.clamp_settings_dialog_size(Some((1440.0, 900.0))));
}

#[test]
fn close_action_and_no_tray_behavior() {
    for (raw, expected) in [
        ("ask", CloseAction::Ask),
        ("tray", CloseAction::Tray),
        ("quit", CloseAction::Quit),
    ] {
        let imported = import(&[(LEGACY_CLOSE_ACTION_KEY, raw)]);
        assert_eq!(imported.preferences.close_action, expected);
        assert!(imported
            .report
            .imported_keys
            .contains(&LEGACY_CLOSE_ACTION_KEY.to_string()));
    }

    let mut prefs = import(&[(LEGACY_CLOSE_ACTION_KEY, "tray")]).preferences;
    assert_eq!(prefs.effective_close_action(true), CloseAction::Tray);
    // No tray -> explicit recoverable behavior (ask) instead of hiding.
    assert_eq!(prefs.effective_close_action(false), CloseAction::Ask);
    prefs.close_action = CloseAction::Quit;
    assert_eq!(prefs.effective_close_action(false), CloseAction::Quit);

    for invalid in ["minimize", "Tray", "", "close"] {
        let imported = import(&[(LEGACY_CLOSE_ACTION_KEY, invalid)]);
        assert_eq!(imported.preferences.close_action, CloseAction::Ask);
        assert!(imported
            .report
            .defaulted_keys
            .contains(&LEGACY_CLOSE_ACTION_KEY.to_string()));
        assert!(imported
            .report
            .discarded
            .iter()
            .any(|d| d.key == LEGACY_CLOSE_ACTION_KEY && d.reason.contains("ask/tray/quit")));
    }
}

#[test]
fn gfx_renderer_is_explained_difference_not_migrated() {
    let imported = import(&[
        (LEGACY_GROUPS_KEY, r#"["空分组"]"#),
        (LEGACY_GFX_RENDERER_KEY, "canvas2d"),
    ]);
    assert_eq!(
        imported.preferences.legacy_gfx_renderer.as_deref(),
        Some("canvas2d")
    );
    assert_eq!(
        imported.report.legacy_gfx_renderer.as_deref(),
        Some("canvas2d")
    );
    assert!(!imported
        .report
        .imported_keys
        .contains(&LEGACY_GFX_RENDERER_KEY.to_string()));
    assert!(!imported
        .report
        .defaulted_keys
        .contains(&LEGACY_GFX_RENDERER_KEY.to_string()));
    let diff = &imported.report.explained_differences[0];
    assert_eq!(diff.key, LEGACY_GFX_RENDERER_KEY);
    assert_eq!(diff.legacy_value.as_deref(), Some("canvas2d"));
    assert!(diff.reason.contains("Canvas2D"));
    assert!(diff.reason.contains("NOT migrated"));
    assert!(diff.disposition.contains("reselect-in-native"));

    // Long value truncated safely.
    let long = "z".repeat(100);
    let truncated = import(&[(LEGACY_GFX_RENDERER_KEY, long.as_str())]);
    assert_eq!(
        truncated
            .report
            .legacy_gfx_renderer
            .as_ref()
            .unwrap()
            .chars()
            .count(),
        MAX_LEGACY_GFX_RENDERER_CHARS
    );
    assert!(truncated
        .report
        .warnings
        .iter()
        .any(|w| w.contains("truncated")));

    // Absent: no explained difference.
    let absent = import(&[]);
    assert!(absent.report.explained_differences.is_empty());
    assert_eq!(absent.preferences.legacy_gfx_renderer, None);
}

#[test]
fn unknown_fields_ignored_and_credential_fields_rejected() {
    // Unknown top-level field and unknown localStorage key are ignored & recorded.
    let base = export(&[(LEGACY_GROUPS_KEY, r#"["空分组"]"#)]);
    let mut value: Value = serde_json::from_str(&base).unwrap();
    value["someFutureField"] = json!({"x": 1});
    value["localStorage"]["some.unknown.key"] = json!("hello");
    let tampered = serde_json::to_string(&value).unwrap();
    let imported = import_from_legacy_json(&tampered).unwrap();
    assert_eq!(imported.preferences.groups, vec!["空分组"]);
    assert!(imported
        .report
        .warnings
        .iter()
        .any(|w| w.contains("someFutureField")));
    assert_eq!(
        imported.report.ignored_unknown_keys,
        vec!["some.unknown.key"]
    );

    // Credential-like fields in legacy export (localStorage map or top level) are rejected.
    for (location, key) in [
        ("localStorage", "vault.password"),
        ("localStorage", "jokershell.apiKey"),
        ("localStorage", "terminalOutput"),
        ("top", "sessionToken"),
        ("top", "credential"),
    ] {
        let mut value: Value = serde_json::from_str(&base).unwrap();
        if location == "localStorage" {
            value["localStorage"][key] = json!("topsecret");
        } else {
            value[key] = json!("topsecret");
        }
        let err = import_from_legacy_json(&serde_json::to_string(&value).unwrap()).unwrap_err();
        match err {
            PrefsError::CredentialField { field } => {
                assert!(
                    field.contains(key) || field.contains("password") || field.contains("session"),
                    "unexpected credential field path {field} for key {key}"
                );
            }
            other => panic!("expected CredentialField, got {other:?}"),
        }
    }

    // Native preferences reject credential-like and unknown fields.
    let native = NativePreferences::new().to_json_pretty().unwrap();
    let mut native_value: Value = serde_json::from_str(&native).unwrap();
    native_value["sessionStore"] = json!({"sid": 1});
    let err =
        NativePreferences::from_json(&serde_json::to_string(&native_value).unwrap()).unwrap_err();
    assert!(matches!(err, PrefsError::CredentialField { .. }));

    let mut native_value: Value = serde_json::from_str(&native).unwrap();
    native_value["somethingElse"] = json!(true);
    let err =
        NativePreferences::from_json(&serde_json::to_string(&native_value).unwrap()).unwrap_err();
    assert!(matches!(err, PrefsError::InvalidFormat(_)), "got {err:?}");

    // Export only copies whitelisted keys: credential/unknown values never appear in output.
    let map = ls(&[
        (LEGACY_GROUPS_KEY, r#"["空分组"]"#),
        ("vault.password", "hunter2-secret"),
        ("browser.session", "cookie-data"),
    ]);
    let exported = export_from_local_storage(&map).unwrap();
    assert!(!exported.contains("hunter2-secret"));
    assert!(!exported.contains("cookie-data"));
    assert!(!exported.contains("vault.password"));
    assert!(!exported.contains("browser.session"));
    assert!(exported.contains(LEGACY_GROUPS_KEY));
    let imported = import_from_legacy_json(&exported).unwrap();
    assert!(imported.report.ignored_unknown_keys.is_empty());
}

#[test]
fn malformed_input_schema_errors_and_size_limits() {
    assert!(matches!(
        import_from_legacy_json("{not json"),
        Err(PrefsError::InvalidJson(_))
    ));
    assert!(matches!(
        import_from_legacy_json("[]"),
        Err(PrefsError::InvalidFormat(_))
    ));
    assert!(matches!(
        import_from_legacy_json(r#"{"localStorage":{}}"#),
        Err(PrefsError::InvalidFormat(_))
    ));
    assert_eq!(
        import_from_legacy_json(r#"{"schemaVersion":2,"localStorage":{}}"#),
        Err(PrefsError::UnsupportedSchemaVersion(2))
    );
    assert!(matches!(
        import_from_legacy_json(
            r#"{"schemaVersion":1,"kind":"some-other-kind","localStorage":{}}"#
        ),
        Err(PrefsError::InvalidFormat(_))
    ));
    assert!(matches!(
        import_from_legacy_json(r#"{"schemaVersion":1,"localStorage":[]}"#),
        Err(PrefsError::InvalidFormat(_))
    ));
    assert!(matches!(
        import_from_legacy_json(r#"{"schemaVersion":1,"localStorage":{"jokershell.groups":5}}"#),
        Err(PrefsError::InvalidField { .. })
    ));

    let oversized = format!(
        r#"{{"schemaVersion":1,"localStorage":{{"jokershell.groups":"{}"}}}}"#,
        "a".repeat(MAX_INPUT_BYTES)
    );
    assert!(oversized.len() > MAX_INPUT_BYTES);
    assert_eq!(
        import_from_legacy_json(&oversized),
        Err(PrefsError::InputTooLarge {
            size: oversized.len(),
            limit: MAX_INPUT_BYTES
        })
    );
    assert!(matches!(
        NativePreferences::from_json(&oversized),
        Err(PrefsError::InputTooLarge { .. })
    ));

    // Export refuses oversized whitelisted values / metadata.
    let huge_map = ls(&[(LEGACY_GROUPS_KEY, &"a".repeat(MAX_INPUT_BYTES))]);
    assert!(matches!(
        export_from_local_storage(&huge_map),
        Err(PrefsError::InputTooLarge { .. })
    ));
    let meta = ExportMetadata {
        exported_at: Some("x".repeat(MAX_META_CHARS + 1)),
        source_version: None,
    };
    assert!(matches!(
        export_from_local_storage_with_metadata(&ls(&[]), &meta),
        Err(PrefsError::InvalidField { .. })
    ));

    // Optional metadata is carried through export/import.
    let meta = ExportMetadata {
        exported_at: Some("2026-12-21T00:00:00Z".to_string()),
        source_version: Some("0.0.4".to_string()),
    };
    let with_meta = export_from_local_storage_with_metadata(
        &ls(&[(LEGACY_GROUPS_KEY, r#"["空分组"]"#)]),
        &meta,
    )
    .unwrap();
    assert!(with_meta.contains("2026-12-21T00:00:00Z"));
    let imported = import_from_legacy_json(&with_meta).unwrap();
    assert_eq!(
        imported.preferences.exported_at.as_deref(),
        Some("2026-12-21T00:00:00Z")
    );
    assert_eq!(
        imported.preferences.source_version.as_deref(),
        Some("0.0.4")
    );
}

#[test]
fn native_json_stable_roundtrip_and_validation() {
    let imported = import(&[
        (LEGACY_GROUPS_KEY, r#"["空分组","生产"]"#),
        (LEGACY_GROUP_SEL_KEY, "g:生产"),
        (LEGACY_DENSITY_KEY, "compact"),
        (
            LEGACY_PANE_LAYOUT_KEY,
            r#"{"version":1,"byProfile":{"p1":{"kind":"split","direction":"horizontal","ratio":0.5,"first":{"kind":"leaf"},"second":{"kind":"leaf"}}}}"#,
        ),
        (LEGACY_SHORTCUTS_KEY, r#"{"new-terminal":"Ctrl+Alt+T"}"#),
        (LEGACY_FILE_PANEL_WIDTH_KEY, "320"),
        (LEGACY_SETTINGS_SIZE_KEY, r#"{"w":1000,"h":700}"#),
        (LEGACY_CLOSE_ACTION_KEY, "quit"),
    ]);
    let prefs = imported.preferences;

    let json = prefs.to_json_pretty().unwrap();
    assert_eq!(json, prefs.to_json_pretty().unwrap());
    assert!(json.ends_with('\n'));
    assert!(json.starts_with("{\n  \"schemaVersion\": 1,\n"));
    // serde roundtrip + stable output.
    let parsed: NativePreferences = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, prefs);
    let reparsed = NativePreferences::from_json(&json).unwrap();
    assert_eq!(reparsed, prefs);
    assert_eq!(reparsed.to_json_pretty().unwrap(), json);

    // Validate errors on mutated structs.
    let mut bad = prefs.clone();
    bad.schema_version = 2;
    assert_eq!(bad.validate(), Err(PrefsError::UnsupportedSchemaVersion(2)));
    let mut bad = prefs.clone();
    bad.file_panel_width = 100;
    assert!(matches!(
        bad.validate(),
        Err(PrefsError::InvalidField { .. })
    ));
    let mut bad = prefs.clone();
    bad.groups = vec!["  spaced  ".to_string()];
    assert!(matches!(
        bad.validate(),
        Err(PrefsError::InvalidField { .. })
    ));
    let mut bad = prefs.clone();
    bad.shortcuts
        .custom
        .insert("unknown-action".into(), "Ctrl+Alt+Q".into());
    assert!(matches!(
        bad.validate(),
        Err(PrefsError::InvalidField { .. })
    ));
    let mut bad = prefs.clone();
    bad.shortcuts
        .custom
        .insert("undo-close".into(), "ctrl+alt+u".into());
    assert!(matches!(
        bad.validate(),
        Err(PrefsError::InvalidField { .. })
    ));
    let mut bad = prefs.clone();
    bad.shortcuts
        .custom
        .insert("undo-close".into(), "Ctrl+K".into());
    assert!(matches!(
        bad.validate(),
        Err(PrefsError::InvalidField { .. })
    ));

    // Tampered native JSON is rejected by serde/from_json.
    let base: Value = serde_json::from_str(&json).unwrap();
    let mut cases: Vec<Value> = Vec::new();
    let mut v = base.clone();
    v["filePanelWidth"] = json!(999);
    cases.push(v);
    let mut v = base.clone();
    v["paneLayout"]["byProfile"]["p1"]["ratio"] = json!(0.01);
    cases.push(v);
    let mut v = base.clone();
    v["paneLayout"]["byProfile"]["p1"]["ratio"] = json!(0.99);
    cases.push(v);
    let mut v = base.clone();
    v["paneLayout"]["byProfile"]["leafWithSession"] = json!({"kind": "leaf", "sessionId": 3});
    cases.push(v);
    let mut v = base.clone();
    v["paneLayout"]["byProfile"]["deep"] = split_tree(9);
    cases.push(v);
    let mut v = base.clone();
    v["shortcuts"]["custom"]["close-tab"] = json!("Ctrl+K");
    cases.push(v);
    let mut v = base.clone();
    v["closeAction"] = json!("minimize");
    cases.push(v);
    let mut v = base.clone();
    v["schemaVersion"] = json!(3);
    cases.push(v);
    for (idx, case) in cases.iter().enumerate() {
        let text = serde_json::to_string(case).unwrap();
        assert!(
            NativePreferences::from_json(&text).is_err(),
            "case {idx} should be rejected: {text}"
        );
        assert!(serde_json::from_str::<NativePreferences>(&text).is_err());
    }

    // 8-deep native tree is accepted.
    let mut ok = base.clone();
    ok["paneLayout"]["byProfile"]["p1"] = split_tree(8);
    let ok_prefs = NativePreferences::from_json(&serde_json::to_string(&ok).unwrap()).unwrap();
    assert!(matches!(
        ok_prefs.pane_layout.by_profile.get("p1"),
        Some(PaneTemplate::Split { .. })
    ));
}

#[test]
fn native_oversized_and_malformed_json() {
    assert!(matches!(
        NativePreferences::from_json("{oops"),
        Err(PrefsError::InvalidJson(_))
    ));
    assert!(matches!(
        NativePreferences::from_json("[]"),
        Err(PrefsError::InvalidFormat(_))
    ));
    let huge = format!(
        "{{\"schemaVersion\":1,\"pad\":\"{}\"}}",
        "x".repeat(MAX_INPUT_BYTES)
    );
    assert!(matches!(
        NativePreferences::from_json(&huge),
        Err(PrefsError::InputTooLarge { .. })
    ));
}

#[test]
fn atomic_save_load_roundtrip_overwrite_and_no_temp_leftovers() {
    let dir = temp_dir("atomic");
    let path = dir.join("nested").join("prefs.json");

    let mut prefs = NativePreferences::new();
    prefs.groups = vec!["空分组".to_string(), "生产".to_string()];
    prefs.connections.density = ListDensity::Compact;
    save_native_prefs_atomic(&path, &prefs).unwrap();
    assert_eq!(load_native_prefs(&path).unwrap(), prefs);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        prefs.to_json_pretty().unwrap()
    );

    // Overwrite existing destination atomically.
    let mut updated = prefs.clone();
    updated.file_panel_width = 500;
    updated.close_action = CloseAction::Quit;
    save_native_prefs_atomic(&path, &updated).unwrap();
    assert_eq!(load_native_prefs(&path).unwrap(), updated);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        updated.to_json_pretty().unwrap()
    );

    // No temp / backup files left next to destination.
    let entries: Vec<String> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["prefs.json".to_string()]);

    // Invalid preferences never touch the existing destination.
    let before = fs::read(&path).unwrap();
    let mut invalid = updated.clone();
    invalid.file_panel_width = 1;
    assert!(matches!(
        save_native_prefs_atomic(&path, &invalid),
        Err(PrefsError::InvalidField { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), before);

    // Missing file -> Io error.
    assert!(matches!(
        load_native_prefs(&dir.join("missing.json")),
        Err(PrefsError::Io { .. })
    ));

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn migrate_file_fresh_then_idempotent_repeat() {
    let dir = temp_dir("migrate");
    let source = dir.join("legacy-export.json");
    let dest = dir.join("native-prefs.json");
    let legacy = export(&[
        (LEGACY_GROUPS_KEY, r#"["空分组","生产"]"#),
        (LEGACY_GROUP_SEL_KEY, "g:生产"),
        (LEGACY_DENSITY_KEY, "compact"),
        (LEGACY_FILE_PANEL_WIDTH_KEY, "360"),
        (LEGACY_CLOSE_ACTION_KEY, "tray"),
        (LEGACY_GFX_RENDERER_KEY, "canvas2d"),
    ]);
    fs::write(&source, &legacy).unwrap();

    let report = migrate_file(&source, &dest).unwrap();
    assert!(!report.destination_existed);
    assert!(!report.merged_with_existing);
    assert!(report.changed);
    assert!(report.wrote_destination);
    assert!(report.merge.is_none());
    assert!(report
        .import
        .imported_keys
        .contains(&LEGACY_GROUPS_KEY.to_string()));
    assert_eq!(
        report.import.legacy_gfx_renderer.as_deref(),
        Some("canvas2d")
    );
    assert_eq!(report.import.explained_differences.len(), 1);
    assert!(report.import.defaulted_keys.is_empty());
    assert!(dest.exists());
    let stored = load_native_prefs(&dest).unwrap();
    assert_eq!(stored, report.preferences);
    assert_eq!(stored.groups, vec!["空分组", "生产"]);
    assert_eq!(stored.file_panel_width, 360);
    let dest_bytes = fs::read(&dest).unwrap();

    // Repeat migration: no-op, file untouched, destination existence reported.
    let again = migrate_file(&source, &dest).unwrap();
    assert!(again.destination_existed);
    assert!(again.merged_with_existing);
    assert!(!again.changed);
    assert!(!again.wrote_destination);
    let merge_report = again.merge.as_ref().unwrap();
    assert!(merge_report.same_source_noop);
    assert!(!merge_report.changed);
    assert_eq!(fs::read(&dest).unwrap(), dest_bytes);
    assert_eq!(again.preferences, stored);

    // Same localStorage snapshot with different export timestamp still idempotent.
    let meta = ExportMetadata {
        exported_at: Some("2026-12-21T10:00:00Z".to_string()),
        source_version: Some("0.0.4".to_string()),
    };
    let same_snapshot = export_from_local_storage_with_metadata(
        &ls(&[
            (LEGACY_GROUPS_KEY, r#"["空分组","生产"]"#),
            (LEGACY_GROUP_SEL_KEY, "g:生产"),
            (LEGACY_DENSITY_KEY, "compact"),
            (LEGACY_FILE_PANEL_WIDTH_KEY, "360"),
            (LEGACY_CLOSE_ACTION_KEY, "tray"),
            (LEGACY_GFX_RENDERER_KEY, "canvas2d"),
        ]),
        &meta,
    )
    .unwrap();
    fs::write(&source, same_snapshot).unwrap();
    let third = migrate_file(&source, &dest).unwrap();
    assert!(!third.changed);
    assert!(!third.wrote_destination);
    assert!(third.merge.as_ref().unwrap().same_source_noop);
    assert_eq!(fs::read(&dest).unwrap(), dest_bytes);

    // Report serializes with camelCase fields.
    let report_json = serde_json::to_value(&report).unwrap();
    assert_eq!(report_json["destinationExisted"], json!(false));
    assert!(report_json["import"]["importedKeys"].is_array());
    assert_eq!(
        report_json["import"]["legacyGfxRenderer"],
        json!("canvas2d")
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn merge_preserves_user_edits_and_only_fills_missing_entries() {
    let dir = temp_dir("merge");
    let source1 = dir.join("legacy1.json");
    let source2 = dir.join("legacy2.json");
    let dest = dir.join("native.json");

    fs::write(
        &source1,
        export(&[
            (LEGACY_GROUPS_KEY, r#"["空分组","旧组"]"#),
            (LEGACY_GROUP_SEL_KEY, "g:旧组"),
            (LEGACY_DENSITY_KEY, "comfortable"),
            (LEGACY_FILE_PANEL_WIDTH_KEY, "300"),
            (LEGACY_CLOSE_ACTION_KEY, "ask"),
            (
                LEGACY_PANE_LAYOUT_KEY,
                r#"{"version":1,"byProfile":{"p_existing":{"kind":"split","direction":"horizontal","ratio":0.5,"first":{"kind":"leaf"},"second":{"kind":"leaf"}}}}"#,
            ),
            (LEGACY_SHORTCUTS_KEY, r#"{"new-terminal":"Ctrl+Alt+T"}"#),
        ]),
    )
    .unwrap();
    migrate_file(&source1, &dest).unwrap();

    // Simulate subsequent user edits in the native preference file.
    let mut user_prefs = load_native_prefs(&dest).unwrap();
    user_prefs.connections.density = ListDensity::Compact;
    user_prefs.file_panel_width = 500;
    user_prefs.groups.push("本地新增".to_string());
    user_prefs.connections.group_sel = GroupSelection::Custom("本地新增".to_string());
    user_prefs.pane_layout.by_profile.insert(
        "p_existing".to_string(),
        PaneTemplate::Split {
            direction: PaneDirection::Vertical,
            ratio: 0.7,
            first: Box::new(PaneTemplate::Leaf),
            second: Box::new(PaneTemplate::Leaf),
        },
    );
    user_prefs
        .shortcuts
        .custom
        .insert("new-terminal".to_string(), "Ctrl+Alt+N".to_string());
    save_native_prefs_atomic(&dest, &user_prefs).unwrap();
    let user_bytes = fs::read(&dest).unwrap();

    // Re-importing the same legacy source never overwrites later user edits.
    let repeat = migrate_file(&source1, &dest).unwrap();
    assert!(repeat.destination_existed);
    assert!(!repeat.changed);
    assert!(!repeat.wrote_destination);
    assert!(repeat.merge.as_ref().unwrap().same_source_noop);
    assert_eq!(fs::read(&dest).unwrap(), user_bytes);

    // A different legacy source may add missing entries but never overwrites user edits/scalars.
    fs::write(
        &source2,
        export(&[
            (LEGACY_GROUPS_KEY, r#"["旧组","本地新增","新组"]"#),
            (LEGACY_GROUP_SEL_KEY, "g:旧组"),
            (LEGACY_DENSITY_KEY, "comfortable"),
            (LEGACY_FILE_PANEL_WIDTH_KEY, "333"),
            (LEGACY_CLOSE_ACTION_KEY, "quit"),
            (
                LEGACY_PANE_LAYOUT_KEY,
                r#"{"version":1,"byProfile":{"p_existing":{"kind":"leaf"},"p_new":{"kind":"leaf"}}}"#,
            ),
            (
                LEGACY_SHORTCUTS_KEY,
                r#"{"new-terminal":"Ctrl+Alt+W","undo-close":"Ctrl+Alt+Z"}"#,
            ),
        ]),
    )
    .unwrap();
    let merged_report = migrate_file(&source2, &dest).unwrap();
    assert!(merged_report.destination_existed);
    assert!(merged_report.changed);
    assert!(merged_report.wrote_destination);
    let mr = merged_report.merge.as_ref().unwrap();
    assert!(!mr.same_source_noop);
    assert!(mr.changed);
    assert_eq!(mr.added_groups, vec!["新组"]);
    assert_eq!(mr.added_pane_layouts, vec!["p_new"]);
    assert_eq!(mr.added_shortcuts, vec!["undo-close"]);
    assert!(mr
        .preserved_fields
        .contains(&"connections.groupSel".to_string()));
    assert!(mr
        .preserved_fields
        .contains(&"connections.density".to_string()));
    assert!(mr.preserved_fields.contains(&"filePanelWidth".to_string()));
    assert!(mr.preserved_fields.contains(&"closeAction".to_string()));
    assert!(mr
        .preserved_fields
        .contains(&"paneLayout.byProfile.p_existing".to_string()));
    assert!(mr
        .preserved_fields
        .contains(&"shortcuts.custom.new-terminal".to_string()));

    let merged = load_native_prefs(&dest).unwrap();
    assert_eq!(merged, merged_report.preferences);
    assert_eq!(merged.connections.density, ListDensity::Compact);
    assert_eq!(merged.file_panel_width, 500);
    assert_eq!(merged.close_action, CloseAction::Ask);
    assert_eq!(
        merged.connections.group_sel,
        GroupSelection::Custom("本地新增".to_string())
    );
    assert_eq!(merged.groups, vec!["空分组", "旧组", "本地新增", "新组"]);
    assert_eq!(
        merged
            .shortcuts
            .custom
            .get("new-terminal")
            .map(String::as_str),
        Some("Ctrl+Alt+N")
    );
    assert_eq!(
        merged
            .shortcuts
            .custom
            .get("undo-close")
            .map(String::as_str),
        Some("Ctrl+Alt+Z")
    );
    match merged.pane_layout.by_profile.get("p_existing") {
        Some(PaneTemplate::Split {
            direction, ratio, ..
        }) => {
            assert_eq!(*direction, PaneDirection::Vertical);
            assert!((*ratio - 0.7).abs() < f64::EPSILON);
        }
        other => panic!("user pane layout overwritten: {other:?}"),
    }
    assert_eq!(
        merged.pane_layout.by_profile.get("p_new"),
        Some(&PaneTemplate::Leaf)
    );

    // Repeated migration of source2 is now a no-op (no duplicated groups/entries).
    let bytes_after_merge = fs::read(&dest).unwrap();
    let third = migrate_file(&source2, &dest).unwrap();
    assert!(!third.changed);
    assert!(!third.wrote_destination);
    assert_eq!(fs::read(&dest).unwrap(), bytes_after_merge);

    // Direct merge: same source fingerprint is always a no-op.
    let mut same_source_incoming = import(&[(LEGACY_GROUPS_KEY, r#"["空分组"]"#)]).preferences;
    same_source_incoming.migration = user_prefs.migration.clone();
    let (merged_direct, direct_report) = merge(&user_prefs, &same_source_incoming);
    assert!(direct_report.same_source_noop);
    assert!(!direct_report.changed);
    assert_eq!(merged_direct, user_prefs);

    // Different fingerprint keeps every existing scalar and collection entry.
    let different = import(&[
        (LEGACY_GROUPS_KEY, r#"["空分组","新增组"]"#),
        (LEGACY_DENSITY_KEY, "comfortable"),
        (LEGACY_FILE_PANEL_WIDTH_KEY, "222"),
    ])
    .preferences;
    let (merged_diff, diff_report) = merge(&user_prefs, &different);
    assert!(!diff_report.same_source_noop);
    assert!(diff_report.changed);
    assert_eq!(diff_report.added_groups, vec!["新增组"]);
    assert_eq!(merged_diff.connections.density, ListDensity::Compact);
    assert_eq!(merged_diff.file_panel_width, 500);
    assert_eq!(
        merged_diff.connections.group_sel,
        user_prefs.connections.group_sel
    );
    assert_eq!(
        merged_diff
            .shortcuts
            .custom
            .get("new-terminal")
            .map(String::as_str),
        Some("Ctrl+Alt+N")
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn migrate_file_failures_preserve_source_and_destination() {
    let dir = temp_dir("failures");
    let source = dir.join("legacy.json");
    let dest = dir.join("native.json");
    let valid_legacy = export(&[(LEGACY_GROUPS_KEY, r#"["空分组"]"#)]);
    fs::write(&source, &valid_legacy).unwrap();

    // Corrupt destination -> error, destination bytes untouched, no overwrite.
    fs::write(&dest, b"{broken native json").unwrap();
    let err = migrate_file(&source, &dest).unwrap_err();
    assert!(matches!(
        err,
        PrefsError::InvalidJson(_) | PrefsError::InvalidFormat(_)
    ));
    assert_eq!(fs::read(&dest).unwrap(), b"{broken native json");

    // Source corrupt -> error, existing destination untouched.
    let good_prefs = NativePreferences::new();
    save_native_prefs_atomic(&dest, &good_prefs).unwrap();
    let good_bytes = fs::read(&dest).unwrap();
    fs::write(&source, b"{broken legacy json").unwrap();
    assert!(matches!(
        migrate_file(&source, &dest),
        Err(PrefsError::InvalidJson(_))
    ));
    assert_eq!(fs::read(&dest).unwrap(), good_bytes);

    // Source corrupt, destination absent -> destination never created.
    fs::remove_file(&dest).unwrap();
    assert!(migrate_file(&source, &dest).is_err());
    assert!(!dest.exists());

    // Missing source -> Io error; destination untouched/absent.
    assert!(matches!(
        migrate_file(&dir.join("nope.json"), &dest),
        Err(PrefsError::Io { .. })
    ));
    assert!(!dest.exists());

    // No leftover temp/backup files after failures.
    let entries: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(entries
        .iter()
        .all(|n| !n.contains(".tmp-") && !n.contains(".bak-")));

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn migrate_file_with_options_applies_workspace_and_groups() {
    let dir = temp_dir("options");
    let source = dir.join("legacy.json");
    let dest = dir.join("native.json");
    fs::write(
        &source,
        export(&[
            (LEGACY_GROUPS_KEY, r#"["空分组"]"#),
            (LEGACY_GROUP_SEL_KEY, "g:关联组"),
            (LEGACY_SETTINGS_SIZE_KEY, r#"{"w":2000,"h":1500}"#),
            (LEGACY_SHORTCUTS_KEY, r#"{"new-terminal":"Ctrl+Alt+T"}"#),
        ]),
    )
    .unwrap();
    let options = ImportOptions {
        platform: Platform::MacOs,
        associated_groups: vec!["关联组".to_string()],
        workspace_size: Some((1280.0, 720.0)),
    };
    let report = migrate_file_with_options(&source, &dest, &options).unwrap();
    assert!(report.wrote_destination);
    assert_eq!(report.preferences.groups, vec!["空分组", "关联组"]);
    assert_eq!(
        report.preferences.connections.group_sel,
        GroupSelection::Custom("关联组".to_string())
    );
    assert_eq!(
        report.preferences.settings_dialog_size,
        DialogSize {
            w: 1256.0,
            h: 696.0
        }
    );
    assert!(report
        .preferences
        .platform_shortcuts(Platform::MacOs)
        .iter()
        .any(|s| s.native_combo == "Cmd+Alt+T"));
    assert_eq!(load_native_prefs(&dest).unwrap(), report.preferences);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn protected_read_api_keeps_corrupt_and_future_files_read_only() {
    let dir = temp_dir("protected-read");
    let path = dir.join("native-preferences.json");

    // Missing file is classified as Missing, not an automatic default overwrite.
    assert_eq!(inspect_native_prefs(&path), NativePrefsRead::Missing);
    let missing_guard = NativePrefsGuard::open(&path);
    assert!(!missing_guard.is_protected() && missing_guard.can_save());
    assert!(missing_guard.prefs().is_none());
    let initial = NativePreferences {
        groups: vec!["初始组".to_string()],
        ..NativePreferences::default()
    };
    missing_guard.save(&initial).unwrap();
    assert_eq!(load_native_prefs(&path).unwrap(), initial);

    // Valid file loads and exposes loaded preferences.
    let loaded = inspect_native_prefs(&path);
    assert_eq!(loaded, NativePrefsRead::Loaded(initial.clone()));
    assert_eq!(loaded.loaded(), Some(&initial));

    let mut future_bytes = initial.to_json_pretty().unwrap().into_bytes();
    let future_text = String::from_utf8(future_bytes.clone()).unwrap();
    let future_text = future_text.replacen("\"schemaVersion\": 1", "\"schemaVersion\": 9", 1);
    future_bytes = future_text.into_bytes();
    fs::write(&path, &future_bytes).unwrap();

    // Newer schema: protected, no preferences materialized, original bytes untouched.
    let future = inspect_native_prefs(&path);
    assert!(future.is_protected());
    assert!(future.loaded().is_none());
    assert!(matches!(
        future.protection_reason(),
        Some(PrefsError::UnsupportedSchemaVersion(9))
    ));
    let guard = NativePrefsGuard::open(&path);
    assert!(guard.is_protected() && !guard.can_save());
    let defaults = NativePreferences {
        groups: vec!["不应覆盖".to_string()],
        ..NativePreferences::default()
    };
    let err = guard.save(&defaults).unwrap_err();
    assert!(matches!(err, PrefsError::WriteProtected { .. }));
    assert_eq!(fs::read(&path).unwrap(), future_bytes);

    // Corrupt JSON: also protected; saving defaults is refused byte-for-byte.
    let corrupt_bytes = r#"{"schemaVersion":1,"groups":["截断"#.as_bytes().to_vec();
    fs::write(&path, &corrupt_bytes).unwrap();
    let corrupt = inspect_native_prefs(&path);
    assert!(corrupt.is_protected());
    assert!(matches!(
        corrupt.protection_reason(),
        Some(PrefsError::InvalidJson(_))
    ));
    let guard = NativePrefsGuard::open(&path);
    assert!(guard.save(&NativePreferences::new()).is_err());
    assert_eq!(fs::read(&path).unwrap(), corrupt_bytes);

    // Invalid UTF-8 and non-object JSON are protected as well.
    for bytes in [vec![0xff, 0xfe, 0x00], b"[]".to_vec()] {
        fs::write(&path, &bytes).unwrap();
        let state = inspect_native_prefs(&path);
        assert!(state.is_protected());
        assert!(matches!(
            state.protection_reason(),
            Some(PrefsError::InvalidFormat(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    // Explicit user reset is the only path that replaces the protected file.
    let reset = NativePreferences::new();
    guard.reset_explicitly(&reset).unwrap();
    assert_eq!(load_native_prefs(&path).unwrap(), reset);
    let entries: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(entries
        .iter()
        .all(|n| !n.contains(".tmp-") && !n.contains(".bak-")));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn save_never_replaces_non_regular_or_existing_bytes_on_failure() {
    let dir = temp_dir("save-protect");
    let path = dir.join("native-preferences.json");

    let mut original = NativePreferences::new();
    original.groups = vec!["原有组".to_string()];
    save_native_prefs_atomic(&path, &original).unwrap();
    let bytes = fs::read(&path).unwrap();

    // Invalid in-memory preferences fail validation before any write.
    let mut invalid = original.clone();
    invalid.file_panel_width = 10;
    assert!(matches!(
        save_native_prefs_atomic(&path, &invalid),
        Err(PrefsError::InvalidField { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), bytes);

    // Destination that is a directory is refused and not renamed/replaced.
    let dir_dest = dir.join("is-a-directory");
    fs::create_dir_all(&dir_dest).unwrap();
    fs::write(dir_dest.join("keep.txt"), b"keep").unwrap();
    let err = save_native_prefs_atomic(&dir_dest, &original).unwrap_err();
    assert!(matches!(err, PrefsError::InvalidField { .. }));
    assert_eq!(fs::read(dir_dest.join("keep.txt")).unwrap(), b"keep");

    // Guarded save still writes atomically on a normal overwrite and keeps no temp files.
    let guard = NativePrefsGuard::open(&path);
    let mut updated = original.clone();
    updated.groups.push("新增组".to_string());
    guard.save(&updated).unwrap();
    assert_eq!(load_native_prefs(&path).unwrap(), updated);
    let leftovers: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp-") || n.contains(".bak-"))
        .collect();
    assert!(leftovers.is_empty(), "leftovers: {:?}", leftovers);
    fs::remove_dir_all(&dir).unwrap();
}

fn five_field_legacy_export(
    group_sel: &str,
    density: &str,
    width: &str,
    size: &str,
    close_action: &str,
    groups: &str,
) -> String {
    export(&[
        (LEGACY_GROUPS_KEY, groups),
        (LEGACY_GROUP_SEL_KEY, group_sel),
        (LEGACY_DENSITY_KEY, density),
        (LEGACY_FILE_PANEL_WIDTH_KEY, width),
        (LEGACY_SETTINGS_SIZE_KEY, size),
        (LEGACY_CLOSE_ACTION_KEY, close_action),
    ])
}

const FIVE_SCALAR_KEYS: [&str; 5] = [
    "connections.groupSel",
    "connections.density",
    "filePanelWidth",
    "settingsDialogSize",
    "closeAction",
];

#[test]
fn default_v1_target_import_applies_all_five_scalar_fields() {
    let dir = temp_dir("default-then-import-five");
    let dest = dir.join("native-preferences.json");
    let source = dir.join("legacy-five.json");

    // Simulate first run with no native prefs: app shuts down and writes a
    // valid v1 file containing only auto-generated defaults.
    save_native_prefs_atomic(&dest, &NativePreferences::new()).unwrap();
    let baseline_bytes = fs::read(&dest).unwrap();
    let baseline_text = String::from_utf8(baseline_bytes.clone()).unwrap();
    assert!(baseline_text.contains("\"schemaVersion\": 1"));
    assert!(!baseline_text.contains("scalarProvenance"));
    let baseline = load_native_prefs(&dest).unwrap();
    assert_eq!(baseline, NativePreferences::new());
    for field in ScalarField::ALL {
        assert!(!baseline.is_scalar_explicit(field), "field={field:?}");
    }

    fs::write(
        &source,
        five_field_legacy_export(
            "g:Team",
            "compact",
            "417",
            r#"{"w":842,"h":583}"#,
            "quit",
            r#"["Team","Empty"]"#,
        ),
    )
    .unwrap();

    let report = migrate_file(&source, &dest).unwrap();
    assert!(report.destination_existed);
    assert!(report.merged_with_existing);
    assert!(report.changed);
    assert!(report.wrote_destination);
    let merge = report.merge.as_ref().unwrap();
    assert!(!merge.same_source_noop);
    for key in FIVE_SCALAR_KEYS {
        assert!(
            merge.adopted_fields.contains(&key.to_string()),
            "expected {key} adopted, report={merge:?}"
        );
        assert!(
            !merge.preserved_fields.contains(&key.to_string()),
            "auto default {key} must not be reported as preserved, report={merge:?}"
        );
    }

    let merged = &report.preferences;
    assert_eq!(
        merged.connections.group_sel,
        GroupSelection::Custom("Team".to_string())
    );
    assert_eq!(merged.connections.density, ListDensity::Compact);
    assert_eq!(merged.file_panel_width, 417);
    assert_eq!(
        merged.settings_dialog_size,
        DialogSize { w: 842.0, h: 583.0 }
    );
    assert_eq!(merged.close_action, CloseAction::Quit);
    assert_eq!(merged.groups, vec!["Team", "Empty"]);
    for field in ScalarField::ALL {
        assert!(merged.scalar_provenance_explicit(field), "field={field:?}");
    }

    let stored = load_native_prefs(&dest).unwrap();
    assert_eq!(&stored, merged);
    assert_ne!(fs::read(&dest).unwrap(), baseline_bytes);
    let stored_text = fs::read_to_string(&dest).unwrap();
    assert!(stored_text.contains("\"schemaVersion\": 1"));
    assert!(stored_text.contains("\"scalarProvenance\""));
    for key in FIVE_SCALAR_KEYS {
        assert!(stored_text.contains(key), "missing provenance key {key}");
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn same_source_repeat_import_after_user_edits_is_idempotent() {
    let dir = temp_dir("same-source-after-edit");
    let dest = dir.join("native-preferences.json");
    let source = dir.join("legacy-five.json");
    save_native_prefs_atomic(&dest, &NativePreferences::new()).unwrap();
    fs::write(
        &source,
        five_field_legacy_export(
            "g:Team",
            "compact",
            "417",
            r#"{"w":842,"h":583}"#,
            "quit",
            r#"["Team","Empty"]"#,
        ),
    )
    .unwrap();
    let first = migrate_file(&source, &dest).unwrap();
    assert!(first.changed);
    let fingerprint = first.import.source_fingerprint.clone();
    assert_eq!(
        first
            .preferences
            .migration
            .as_ref()
            .unwrap()
            .source_fingerprint,
        fingerprint
    );

    // User edits several scalar choices after the first import, including
    // explicit changes back to default values + persisted provenance.
    let mut edited = load_native_prefs(&dest).unwrap();
    edited.connections.group_sel = GroupSelection::All;
    edited.connections.density = ListDensity::Comfortable;
    edited.file_panel_width = 512;
    edited.settings_dialog_size = DialogSize { w: 900.0, h: 640.0 };
    edited.close_action = CloseAction::Ask;
    edited.mark_scalar_explicit(ScalarField::CloseAction);
    edited.groups.push("用户新增".to_string());
    save_native_prefs_atomic(&dest, &edited).unwrap();
    let edited_bytes = fs::read(&dest).unwrap();

    let repeat = migrate_file(&source, &dest).unwrap();
    assert!(repeat.destination_existed);
    assert!(repeat.merged_with_existing);
    let merge = repeat.merge.as_ref().unwrap();
    assert!(merge.same_source_noop);
    assert!(!merge.changed);
    assert!(merge.adopted_fields.is_empty());
    assert!(merge.preserved_fields.is_empty());
    assert!(!repeat.changed);
    assert!(!repeat.wrote_destination);
    assert_eq!(fs::read(&dest).unwrap(), edited_bytes);
    assert_eq!(repeat.preferences, edited);
    assert_eq!(load_native_prefs(&dest).unwrap(), edited);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn different_source_preserves_imported_and_user_explicit_scalars() {
    let dir = temp_dir("different-source-conflicts");
    let dest = dir.join("native-preferences.json");
    let source_a = dir.join("legacy-a.json");
    let source_b = dir.join("legacy-b.json");
    save_native_prefs_atomic(&dest, &NativePreferences::new()).unwrap();
    fs::write(
        &source_a,
        five_field_legacy_export(
            "g:Team",
            "compact",
            "417",
            r#"{"w":842,"h":583}"#,
            "quit",
            r#"["Team"]"#,
        ),
    )
    .unwrap();
    let from_a = migrate_file(&source_a, &dest).unwrap();
    assert!(from_a.changed);
    let after_a = from_a.preferences.clone();

    // Different legacy source with different values in all five scalar fields.
    fs::write(
        &source_b,
        five_field_legacy_export(
            "g:Beta",
            "comfortable",
            "333",
            r#"{"w":900,"h":640}"#,
            "tray",
            r#"["Team","Beta"]"#,
        ),
    )
    .unwrap();
    let from_b = migrate_file(&source_b, &dest).unwrap();
    let merge_b = from_b.merge.as_ref().unwrap();
    assert!(!merge_b.same_source_noop);
    // Imported values are recorded as explicit provenance and protected from a
    // different source; conflicts are deterministic (existing wins) and listed.
    for key in FIVE_SCALAR_KEYS {
        assert!(
            merge_b.preserved_fields.contains(&key.to_string()),
            "expected {key} preserved, report={merge_b:?}"
        );
        assert!(!merge_b.adopted_fields.contains(&key.to_string()));
    }
    assert_eq!(
        from_b.preferences.connections.group_sel,
        after_a.connections.group_sel
    );
    assert_eq!(
        from_b.preferences.connections.density,
        after_a.connections.density
    );
    assert_eq!(
        from_b.preferences.file_panel_width,
        after_a.file_panel_width
    );
    assert_eq!(
        from_b.preferences.settings_dialog_size,
        after_a.settings_dialog_size
    );
    assert_eq!(from_b.preferences.close_action, after_a.close_action);
    // Non-scalar union still adds a new group.
    assert!(from_b.preferences.groups.contains(&"Beta".to_string()));
    assert_eq!(load_native_prefs(&dest).unwrap(), from_b.preferences);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn explicit_default_values_and_caller_merge_options_are_protected() {
    let dir = temp_dir("explicit-default-protection");
    let dest = dir.join("native-preferences.json");
    let source = dir.join("legacy-c.json");

    // User explicitly chose default values (density=comfortable, closeAction=ask)
    // and persisted provenance before importing a different source.
    let mut existing = NativePreferences::new();
    existing.mark_scalar_explicit(ScalarField::Density);
    existing.mark_scalar_explicit(ScalarField::CloseAction);
    assert_eq!(
        existing.scalar_provenance.as_ref().unwrap().explicit_fields,
        vec!["connections.density", "closeAction"]
    );
    save_native_prefs_atomic(&dest, &existing).unwrap();

    fs::write(
        &source,
        five_field_legacy_export(
            "g:Team",
            "compact",
            "360",
            r#"{"w":880,"h":600}"#,
            "quit",
            r#"["Team"]"#,
        ),
    )
    .unwrap();
    let report = migrate_file(&source, &dest).unwrap();
    let merge = report.merge.as_ref().unwrap();
    // Explicit defaults are preserved and reported; untouched auto defaults are adopted.
    assert!(merge
        .preserved_fields
        .contains(&"connections.density".to_string()));
    assert!(merge.preserved_fields.contains(&"closeAction".to_string()));
    assert!(merge
        .adopted_fields
        .contains(&"connections.groupSel".to_string()));
    assert!(merge.adopted_fields.contains(&"filePanelWidth".to_string()));
    assert!(merge
        .adopted_fields
        .contains(&"settingsDialogSize".to_string()));
    assert_eq!(
        report.preferences.connections.density,
        ListDensity::Comfortable
    );
    assert_eq!(report.preferences.close_action, CloseAction::Ask);
    assert_eq!(
        report.preferences.connections.group_sel,
        GroupSelection::Custom("Team".to_string())
    );
    assert_eq!(report.preferences.file_panel_width, 360);
    assert_eq!(
        report.preferences.settings_dialog_size,
        DialogSize { w: 880.0, h: 600.0 }
    );

    // Caller-declared explicit fields work for in-memory edits before the file
    // carries provenance, and the merged metadata records them for later saves.
    let incoming = import(&[
        (LEGACY_GROUPS_KEY, r#"["Team"]"#),
        (LEGACY_GROUP_SEL_KEY, "g:Team"),
        (LEGACY_DENSITY_KEY, "compact"),
        (LEGACY_FILE_PANEL_WIDTH_KEY, "444"),
        (LEGACY_SETTINGS_SIZE_KEY, r#"{"w":880,"h":600}"#),
        (LEGACY_CLOSE_ACTION_KEY, "quit"),
    ])
    .preferences;
    let options =
        MergeOptions::with_explicit_fields([ScalarField::Density, ScalarField::FilePanelWidth]);
    let (merged, merge_report) = merge_with_options(&NativePreferences::new(), &incoming, &options);
    assert!(merge_report
        .preserved_fields
        .contains(&"connections.density".to_string()));
    assert!(merge_report
        .preserved_fields
        .contains(&"filePanelWidth".to_string()));
    assert_eq!(merged.connections.density, ListDensity::Comfortable);
    assert_eq!(merged.file_panel_width, 272);
    assert_eq!(
        merged.connections.group_sel,
        GroupSelection::Custom("Team".to_string())
    );
    assert_eq!(
        merged.settings_dialog_size,
        DialogSize { w: 880.0, h: 600.0 }
    );
    assert_eq!(merged.close_action, CloseAction::Quit);
    assert!(merged.scalar_provenance_explicit(ScalarField::Density));
    assert!(merged.scalar_provenance_explicit(ScalarField::FilePanelWidth));
    assert!(merged.scalar_provenance_explicit(ScalarField::GroupSel));
    assert!(merged.scalar_provenance_explicit(ScalarField::SettingsDialogSize));
    assert!(merged.scalar_provenance_explicit(ScalarField::CloseAction));

    // A later merge without options still protects the caller-declared fields.
    let later_incoming = import(&[
        (LEGACY_GROUPS_KEY, r#"["Team","Other"]"#),
        (LEGACY_GROUP_SEL_KEY, "g:Other"),
        (LEGACY_DENSITY_KEY, "compact"),
        (LEGACY_FILE_PANEL_WIDTH_KEY, "230"),
        (LEGACY_SETTINGS_SIZE_KEY, r#"{"w":900,"h":640}"#),
        (LEGACY_CLOSE_ACTION_KEY, "tray"),
    ])
    .preferences;
    let (later, later_report) =
        merge_with_options(&merged, &later_incoming, &MergeOptions::default());
    for key in FIVE_SCALAR_KEYS {
        assert!(
            later_report.preserved_fields.contains(&key.to_string()),
            "expected {key} protected, report={later_report:?}"
        );
    }
    assert_eq!(later.file_panel_width, 272);
    assert_eq!(later.connections.density, ListDensity::Comfortable);
    assert_eq!(
        later.connections.group_sel,
        GroupSelection::Custom("Team".to_string())
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn imported_default_close_action_is_protected_from_later_sources() {
    let dir = temp_dir("imported-default-provenance");
    let dest = dir.join("native-preferences.json");
    let source1 = dir.join("legacy-default-ask.json");
    let source2 = dir.join("legacy-quit.json");
    fs::write(
        &source1,
        export(&[
            (LEGACY_GROUPS_KEY, r#"["Team"]"#),
            (LEGACY_CLOSE_ACTION_KEY, "ask"),
        ]),
    )
    .unwrap();
    // Destination starts fresh: imported default-valued closeAction is recorded
    // with explicit provenance in the written v1 file.
    let first = migrate_file(&source1, &dest).unwrap();
    assert_eq!(first.preferences.close_action, CloseAction::Ask);
    assert!(first
        .preferences
        .scalar_provenance_explicit(ScalarField::CloseAction));
    assert_eq!(load_native_prefs(&dest).unwrap(), first.preferences);

    fs::write(
        &source2,
        export(&[
            (LEGACY_GROUPS_KEY, r#"["Team","Other"]"#),
            (LEGACY_CLOSE_ACTION_KEY, "quit"),
            (LEGACY_DENSITY_KEY, "compact"),
            (LEGACY_FILE_PANEL_WIDTH_KEY, "411"),
            (LEGACY_SETTINGS_SIZE_KEY, r#"{"w":900,"h":640}"#),
        ]),
    )
    .unwrap();
    let second = migrate_file(&source2, &dest).unwrap();
    let merge = second.merge.as_ref().unwrap();
    assert!(merge.preserved_fields.contains(&"closeAction".to_string()));
    // Auto-default fields not present in source1 are still filled from source2.
    assert!(merge
        .adopted_fields
        .contains(&"connections.density".to_string()));
    assert!(merge.adopted_fields.contains(&"filePanelWidth".to_string()));
    assert!(merge
        .adopted_fields
        .contains(&"settingsDialogSize".to_string()));
    assert_eq!(second.preferences.close_action, CloseAction::Ask);
    assert_eq!(second.preferences.connections.density, ListDensity::Compact);
    assert_eq!(second.preferences.file_panel_width, 411);
    assert_eq!(
        second.preferences.settings_dialog_size,
        DialogSize { w: 900.0, h: 640.0 }
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn protected_corrupt_and_future_destinations_stay_byte_identical_during_import() {
    let dir = temp_dir("import-protected-dest");
    let dest = dir.join("native-preferences.json");
    let source = dir.join("legacy.json");
    fs::write(
        &source,
        five_field_legacy_export(
            "g:Team",
            "compact",
            "417",
            r#"{"w":842,"h":583}"#,
            "quit",
            r#"["Team"]"#,
        ),
    )
    .unwrap();

    // Corrupt destination: import errors and leaves bytes untouched.
    let corrupt = b"{\"schemaVersion\":1,\"groups\":[\"unfinished".to_vec();
    fs::write(&dest, &corrupt).unwrap();
    let err = migrate_file(&source, &dest).unwrap_err();
    assert!(matches!(
        err,
        PrefsError::InvalidJson(_) | PrefsError::InvalidFormat(_)
    ));
    assert_eq!(fs::read(&dest).unwrap(), corrupt);
    let guard = NativePrefsGuard::open(&dest);
    assert!(guard.is_protected());
    assert!(guard.save(&NativePreferences::new()).is_err());
    assert_eq!(fs::read(&dest).unwrap(), corrupt);

    // Future schemaVersion destination: classified UnsupportedSchemaVersion,
    // import refused, bytes unchanged, guard still read-only.
    let mut future = NativePreferences::new().to_json_pretty().unwrap();
    future = future.replacen("\"schemaVersion\": 1", "\"schemaVersion\": 9", 1);
    let future_bytes = future.into_bytes();
    fs::write(&dest, &future_bytes).unwrap();
    let err = migrate_file(&source, &dest).unwrap_err();
    assert_eq!(err, PrefsError::UnsupportedSchemaVersion(9));
    assert_eq!(fs::read(&dest).unwrap(), future_bytes);
    let guard = NativePrefsGuard::open(&dest);
    assert!(guard.is_protected());
    assert!(matches!(
        guard.protection_reason(),
        Some(PrefsError::UnsupportedSchemaVersion(9))
    ));
    assert!(guard.save(&NativePreferences::new()).is_err());
    assert_eq!(fs::read(&dest).unwrap(), future_bytes);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn scalar_provenance_metadata_is_v1_compatible_and_validated() {
    // Old v1 files without provenance still parse with None.
    let plain = NativePreferences::new().to_json_pretty().unwrap();
    assert!(!plain.contains("scalarProvenance"));
    let parsed = NativePreferences::from_json(&plain).unwrap();
    assert_eq!(parsed, NativePreferences::new());
    assert!(parsed.scalar_provenance.is_none());

    // Marked provenance round-trips stably and keeps schemaVersion 1.
    let mut marked = NativePreferences::new();
    marked.mark_scalar_explicit(ScalarField::CloseAction);
    marked.mark_scalar_explicit(ScalarField::GroupSel);
    marked.mark_scalar_explicit(ScalarField::CloseAction);
    assert_eq!(
        marked.scalar_provenance.as_ref().unwrap().explicit_fields,
        vec!["connections.groupSel", "closeAction"]
    );
    let text = marked.to_json_pretty().unwrap();
    assert!(text.contains("\"schemaVersion\": 1"));
    assert!(text.contains("\"scalarProvenance\""));
    assert_eq!(NativePreferences::from_json(&text).unwrap(), marked);
    assert_eq!(text, marked.to_json_pretty().unwrap());

    // Unknown / duplicate provenance keys are rejected by strict validation.
    let mut value: Value = serde_json::from_str(&plain).unwrap();
    value["scalarProvenance"] = json!({"explicitFields": ["unknownField"]});
    let err = NativePreferences::from_json(&serde_json::to_string(&value).unwrap()).unwrap_err();
    assert!(
        matches!(err, PrefsError::InvalidFormat(_)) && err.to_string().contains("scalar field"),
        "got {err:?}"
    );
    value["scalarProvenance"] = json!({"explicitFields": ["closeAction", "closeAction"]});
    let err = NativePreferences::from_json(&serde_json::to_string(&value).unwrap()).unwrap_err();
    assert!(
        matches!(err, PrefsError::InvalidFormat(_))
            && err.to_string().contains("duplicate scalar field"),
        "got {err:?}"
    );

    // Clearing provenance removes the metadata cleanly.
    marked.clear_scalar_explicit(ScalarField::CloseAction);
    assert!(!marked.scalar_provenance_explicit(ScalarField::CloseAction));
    assert!(marked.scalar_provenance_explicit(ScalarField::GroupSel));
    marked.clear_scalar_explicit(ScalarField::GroupSel);
    assert!(marked.scalar_provenance.is_none());
    assert!(!marked
        .to_json_pretty()
        .unwrap()
        .contains("scalarProvenance"));
}
