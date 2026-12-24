//! JokerShell preferences migration and native preference storage.
//!
//! This crate is UI-framework independent (no Tauri / WebView / Slint
//! dependencies). It handles the nine whitelisted legacy WebView
//! localStorage UI preference keys and translates them into a versioned native
//! JSON file with defaults, validation, stable serialization, idempotent
//! merging and atomic persistence.
//!
//! It never reads or writes credentials, vault material, terminal output,
//! browser sessions or transient session IDs.
//!
//! # Legacy keys
//!
//! | legacy localStorage key | native field |
//! |---|---|
//! | `jokershell.groups` | `groups` (empty groups preserved, normalized, deduped, combined with associated groups) |
//! | `jokershell.connections.groupSel.v1` | `connections.groupSel` (`all`/`fav`/`recent`/`g:<name>`, missing custom group -> `all`) |
//! | `jokershell.connections.density.v1` | `connections.density` (`compact`/`comfortable`, default `comfortable`) |
//! | `jokershell.paneLayout.v1` | `paneLayout.byProfile` (templates only, depth <= 8, ratio 0.05..=0.95) |
//! | `jsh.shortcuts.custom.v1` | `shortcuts.custom` (whitelisted action IDs, normalized, conflict/platform checked) |
//! | `jsh:filePanelWidth` | `filePanelWidth` (220..=640, default 272) |
//! | `jokershell.settings.size.v1` | `settingsDialogSize` (clamped to workspace / reasonable range) |
//! | `jsh.closeAction` | `closeAction` (`ask`/`tray`/`quit`) |
//! | `jokershell.gfxRenderer` | `legacyGfxRenderer` informational only + explained difference in report (never applied) |
//!
//! # JSON schemas
//!
//! Legacy export (`export_from_local_storage`):
//! ```json
//! {
//!   "schemaVersion": 1,
//!   "kind": "jokershell-legacy-web-preferences",
//!   "exportedAt": "optional",
//!   "sourceVersion": "optional",
//!   "localStorage": { "jokershell.groups": "[\"empty-group\"]", "...": "raw legacy strings" }
//! }
//! ```
//!
//! Native preferences (`NativePreferences::to_json_pretty`):
//! ```json
//! {
//!   "schemaVersion": 1,
//!   "groups": ["empty-group"],
//!   "connections": { "groupSel": "all", "density": "comfortable" },
//!   "paneLayout": { "byProfile": { "profile-id": { "kind": "leaf" } } },
//!   "shortcuts": { "custom": {} },
//!   "filePanelWidth": 272,
//!   "settingsDialogSize": { "w": 960.0, "h": 720.0 },
//!   "closeAction": "ask",
//!   "legacyGfxRenderer": "canvas2d",
//!   "migration": { "sourceFingerprint": "fnv1a64:...", "importedFrom": "legacy-web-preferences" }
//! }
//! ```

mod error;
mod legacy;
mod model;
mod shortcuts;
mod storage;

pub use error::PrefsError;

pub use legacy::{
    export_from_local_storage, export_from_local_storage_with_metadata, import_from_legacy_json,
    import_from_legacy_json_with_options, DiscardNote, ExplainedDifference, ExportMetadata,
    ImportOptions, ImportReport, ImportedLegacy, LEGACY_CLOSE_ACTION_KEY, LEGACY_DENSITY_KEY,
    LEGACY_FILE_PANEL_WIDTH_KEY, LEGACY_GFX_RENDERER_KEY, LEGACY_GROUPS_KEY, LEGACY_GROUP_SEL_KEY,
    LEGACY_KEYS, LEGACY_PANE_LAYOUT_KEY, LEGACY_SETTINGS_SIZE_KEY, LEGACY_SHORTCUTS_KEY,
};

pub use model::{
    clamp_dialog_size, combine_groups, normalize_group_name, CloseAction, ConnectionsPrefs,
    DialogSize, GroupSelection, ListDensity, MigrationMeta, NativePreferences, PaneDirection,
    PaneLayoutPrefs, PaneTemplate, ScalarField, ScalarProvenance, ShortcutsPrefs, DIALOG_DEFAULT_H,
    DIALOG_DEFAULT_W, DIALOG_MARGIN, DIALOG_MIN_H, DIALOG_MIN_W, DIALOG_REASONABLE_MAX_H,
    DIALOG_REASONABLE_MAX_W, DIALOG_VALIDATE_MAX, FILE_PANEL_WIDTH_DEFAULT, FILE_PANEL_WIDTH_MAX,
    FILE_PANEL_WIDTH_MIN, LEGACY_EXPORT_KIND, MAX_GROUPS, MAX_GROUP_NAME_CHARS, MAX_INPUT_BYTES,
    MAX_LEGACY_GFX_RENDERER_CHARS, MAX_META_CHARS, MAX_NATIVE_GROUPS, MAX_PANE_PROFILES,
    MAX_PANE_TEMPLATE_DEPTH, MAX_PROFILE_ID_CHARS, PANE_RATIO_DEFAULT, PANE_RATIO_MAX,
    PANE_RATIO_MIN, SCHEMA_VERSION,
};

pub use shortcuts::{
    default_combos_for, find_shortcut_conflict, normalize_shortcut_combo, shortcut_action_label,
    shortcut_for_platform, shortcuts_equal, validate_shortcut_combo, validate_shortcut_syntax,
    Platform, PlatformShortcut, ShortcutComboError, ShortcutConflict, CUSTOM_SHORTCUTS_KEY,
    DEFAULT_EDITABLE_COMBOS, EDITABLE_SHORTCUT_IDS, FIXED_SHORTCUT_COMBOS,
};

pub use storage::{
    inspect_native_prefs, load_native_prefs, merge, merge_with_options, migrate_file,
    migrate_file_with_options, migrate_file_with_options_and_merge, save_native_prefs_atomic,
    MergeOptions, MergeReport, MigrationReport, NativePrefsGuard, NativePrefsRead,
};
