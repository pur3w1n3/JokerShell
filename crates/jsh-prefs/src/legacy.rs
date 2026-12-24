//! Legacy WebView localStorage export / import, whitelist and sanitization.

use crate::error::PrefsError;
use crate::model::{
    clamp_dialog_size, combine_groups, normalize_group_name, snippet, CloseAction, DialogSize,
    GroupSelection, ListDensity, MigrationMeta, NativePreferences, PaneDirection, PaneTemplate,
    ScalarField, DIALOG_DEFAULT_H, DIALOG_DEFAULT_W, FILE_PANEL_WIDTH_DEFAULT,
    FILE_PANEL_WIDTH_MAX, FILE_PANEL_WIDTH_MIN, LEGACY_EXPORT_KIND, MAX_GROUPS, MAX_INPUT_BYTES,
    MAX_LEGACY_GFX_RENDERER_CHARS, MAX_META_CHARS, MAX_PANE_PROFILES, MAX_PANE_TEMPLATE_DEPTH,
    MAX_PROFILE_ID_CHARS, PANE_RATIO_DEFAULT, PANE_RATIO_MAX, PANE_RATIO_MIN, SCHEMA_VERSION,
};
use crate::shortcuts::{
    find_shortcut_conflict, normalize_shortcut_combo, validate_shortcut_combo, Platform,
    EDITABLE_SHORTCUT_IDS,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

pub const LEGACY_GROUPS_KEY: &str = "jokershell.groups";
pub const LEGACY_GROUP_SEL_KEY: &str = "jokershell.connections.groupSel.v1";
pub const LEGACY_DENSITY_KEY: &str = "jokershell.connections.density.v1";
pub const LEGACY_PANE_LAYOUT_KEY: &str = "jokershell.paneLayout.v1";
pub const LEGACY_SHORTCUTS_KEY: &str = "jsh.shortcuts.custom.v1";
pub const LEGACY_FILE_PANEL_WIDTH_KEY: &str = "jsh:filePanelWidth";
pub const LEGACY_SETTINGS_SIZE_KEY: &str = "jokershell.settings.size.v1";
pub const LEGACY_CLOSE_ACTION_KEY: &str = "jsh.closeAction";
pub const LEGACY_GFX_RENDERER_KEY: &str = "jokershell.gfxRenderer";

/// The exact whitelist of legacy localStorage keys this module may read/export.
pub const LEGACY_KEYS: [&str; 9] = [
    LEGACY_GROUPS_KEY,
    LEGACY_GROUP_SEL_KEY,
    LEGACY_DENSITY_KEY,
    LEGACY_PANE_LAYOUT_KEY,
    LEGACY_SHORTCUTS_KEY,
    LEGACY_FILE_PANEL_WIDTH_KEY,
    LEGACY_SETTINGS_SIZE_KEY,
    LEGACY_CLOSE_ACTION_KEY,
    LEGACY_GFX_RENDERER_KEY,
];

const CREDENTIAL_MARKERS: [&str; 24] = [
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "credential",
    "apikey",
    "privatekey",
    "privkey",
    "vault",
    "cookie",
    "authorization",
    "bearer",
    "session",
    "terminaloutput",
    "terminalcontent",
    "terminalbuffer",
    "scrollback",
    "history",
    "knownhosts",
    "hostkey",
    "keyring",
    "idrsa",
    "ided25519",
];

/// True when a JSON key looks like a credential, secret, terminal content or
/// browser/session field that must never enter preference files.
pub(crate) fn is_credential_like_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    CREDENTIAL_MARKERS
        .iter()
        .any(|marker| normalized.contains(marker))
}

/// Recursively scan a JSON value for credential-like object keys.
pub(crate) fn find_credential_key(value: &Value) -> Option<String> {
    fn scan(value: &Value, path: &str) -> Option<String> {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    let child_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    if is_credential_like_key(key) {
                        return Some(child_path);
                    }
                    if let Some(found) = scan(child, &child_path) {
                        return Some(found);
                    }
                }
                None
            }
            Value::Array(items) => {
                for (idx, child) in items.iter().enumerate() {
                    let child_path = format!("{path}[{idx}]");
                    if let Some(found) = scan(child, &child_path) {
                        return Some(found);
                    }
                }
                None
            }
            _ => None,
        }
    }
    scan(value, "")
}

/// Optional metadata attached to a legacy export.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportMetadata {
    /// ISO-8601 export timestamp (optional, caller supplied; stable export omits it by default).
    pub exported_at: Option<String>,
    /// Legacy application version that produced the export (optional).
    pub source_version: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyExportFile {
    schema_version: u32,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    exported_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_version: Option<String>,
    local_storage: BTreeMap<String, String>,
}

fn validate_optional_meta(field: &str, value: &Option<String>) -> Result<(), PrefsError> {
    if let Some(s) = value {
        if s.chars().count() > MAX_META_CHARS || s.chars().any(|c| c.is_control()) {
            return Err(PrefsError::invalid_field(
                field,
                format!("must be at most {MAX_META_CHARS} characters without control characters"),
            ));
        }
    }
    Ok(())
}

/// Export whitelisted legacy localStorage values into a versioned JSON string.
///
/// Only the nine keys in [`LEGACY_KEYS`] are read from `map`; every other key
/// (credentials, browser sessions, terminal content, ...) is never copied.
/// Output is deterministic/stable (sorted keys, no timestamp unless supplied
/// via [`export_from_local_storage_with_metadata`]).
pub fn export_from_local_storage(map: &BTreeMap<String, String>) -> Result<String, PrefsError> {
    export_from_local_storage_with_metadata(map, &ExportMetadata::default())
}

/// Same as [`export_from_local_storage`] with optional export timestamp /
/// source version metadata.
pub fn export_from_local_storage_with_metadata(
    map: &BTreeMap<String, String>,
    metadata: &ExportMetadata,
) -> Result<String, PrefsError> {
    validate_optional_meta("exportedAt", &metadata.exported_at)?;
    validate_optional_meta("sourceVersion", &metadata.source_version)?;
    let mut selected = BTreeMap::new();
    for key in LEGACY_KEYS {
        if let Some(value) = map.get(key) {
            if value.len() > MAX_INPUT_BYTES {
                return Err(PrefsError::InputTooLarge {
                    size: value.len(),
                    limit: MAX_INPUT_BYTES,
                });
            }
            selected.insert(key.to_string(), value.clone());
        }
    }
    let doc = LegacyExportFile {
        schema_version: SCHEMA_VERSION,
        kind: LEGACY_EXPORT_KIND,
        exported_at: metadata.exported_at.clone(),
        source_version: metadata.source_version.clone(),
        local_storage: selected,
    };
    let mut out = serde_json::to_string_pretty(&doc).map_err(|e| {
        PrefsError::InvalidFormat(format!("failed to serialize legacy export: {e}"))
    })?;
    out.push('\n');
    if out.len() > MAX_INPUT_BYTES {
        return Err(PrefsError::InputTooLarge {
            size: out.len(),
            limit: MAX_INPUT_BYTES,
        });
    }
    Ok(out)
}

fn fnv_feed(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= *byte as u64;
        *hash = hash.wrapping_mul(0x100000001b3);
    }
}

/// Stable FNV-1a fingerprint of the whitelisted legacy localStorage snapshot.
/// Metadata (exportedAt/sourceVersion) and unknown keys do not affect it.
pub(crate) fn fingerprint_map(map: &BTreeMap<String, String>) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for (key, value) in map {
        fnv_feed(&mut hash, key.as_bytes());
        fnv_feed(&mut hash, &[0]);
        fnv_feed(&mut hash, value.as_bytes());
        fnv_feed(&mut hash, &[0x1e]);
    }
    format!("fnv1a64:{hash:016x}")
}

/// A single rejected value / entry with reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscardNote {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    pub reason: String,
}

/// An explained migration difference (currently used for `jokershell.gfxRenderer`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplainedDifference {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_value: Option<String>,
    /// e.g. `"explained-difference-reselect-in-native"`.
    pub disposition: String,
    pub reason: String,
}

/// Result report of importing a legacy export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub source_fingerprint: String,
    /// Whitelisted keys present in the export and accepted (possibly with per-item discards).
    pub imported_keys: Vec<String>,
    /// Whitelisted keys absent from the export; native defaults were applied.
    pub missing_keys: Vec<String>,
    /// Keys present but invalid as a whole; defaults were applied.
    pub defaulted_keys: Vec<String>,
    /// Per-key / per-item discarded values with reasons.
    pub discarded: Vec<DiscardNote>,
    /// Non-whitelisted (non-credential) localStorage keys present in the input and ignored.
    pub ignored_unknown_keys: Vec<String>,
    /// Sanitization adjustments / ignored top-level fields.
    pub warnings: Vec<String>,
    /// Explained differences (e.g. legacy gfxRenderer not migrated).
    pub explained_differences: Vec<ExplainedDifference>,
    /// Recorded legacy `jokershell.gfxRenderer` value, if present (informational only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_gfx_renderer: Option<String>,
}

/// Options controlling legacy import sanitization / platform behavior.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportOptions {
    /// Target platform for shortcut validation (Meta reserved on Windows/Linux).
    pub platform: Platform,
    /// Custom groups already associated with connections (database), merged
    /// into `groups` for dedupe and groupSel validation.
    pub associated_groups: Vec<String>,
    /// Current workspace viewport (logical px) for settings dialog clamping.
    /// `None` keeps a reasonable range without viewport clamping.
    pub workspace_size: Option<(f64, f64)>,
}

impl Default for ImportOptions {
    fn default() -> Self {
        ImportOptions {
            platform: Platform::current(),
            associated_groups: Vec::new(),
            workspace_size: None,
        }
    }
}

/// Imported native preferences plus the import report.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedLegacy {
    pub preferences: NativePreferences,
    pub report: ImportReport,
}

/// Import a legacy export JSON produced by [`export_from_local_storage`].
/// Uses [`ImportOptions::default`] (current platform, no associated groups, no workspace size).
pub fn import_from_legacy_json(input: &str) -> Result<ImportedLegacy, PrefsError> {
    import_from_legacy_json_with_options(input, &ImportOptions::default())
}

/// Parse, validate and sanitize a legacy preferences export.
pub fn import_from_legacy_json_with_options(
    input: &str,
    options: &ImportOptions,
) -> Result<ImportedLegacy, PrefsError> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(PrefsError::InputTooLarge {
            size: input.len(),
            limit: MAX_INPUT_BYTES,
        });
    }
    let root: Value =
        serde_json::from_str(input).map_err(|e| PrefsError::InvalidJson(e.to_string()))?;
    if let Some(field) = find_credential_key(&root) {
        return Err(PrefsError::CredentialField { field });
    }
    let obj = root.as_object().ok_or_else(|| {
        PrefsError::invalid_format("legacy preferences export must be a JSON object")
    })?;

    let schema_version = match obj.get("schemaVersion") {
        Some(Value::Number(n)) => match n.as_u64() {
            Some(v) if v <= u32::MAX as u64 => v as u32,
            _ => {
                return Err(PrefsError::invalid_format(
                    "schemaVersion must be a positive integer",
                ))
            }
        },
        Some(_) => {
            return Err(PrefsError::invalid_format(
                "schemaVersion must be an integer",
            ))
        }
        None => return Err(PrefsError::invalid_format("missing schemaVersion")),
    };
    if schema_version != SCHEMA_VERSION {
        return Err(PrefsError::UnsupportedSchemaVersion(schema_version));
    }

    if let Some(kind) = obj.get("kind") {
        match kind {
            Value::String(s) if s == LEGACY_EXPORT_KIND => {}
            Value::String(s) => {
                return Err(PrefsError::invalid_format(format!(
                    "unsupported preferences kind {:?}",
                    snippet(s)
                )))
            }
            _ => return Err(PrefsError::invalid_format("kind must be a string")),
        }
    }

    let parse_meta = |field: &str| -> Result<Option<String>, PrefsError> {
        match obj.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => {
                if s.chars().count() > MAX_META_CHARS || s.chars().any(|c| c.is_control()) {
                    return Err(PrefsError::invalid_field(
                        field,
                        format!("must be at most {MAX_META_CHARS} characters without control characters"),
                    ));
                }
                Ok(Some(s.clone()))
            }
            Some(_) => Err(PrefsError::invalid_format(format!(
                "{field} must be a string"
            ))),
        }
    };
    let exported_at = parse_meta("exportedAt")?;
    let source_version = parse_meta("sourceVersion")?;

    let mut warnings = Vec::new();
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "schemaVersion" | "kind" | "exportedAt" | "sourceVersion" | "localStorage"
        ) {
            warnings.push(format!(
                "ignored unknown top-level field {:?}",
                snippet(key)
            ));
        }
    }

    let ls_obj = obj
        .get("localStorage")
        .ok_or_else(|| PrefsError::invalid_format("missing localStorage object"))?
        .as_object()
        .ok_or_else(|| PrefsError::invalid_format("localStorage must be an object"))?;

    let mut raw_map: BTreeMap<String, String> = BTreeMap::new();
    let mut ignored_unknown_keys = Vec::new();
    for (key, value) in ls_obj {
        if is_credential_like_key(key) {
            return Err(PrefsError::CredentialField {
                field: format!("localStorage.{key}"),
            });
        }
        let text = value.as_str().ok_or_else(|| {
            PrefsError::invalid_field(
                format!("localStorage.{key}"),
                "value must be a string (raw localStorage string)",
            )
        })?;
        if LEGACY_KEYS.contains(&key.as_str()) {
            raw_map.insert(key.clone(), text.to_string());
        } else {
            ignored_unknown_keys.push(key.clone());
        }
    }

    let fingerprint = fingerprint_map(&raw_map);
    let mut prefs = NativePreferences::new();
    prefs.exported_at = exported_at;
    prefs.source_version = source_version;

    let mut imported_keys = Vec::new();
    let mut missing_keys = Vec::new();
    let mut defaulted_keys = Vec::new();
    let mut discarded: Vec<DiscardNote> = Vec::new();
    let mut explained_differences = Vec::new();
    let mut legacy_gfx_renderer: Option<String> = None;

    for key in LEGACY_KEYS {
        if !raw_map.contains_key(key) {
            missing_keys.push(key.to_string());
        }
    }

    // ── 1. jokershell.groups ──────────────────────────────────────────────
    let mut local_groups: Vec<String> = Vec::new();
    if let Some(raw) = raw_map.get(LEGACY_GROUPS_KEY) {
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Array(items)) => {
                let mut seen: HashSet<String> = HashSet::new();
                let mut overflow_noted = false;
                for (idx, item) in items.iter().enumerate() {
                    let Some(text) = item.as_str() else {
                        discarded.push(DiscardNote {
                            key: LEGACY_GROUPS_KEY.to_string(),
                            item: Some(format!("index {idx}")),
                            reason: "group entry is not a string".to_string(),
                        });
                        continue;
                    };
                    let Some(name) = normalize_group_name(text) else {
                        discarded.push(DiscardNote {
                            key: LEGACY_GROUPS_KEY.to_string(),
                            item: Some(snippet(text)),
                            reason: "empty group name dropped".to_string(),
                        });
                        continue;
                    };
                    if local_groups.len() >= MAX_GROUPS {
                        if !overflow_noted {
                            discarded.push(DiscardNote {
                                key: LEGACY_GROUPS_KEY.to_string(),
                                item: Some(format!("extra entries after {MAX_GROUPS}")),
                                reason: "too many groups; extra entries dropped".to_string(),
                            });
                            overflow_noted = true;
                        }
                        continue;
                    }
                    if !seen.insert(name.clone()) {
                        discarded.push(DiscardNote {
                            key: LEGACY_GROUPS_KEY.to_string(),
                            item: Some(snippet(&name)),
                            reason: "duplicate group removed".to_string(),
                        });
                        continue;
                    }
                    local_groups.push(name);
                }
                imported_keys.push(LEGACY_GROUPS_KEY.to_string());
            }
            _ => {
                defaulted_keys.push(LEGACY_GROUPS_KEY.to_string());
                discarded.push(DiscardNote {
                    key: LEGACY_GROUPS_KEY.to_string(),
                    item: Some(snippet(raw)),
                    reason: "invalid JSON array for groups; using empty group list".to_string(),
                });
            }
        }
    }
    // Preserve empty groups and combine with associated (DB-backed) groups.
    prefs.groups = combine_groups(&local_groups, &options.associated_groups);

    // ── 2. jokershell.connections.groupSel.v1 ─────────────────────────────
    if let Some(raw) = raw_map.get(LEGACY_GROUP_SEL_KEY) {
        match GroupSelection::parse(raw) {
            Err(reason) => {
                prefs.connections.group_sel = GroupSelection::All;
                defaulted_keys.push(LEGACY_GROUP_SEL_KEY.to_string());
                discarded.push(DiscardNote {
                    key: LEGACY_GROUP_SEL_KEY.to_string(),
                    item: Some(snippet(raw)),
                    reason: format!("invalid group selection ({reason}); fell back to all"),
                });
            }
            Ok(sel) => match &sel {
                GroupSelection::Custom(name) if !prefs.groups.contains(name) => {
                    prefs.connections.group_sel = GroupSelection::All;
                    defaulted_keys.push(LEGACY_GROUP_SEL_KEY.to_string());
                    discarded.push(DiscardNote {
                        key: LEGACY_GROUP_SEL_KEY.to_string(),
                        item: Some(snippet(&format!("g:{name}"))),
                        reason: "selected custom group no longer exists; fell back to all"
                            .to_string(),
                    });
                }
                _ => {
                    prefs.connections.group_sel = sel;
                    imported_keys.push(LEGACY_GROUP_SEL_KEY.to_string());
                }
            },
        }
    }

    // ── 3. jokershell.connections.density.v1 ──────────────────────────────
    if let Some(raw) = raw_map.get(LEGACY_DENSITY_KEY) {
        match raw.as_str() {
            "compact" => {
                prefs.connections.density = ListDensity::Compact;
                imported_keys.push(LEGACY_DENSITY_KEY.to_string());
            }
            "comfortable" => {
                prefs.connections.density = ListDensity::Comfortable;
                imported_keys.push(LEGACY_DENSITY_KEY.to_string());
            }
            _ => {
                prefs.connections.density = ListDensity::Comfortable;
                defaulted_keys.push(LEGACY_DENSITY_KEY.to_string());
                discarded.push(DiscardNote {
                    key: LEGACY_DENSITY_KEY.to_string(),
                    item: Some(snippet(raw)),
                    reason: "invalid list density; fell back to comfortable".to_string(),
                });
            }
        }
    }

    // ── 4. jokershell.paneLayout.v1 ───────────────────────────────────────
    if let Some(raw) = raw_map.get(LEGACY_PANE_LAYOUT_KEY) {
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(root_obj)) => {
                let version_ok = match root_obj.get("version") {
                    None | Some(Value::Null) => true,
                    Some(Value::Number(n)) => n.as_u64() == Some(1),
                    Some(_) => false,
                };
                if !version_ok {
                    defaulted_keys.push(LEGACY_PANE_LAYOUT_KEY.to_string());
                    discarded.push(DiscardNote {
                        key: LEGACY_PANE_LAYOUT_KEY.to_string(),
                        item: None,
                        reason: "unsupported paneLayout version; using empty layout".to_string(),
                    });
                } else {
                    match root_obj.get("byProfile").and_then(|v| v.as_object()) {
                        None => {
                            defaulted_keys.push(LEGACY_PANE_LAYOUT_KEY.to_string());
                            discarded.push(DiscardNote {
                                key: LEGACY_PANE_LAYOUT_KEY.to_string(),
                                item: None,
                                reason: "paneLayout.byProfile is missing or not an object; using empty layout"
                                    .to_string(),
                            });
                        }
                        Some(by_profile) => {
                            let mut overflow_noted = false;
                            for (profile_id, value) in by_profile {
                                if prefs.pane_layout.by_profile.len() >= MAX_PANE_PROFILES {
                                    if !overflow_noted {
                                        discarded.push(DiscardNote {
                                            key: LEGACY_PANE_LAYOUT_KEY.to_string(),
                                            item: Some(format!(
                                                "extra profiles after {MAX_PANE_PROFILES}"
                                            )),
                                            reason: "too many pane layout profiles; extra entries dropped"
                                                .to_string(),
                                        });
                                        overflow_noted = true;
                                    }
                                    continue;
                                }
                                let id_len = profile_id.chars().count();
                                if id_len == 0
                                    || id_len > MAX_PROFILE_ID_CHARS
                                    || profile_id.trim().is_empty()
                                {
                                    discarded.push(DiscardNote {
                                        key: LEGACY_PANE_LAYOUT_KEY.to_string(),
                                        item: Some(snippet(profile_id)),
                                        reason: format!(
                                            "invalid profile id in pane layout (expected 1-{MAX_PROFILE_ID_CHARS} non-blank chars)"
                                        ),
                                    });
                                    continue;
                                }
                                match sanitize_legacy_pane_template(
                                    value,
                                    0,
                                    profile_id,
                                    &mut warnings,
                                ) {
                                    Ok(template) => {
                                        prefs
                                            .pane_layout
                                            .by_profile
                                            .insert(profile_id.clone(), template);
                                    }
                                    Err(reason) => discarded.push(DiscardNote {
                                        key: LEGACY_PANE_LAYOUT_KEY.to_string(),
                                        item: Some(snippet(profile_id)),
                                        reason,
                                    }),
                                }
                            }
                            imported_keys.push(LEGACY_PANE_LAYOUT_KEY.to_string());
                        }
                    }
                }
            }
            _ => {
                defaulted_keys.push(LEGACY_PANE_LAYOUT_KEY.to_string());
                discarded.push(DiscardNote {
                    key: LEGACY_PANE_LAYOUT_KEY.to_string(),
                    item: Some(snippet(raw)),
                    reason: "invalid JSON for paneLayout; using empty layout".to_string(),
                });
            }
        }
    }

    // ── 5. jsh.shortcuts.custom.v1 ────────────────────────────────────────
    if let Some(raw) = raw_map.get(LEGACY_SHORTCUTS_KEY) {
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(map)) => {
                let mut accepted: BTreeMap<String, String> = BTreeMap::new();
                for id in EDITABLE_SHORTCUT_IDS {
                    let Some(value) = map.get(id) else {
                        continue;
                    };
                    let Some(text) = value.as_str() else {
                        discarded.push(DiscardNote {
                            key: LEGACY_SHORTCUTS_KEY.to_string(),
                            item: Some(id.to_string()),
                            reason: "shortcut binding is not a string".to_string(),
                        });
                        continue;
                    };
                    if text.trim().is_empty() {
                        discarded.push(DiscardNote {
                            key: LEGACY_SHORTCUTS_KEY.to_string(),
                            item: Some(id.to_string()),
                            reason: "empty shortcut combo".to_string(),
                        });
                        continue;
                    }
                    let combo = normalize_shortcut_combo(text);
                    if let Err(reason) = validate_shortcut_combo(&combo, options.platform) {
                        discarded.push(DiscardNote {
                            key: LEGACY_SHORTCUTS_KEY.to_string(),
                            item: Some(id.to_string()),
                            reason: format!(
                                "invalid shortcut combo {:?} for {}: {}",
                                snippet(&combo),
                                options.platform,
                                reason
                            ),
                        });
                        continue;
                    }
                    if let Some(conflict) = find_shortcut_conflict(id, &combo, &accepted) {
                        let target = match &conflict.action_id {
                            Some(other) => format!("{} ({})", other, conflict.label),
                            None => conflict.label.clone(),
                        };
                        discarded.push(DiscardNote {
                            key: LEGACY_SHORTCUTS_KEY.to_string(),
                            item: Some(id.to_string()),
                            reason: format!(
                                "shortcut {} conflicts with {} {} (combo {})",
                                combo, conflict.source, target, conflict.combo
                            ),
                        });
                        continue;
                    }
                    accepted.insert(id.to_string(), combo);
                }
                for key in map.keys() {
                    if !EDITABLE_SHORTCUT_IDS.contains(&key.as_str()) {
                        discarded.push(DiscardNote {
                            key: LEGACY_SHORTCUTS_KEY.to_string(),
                            item: Some(snippet(key)),
                            reason: "unknown shortcut action id dropped".to_string(),
                        });
                    }
                }
                prefs.shortcuts.custom = accepted;
                imported_keys.push(LEGACY_SHORTCUTS_KEY.to_string());
            }
            _ => {
                defaulted_keys.push(LEGACY_SHORTCUTS_KEY.to_string());
                discarded.push(DiscardNote {
                    key: LEGACY_SHORTCUTS_KEY.to_string(),
                    item: Some(snippet(raw)),
                    reason: "invalid JSON object for shortcuts; using empty custom shortcuts"
                        .to_string(),
                });
            }
        }
    }

    // ── 6. jsh:filePanelWidth ─────────────────────────────────────────────
    if let Some(raw) = raw_map.get(LEGACY_FILE_PANEL_WIDTH_KEY) {
        let parsed = raw.trim().parse::<f64>().ok().filter(|v| {
            v.is_finite() && *v >= FILE_PANEL_WIDTH_MIN as f64 && *v <= FILE_PANEL_WIDTH_MAX as f64
        });
        match parsed {
            Some(value) => {
                let rounded = value.round();
                let width =
                    rounded.clamp(FILE_PANEL_WIDTH_MIN as f64, FILE_PANEL_WIDTH_MAX as f64) as u32;
                if (rounded - value).abs() > f64::EPSILON {
                    warnings.push(format!(
                        "filePanelWidth {value} rounded to {width} logical pixels"
                    ));
                }
                prefs.file_panel_width = width;
                imported_keys.push(LEGACY_FILE_PANEL_WIDTH_KEY.to_string());
            }
            None => {
                prefs.file_panel_width = FILE_PANEL_WIDTH_DEFAULT;
                defaulted_keys.push(LEGACY_FILE_PANEL_WIDTH_KEY.to_string());
                discarded.push(DiscardNote {
                    key: LEGACY_FILE_PANEL_WIDTH_KEY.to_string(),
                    item: Some(snippet(raw)),
                    reason:
                        "invalid file panel width (expected 220-640 logical px); using default 272"
                            .to_string(),
                });
            }
        }
    }

    // ── 7. jokershell.settings.size.v1 ────────────────────────────────────
    if let Some(raw) = raw_map.get(LEGACY_SETTINGS_SIZE_KEY) {
        let parsed = serde_json::from_str::<Value>(raw).ok().and_then(|value| {
            let obj = value.as_object()?;
            let w = obj.get("w")?.as_f64()?;
            let h = obj.get("h")?.as_f64()?;
            if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
                Some(DialogSize { w, h })
            } else {
                None
            }
        });
        match parsed {
            Some(size) => {
                let clamped = clamp_dialog_size(size, options.workspace_size);
                if clamped != size {
                    warnings.push(format!(
                        "settings dialog size clamped from {}x{} to {}x{}",
                        size.w, size.h, clamped.w, clamped.h
                    ));
                }
                prefs.settings_dialog_size = clamped;
                imported_keys.push(LEGACY_SETTINGS_SIZE_KEY.to_string());
            }
            None => {
                prefs.settings_dialog_size = DialogSize::default();
                defaulted_keys.push(LEGACY_SETTINGS_SIZE_KEY.to_string());
                discarded.push(DiscardNote {
                    key: LEGACY_SETTINGS_SIZE_KEY.to_string(),
                    item: Some(snippet(raw)),
                    reason: format!(
                        "invalid settings dialog size; using default {DIALOG_DEFAULT_W}x{DIALOG_DEFAULT_H}"
                    ),
                });
            }
        }
    }

    // ── 8. jsh.closeAction ────────────────────────────────────────────────
    if let Some(raw) = raw_map.get(LEGACY_CLOSE_ACTION_KEY) {
        match raw.as_str() {
            "ask" => {
                prefs.close_action = CloseAction::Ask;
                imported_keys.push(LEGACY_CLOSE_ACTION_KEY.to_string());
            }
            "tray" => {
                prefs.close_action = CloseAction::Tray;
                imported_keys.push(LEGACY_CLOSE_ACTION_KEY.to_string());
            }
            "quit" => {
                prefs.close_action = CloseAction::Quit;
                imported_keys.push(LEGACY_CLOSE_ACTION_KEY.to_string());
            }
            _ => {
                prefs.close_action = CloseAction::Ask;
                defaulted_keys.push(LEGACY_CLOSE_ACTION_KEY.to_string());
                discarded.push(DiscardNote {
                    key: LEGACY_CLOSE_ACTION_KEY.to_string(),
                    item: Some(snippet(raw)),
                    reason: "invalid close action (expected ask/tray/quit); fell back to ask"
                        .to_string(),
                });
            }
        }
    }

    // ── 9. jokershell.gfxRenderer (explained difference, never applied) ───
    if let Some(raw) = raw_map.get(LEGACY_GFX_RENDERER_KEY) {
        let mut value = raw.clone();
        if value.chars().count() > MAX_LEGACY_GFX_RENDERER_CHARS {
            value = value.chars().take(MAX_LEGACY_GFX_RENDERER_CHARS).collect();
            warnings.push(format!(
                "legacy gfxRenderer truncated to {MAX_LEGACY_GFX_RENDERER_CHARS} characters"
            ));
        }
        prefs.legacy_gfx_renderer = Some(value.clone());
        explained_differences.push(ExplainedDifference {
            key: LEGACY_GFX_RENDERER_KEY.to_string(),
            legacy_value: Some(value.clone()),
            disposition: "explained-difference-reselect-in-native".to_string(),
            reason: "jokershell.gfxRenderer only forced the legacy WebView to skip WebGL and use Canvas2D for troubleshooting. It is NOT migrated or applied to the native renderer; the native desktop selects its own renderer and the user can reselect a renderer in native graphics settings."
                .to_string(),
        });
        legacy_gfx_renderer = Some(value);
    }

    // Record provenance for scalar fields that were actually present and valid
    // in the legacy export (including values equal to the native default, e.g.
    // closeAction="ask"), so a later import from a different source cannot
    // silently overwrite them merely because they match a default.
    for (legacy_key, field) in [
        (LEGACY_GROUP_SEL_KEY, ScalarField::GroupSel),
        (LEGACY_DENSITY_KEY, ScalarField::Density),
        (LEGACY_FILE_PANEL_WIDTH_KEY, ScalarField::FilePanelWidth),
        (LEGACY_SETTINGS_SIZE_KEY, ScalarField::SettingsDialogSize),
        (LEGACY_CLOSE_ACTION_KEY, ScalarField::CloseAction),
    ] {
        if imported_keys.iter().any(|key| key == legacy_key) {
            prefs.mark_scalar_explicit(field);
        }
    }

    prefs.migration = Some(MigrationMeta {
        source_fingerprint: fingerprint.clone(),
        imported_from: "legacy-web-preferences".to_string(),
    });
    prefs.validate()?;

    let report = ImportReport {
        source_fingerprint: fingerprint,
        imported_keys,
        missing_keys,
        defaulted_keys,
        discarded,
        ignored_unknown_keys,
        warnings,
        explained_differences,
        legacy_gfx_renderer,
    };
    Ok(ImportedLegacy {
        preferences: prefs,
        report,
    })
}

/// Sanitize a legacy pane template exactly like `sanitizePaneTemplate`:
/// depth > 8 rejected, split direction must be `horizontal` / `vertical`,
/// ratio finite and clamped to 0.05..=0.95 (missing/non-numeric -> 0.5),
/// leaves are canonicalized to `{"kind":"leaf"}` (session IDs and any other
/// fields are ignored).
fn sanitize_legacy_pane_template(
    value: &Value,
    depth: usize,
    profile_id: &str,
    warnings: &mut Vec<String>,
) -> Result<PaneTemplate, String> {
    if depth > MAX_PANE_TEMPLATE_DEPTH {
        return Err(format!(
            "pane template exceeds maximum depth of {MAX_PANE_TEMPLATE_DEPTH} splits"
        ));
    }
    let obj = value
        .as_object()
        .ok_or_else(|| "pane template node is not an object".to_string())?;
    match obj.get("kind").and_then(|v| v.as_str()) {
        Some("leaf") => {
            if obj.keys().any(|k| k != "kind") {
                warnings.push(format!(
                    "paneLayout profile {}: ignored non-persisted fields on leaf template",
                    snippet(profile_id)
                ));
            }
            Ok(PaneTemplate::Leaf)
        }
        Some("split") => {
            let direction = match obj.get("direction").and_then(|v| v.as_str()) {
                Some("horizontal") => PaneDirection::Horizontal,
                Some("vertical") => PaneDirection::Vertical,
                Some(other) => {
                    return Err(format!(
                        "invalid split direction {:?} (expected horizontal or vertical)",
                        snippet(other)
                    ))
                }
                None => return Err("missing split direction".to_string()),
            };
            let ratio = match obj.get("ratio").and_then(|v| v.as_f64()) {
                Some(r) if r.is_finite() => {
                    let clamped = r.clamp(PANE_RATIO_MIN, PANE_RATIO_MAX);
                    if (clamped - r).abs() > f64::EPSILON {
                        warnings.push(format!(
                            "paneLayout profile {}: ratio {} clamped to {}",
                            snippet(profile_id),
                            r,
                            clamped
                        ));
                    }
                    clamped
                }
                _ => {
                    warnings.push(format!(
                        "paneLayout profile {}: missing or non-numeric ratio replaced with {}",
                        snippet(profile_id),
                        PANE_RATIO_DEFAULT
                    ));
                    PANE_RATIO_DEFAULT
                }
            };
            let first_value = obj
                .get("first")
                .ok_or_else(|| "split template missing first child".to_string())?;
            let second_value = obj
                .get("second")
                .ok_or_else(|| "split template missing second child".to_string())?;
            let first =
                sanitize_legacy_pane_template(first_value, depth + 1, profile_id, warnings)?;
            let second =
                sanitize_legacy_pane_template(second_value, depth + 1, profile_id, warnings)?;
            Ok(PaneTemplate::Split {
                direction,
                ratio,
                first: Box::new(first),
                second: Box::new(second),
            })
        }
        Some(other) => Err(format!("unknown pane template kind {:?}", snippet(other))),
        None => Err("pane template node missing kind".to_string()),
    }
}
