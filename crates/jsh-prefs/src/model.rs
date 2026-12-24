//! Typed native preference model with validation, defaults and dialog clamping.

use crate::error::PrefsError;
use crate::legacy::find_credential_key;
use crate::shortcuts::{
    find_shortcut_conflict, normalize_shortcut_combo, shortcut_for_platform,
    validate_shortcut_syntax, PlatformShortcut, EDITABLE_SHORTCUT_IDS,
};
use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

/// Current schema version for both legacy export files and native preference files.
pub const SCHEMA_VERSION: u32 = 1;
/// `kind` marker of files written by [`crate::export_from_local_storage`].
pub const LEGACY_EXPORT_KIND: &str = "jokershell-legacy-web-preferences";
/// Hard input/output size limit (all preference files are tiny UI state).
pub const MAX_INPUT_BYTES: usize = 256 * 1024;

// Pane layout limits (mirrors `sanitizePaneTemplate` in ui/src/lib/paneTree.ts).
pub const MAX_PANE_TEMPLATE_DEPTH: usize = 8;
pub const PANE_RATIO_MIN: f64 = 0.05;
pub const PANE_RATIO_MAX: f64 = 0.95;
pub const PANE_RATIO_DEFAULT: f64 = 0.5;
pub const MAX_PANE_PROFILES: usize = 200;
pub const MAX_PROFILE_ID_CHARS: usize = 128;

// Group limits.
pub const MAX_GROUP_NAME_CHARS: usize = 40;
pub const MAX_GROUPS: usize = 500;
pub const MAX_NATIVE_GROUPS: usize = 2000;

// File panel width (Workspace.tsx).
pub const FILE_PANEL_WIDTH_MIN: u32 = 220;
pub const FILE_PANEL_WIDTH_MAX: u32 = 640;
pub const FILE_PANEL_WIDTH_DEFAULT: u32 = 272;

// Settings dialog geometry (SettingsDialog.tsx).
pub const DIALOG_MIN_W: f64 = 720.0;
pub const DIALOG_MIN_H: f64 = 520.0;
pub const DIALOG_MARGIN: f64 = 12.0;
pub const DIALOG_DEFAULT_W: f64 = 960.0;
pub const DIALOG_DEFAULT_H: f64 = 720.0;
/// Reasonable native cap when no workspace size is supplied (`clamp_dialog_size(_, None)`).
pub const DIALOG_REASONABLE_MAX_W: f64 = 8192.0;
pub const DIALOG_REASONABLE_MAX_H: f64 = 8192.0;
/// Hard sanity cap accepted by `NativePreferences::validate`.
pub const DIALOG_VALIDATE_MAX: f64 = 16384.0;

pub const MAX_LEGACY_GFX_RENDERER_CHARS: usize = 64;
pub const MAX_META_CHARS: usize = 128;

/// Truncate arbitrary input for safe inclusion in reports/error messages.
pub(crate) fn snippet(raw: &str) -> String {
    const LIMIT: usize = 60;
    if raw.chars().count() <= LIMIT {
        raw.to_string()
    } else {
        let mut out: String = raw.chars().take(LIMIT).collect();
        out.push('…');
        out
    }
}

/// Normalize a group name like `normalizeGroup` in bridge.ts:
/// trim, empty -> None, truncate to 40 characters.
pub fn normalize_group_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_GROUP_NAME_CHARS).collect())
}

/// Combine stored local groups with database-associated groups: normalize both,
/// preserve primary (stored / empty-group) order first, append new associated
/// groups, and deduplicate. Empty groups are preserved.
pub fn combine_groups(primary: &[String], associated: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in primary.iter().chain(associated.iter()) {
        if let Some(name) = normalize_group_name(raw) {
            if seen.insert(name.clone()) {
                out.push(name);
            }
        }
    }
    out
}

fn validate_group_name(name: &str) -> Result<(), PrefsError> {
    let count = name.chars().count();
    if count == 0 || count > MAX_GROUP_NAME_CHARS || name.trim() != name {
        return Err(PrefsError::invalid_field(
            "groups",
            format!(
                "group name {:?} is not normalized (1-{} trimmed characters)",
                snippet(name),
                MAX_GROUP_NAME_CHARS
            ),
        ));
    }
    Ok(())
}

/// Connection list group selection (`jokershell.connections.groupSel.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GroupSelection {
    #[default]
    All,
    Favorites,
    Recent,
    Custom(String),
}

impl GroupSelection {
    /// Parse a raw stored value like `parseStoredGroupSel`:
    /// `all` / `fav` / `recent` or `g:<name>` where name is 1-40 characters and
    /// has no leading/trailing whitespace.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "all" => Ok(GroupSelection::All),
            "fav" => Ok(GroupSelection::Favorites),
            "recent" => Ok(GroupSelection::Recent),
            other => {
                if let Some(name) = other.strip_prefix("g:") {
                    let count = name.chars().count();
                    if count > 0 && count <= MAX_GROUP_NAME_CHARS && name == name.trim() {
                        return Ok(GroupSelection::Custom(name.to_string()));
                    }
                }
                Err("expected all, fav, recent or g:<1-40 trimmed chars>".to_string())
            }
        }
    }

    pub fn as_storage_value(&self) -> String {
        match self {
            GroupSelection::All => "all".to_string(),
            GroupSelection::Favorites => "fav".to_string(),
            GroupSelection::Recent => "recent".to_string(),
            GroupSelection::Custom(name) => format!("g:{name}"),
        }
    }

    pub fn custom_name(&self) -> Option<&str> {
        match self {
            GroupSelection::Custom(name) => Some(name),
            _ => None,
        }
    }
}

impl std::fmt::Display for GroupSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.as_storage_value())
    }
}

impl Serialize for GroupSelection {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_storage_value())
    }
}

impl<'de> Deserialize<'de> for GroupSelection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        GroupSelection::parse(&raw).map_err(de::Error::custom)
    }
}

/// Connection list density (`jokershell.connections.density.v1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ListDensity {
    Compact,
    #[default]
    Comfortable,
}

/// Connections page preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectionsPrefs {
    #[serde(default)]
    pub group_sel: GroupSelection,
    #[serde(default)]
    pub density: ListDensity,
}

/// Pane split direction as persisted by `ui/src/lib/paneTree.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneDirection {
    Horizontal,
    Vertical,
}

/// Persisted pane layout template (`PaneTemplate` in paneTree.ts).
/// Leaf templates are canonical (`{"kind":"leaf"}`) and never persist session IDs.
#[derive(Debug, Clone, PartialEq)]
pub enum PaneTemplate {
    Leaf,
    Split {
        direction: PaneDirection,
        ratio: f64,
        first: Box<PaneTemplate>,
        second: Box<PaneTemplate>,
    },
}

impl PaneTemplate {
    /// Validate depth (root depth 0, `depth > 8` rejected exactly like
    /// `sanitizePaneTemplate`) and finite ratios within 0.05..=0.95.
    pub fn validate(&self) -> Result<(), String> {
        validate_pane_template(self, 0)
    }
}

fn validate_pane_template(template: &PaneTemplate, depth: usize) -> Result<(), String> {
    if depth > MAX_PANE_TEMPLATE_DEPTH {
        return Err(format!(
            "pane template exceeds maximum depth of {MAX_PANE_TEMPLATE_DEPTH} splits"
        ));
    }
    match template {
        PaneTemplate::Leaf => Ok(()),
        PaneTemplate::Split {
            ratio,
            first,
            second,
            ..
        } => {
            if !ratio.is_finite() || *ratio < PANE_RATIO_MIN || *ratio > PANE_RATIO_MAX {
                return Err(format!(
                    "split ratio {ratio} must be finite and within {PANE_RATIO_MIN}..={PANE_RATIO_MAX}"
                ));
            }
            validate_pane_template(first, depth + 1)?;
            validate_pane_template(second, depth + 1)
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePane {
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direction: Option<PaneDirection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first: Option<Box<PaneTemplate>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    second: Option<Box<PaneTemplate>>,
}

impl Serialize for PaneTemplate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match self {
            PaneTemplate::Leaf => WirePane {
                kind: "leaf".to_string(),
                direction: None,
                ratio: None,
                first: None,
                second: None,
            },
            PaneTemplate::Split {
                direction,
                ratio,
                first,
                second,
            } => WirePane {
                kind: "split".to_string(),
                direction: Some(*direction),
                ratio: Some(*ratio),
                first: Some(first.clone()),
                second: Some(second.clone()),
            },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PaneTemplate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = WirePane::deserialize(deserializer)?;
        match wire.kind.as_str() {
            "leaf" => {
                if wire.direction.is_some()
                    || wire.ratio.is_some()
                    || wire.first.is_some()
                    || wire.second.is_some()
                {
                    return Err(de::Error::custom(
                        "leaf pane template must not contain direction, ratio, first, second or session fields",
                    ));
                }
                Ok(PaneTemplate::Leaf)
            }
            "split" => {
                let direction = wire
                    .direction
                    .ok_or_else(|| de::Error::custom("split pane template requires direction"))?;
                let ratio = wire
                    .ratio
                    .ok_or_else(|| de::Error::custom("split pane template requires ratio"))?;
                let first = wire
                    .first
                    .ok_or_else(|| de::Error::custom("split pane template requires first"))?;
                let second = wire
                    .second
                    .ok_or_else(|| de::Error::custom("split pane template requires second"))?;
                Ok(PaneTemplate::Split {
                    direction,
                    ratio,
                    first,
                    second,
                })
            }
            other => Err(de::Error::custom(format!(
                "unknown pane template kind {:?}",
                snippet(other)
            ))),
        }
    }
}

/// Pane layouts keyed by profile ID (`jokershell.paneLayout.v1` canonical form).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PaneLayoutPrefs {
    #[serde(default)]
    pub by_profile: BTreeMap<String, PaneTemplate>,
}

/// Custom shortcut action ID -> normalized combo.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShortcutsPrefs {
    #[serde(default)]
    pub custom: BTreeMap<String, String>,
}

/// Settings dialog size (`jokershell.settings.size.v1`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DialogSize {
    pub w: f64,
    pub h: f64,
}

impl Default for DialogSize {
    fn default() -> Self {
        DialogSize {
            w: DIALOG_DEFAULT_W,
            h: DIALOG_DEFAULT_H,
        }
    }
}

/// Clamp a settings dialog size.
///
/// With `workspace = Some((vw, vh))` this reproduces `clampDialogRect` from
/// SettingsDialog.tsx: min 720x520 (or viewport limit when smaller), max
/// viewport - 24px (with the 320/240 floor for tiny viewports).
/// Without workspace size, the size is kept if valid and clamped to a
/// reasonable range: 720..=8192 x 520..=8192 (invalid values -> default 960x720).
pub fn clamp_dialog_size(size: DialogSize, workspace: Option<(f64, f64)>) -> DialogSize {
    let valid = size.w.is_finite() && size.h.is_finite() && size.w > 0.0 && size.h > 0.0;
    let base = if valid { size } else { DialogSize::default() };
    match workspace {
        Some((vw, vh)) if vw.is_finite() && vh.is_finite() && vw > 0.0 && vh > 0.0 => {
            let max_w = (vw - DIALOG_MARGIN * 2.0).max(320.0);
            let max_h = (vh - DIALOG_MARGIN * 2.0).max(240.0);
            let w = base.w.max(DIALOG_MIN_W.min(max_w)).min(max_w);
            let h = base.h.max(DIALOG_MIN_H.min(max_h)).min(max_h);
            DialogSize { w, h }
        }
        _ => DialogSize {
            w: base.w.clamp(DIALOG_MIN_W, DIALOG_REASONABLE_MAX_W),
            h: base.h.clamp(DIALOG_MIN_H, DIALOG_REASONABLE_MAX_H),
        },
    }
}

/// Window close button behavior (`jsh.closeAction`): ask / tray / quit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CloseAction {
    #[default]
    Ask,
    Tray,
    Quit,
}

/// Provenance of a native preference file imported from legacy WebView localStorage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MigrationMeta {
    pub source_fingerprint: String,
    pub imported_from: String,
}

/// Whitelisted scalar preference fields that participate in provenance-aware
/// legacy import merging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ScalarField {
    GroupSel,
    Density,
    FilePanelWidth,
    SettingsDialogSize,
    CloseAction,
}

impl ScalarField {
    /// Canonical order used in [`ScalarProvenance::explicit_fields`].
    pub const ALL: [ScalarField; 5] = [
        ScalarField::GroupSel,
        ScalarField::Density,
        ScalarField::FilePanelWidth,
        ScalarField::SettingsDialogSize,
        ScalarField::CloseAction,
    ];

    /// JSON/validation key for this scalar field.
    pub fn key(self) -> &'static str {
        match self {
            ScalarField::GroupSel => "connections.groupSel",
            ScalarField::Density => "connections.density",
            ScalarField::FilePanelWidth => "filePanelWidth",
            ScalarField::SettingsDialogSize => "settingsDialogSize",
            ScalarField::CloseAction => "closeAction",
        }
    }

    pub fn parse_key(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|field| field.key() == raw)
    }
}

/// Optional v1-compatible provenance metadata. Existing files without this
/// field remain valid; explicit fields are protected from being overwritten by
/// legacy imports even when their value happens to equal the built-in default.
/// Fields that are not listed are conservatively inferred as explicit when
/// their current value differs from the default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScalarProvenance {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explicit_fields: Vec<String>,
}

impl ScalarProvenance {
    pub fn from_fields(fields: &[ScalarField]) -> Option<Self> {
        let mut explicit_fields: Vec<String> = ScalarField::ALL
            .into_iter()
            .filter(|field| fields.contains(field))
            .map(|field| field.key().to_string())
            .collect();
        if explicit_fields.is_empty() {
            explicit_fields.clear();
            None
        } else {
            Some(Self { explicit_fields })
        }
    }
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

/// Native desktop preferences file (schemaVersion 1).
///
/// Contains only whitelisted UI fields (groups, connection list selection /
/// density, pane layout templates, custom shortcuts, file panel width, settings
/// dialog size, close action and an informational legacy renderer note). It
/// never contains credentials, terminal content, browser sessions or
/// session IDs.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativePreferences {
    pub schema_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exported_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_version: Option<String>,
    pub groups: Vec<String>,
    pub connections: ConnectionsPrefs,
    pub pane_layout: PaneLayoutPrefs,
    pub shortcuts: ShortcutsPrefs,
    pub file_panel_width: u32,
    pub settings_dialog_size: DialogSize,
    pub close_action: CloseAction,
    /// Informational only: legacy WebView renderer troubleshooting value.
    /// Never applied to the native renderer; kept so the migration report and
    /// desktop UI can explain the difference and let the user reselect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_gfx_renderer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub migration: Option<MigrationMeta>,
    /// Optional provenance for the five scalar fields (v1-compatible; omitted
    /// from JSON until a field is explicitly marked or imported).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scalar_provenance: Option<ScalarProvenance>,
}

impl Default for NativePreferences {
    fn default() -> Self {
        NativePreferences {
            schema_version: SCHEMA_VERSION,
            exported_at: None,
            source_version: None,
            groups: Vec::new(),
            connections: ConnectionsPrefs::default(),
            pane_layout: PaneLayoutPrefs::default(),
            shortcuts: ShortcutsPrefs::default(),
            file_panel_width: FILE_PANEL_WIDTH_DEFAULT,
            settings_dialog_size: DialogSize::default(),
            close_action: CloseAction::default(),
            legacy_gfx_renderer: None,
            migration: None,
            scalar_provenance: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawNativePreferences {
    schema_version: u32,
    #[serde(default)]
    exported_at: Option<String>,
    #[serde(default)]
    source_version: Option<String>,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    connections: ConnectionsPrefs,
    #[serde(default)]
    pane_layout: PaneLayoutPrefs,
    #[serde(default)]
    shortcuts: ShortcutsPrefs,
    #[serde(default = "default_file_panel_width")]
    file_panel_width: u32,
    #[serde(default)]
    settings_dialog_size: DialogSize,
    #[serde(default)]
    close_action: CloseAction,
    #[serde(default)]
    legacy_gfx_renderer: Option<String>,
    #[serde(default)]
    migration: Option<MigrationMeta>,
    #[serde(default)]
    scalar_provenance: Option<ScalarProvenance>,
}

fn default_file_panel_width() -> u32 {
    FILE_PANEL_WIDTH_DEFAULT
}

impl RawNativePreferences {
    fn into_native(self) -> NativePreferences {
        NativePreferences {
            schema_version: self.schema_version,
            exported_at: self.exported_at,
            source_version: self.source_version,
            groups: self.groups,
            connections: self.connections,
            pane_layout: self.pane_layout,
            shortcuts: self.shortcuts,
            file_panel_width: self.file_panel_width,
            settings_dialog_size: self.settings_dialog_size,
            close_action: self.close_action,
            legacy_gfx_renderer: self.legacy_gfx_renderer,
            migration: self.migration,
            scalar_provenance: match self.scalar_provenance {
                Some(prov) if prov.explicit_fields.is_empty() => None,
                other => other,
            },
        }
    }
}

impl<'de> Deserialize<'de> for NativePreferences {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if let Some(field) = find_credential_key(&value) {
            return Err(de::Error::custom(format!(
                "credential-like field is not allowed in preference files: {field}"
            )));
        }
        let raw: RawNativePreferences = serde_json::from_value(value).map_err(de::Error::custom)?;
        let prefs = raw.into_native();
        prefs.validate().map_err(de::Error::custom)?;
        Ok(prefs)
    }
}

impl NativePreferences {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the explicit provenance list mentions `field`.
    pub fn scalar_provenance_explicit(&self, field: ScalarField) -> bool {
        self.scalar_provenance
            .as_ref()
            .is_some_and(|prov| prov.explicit_fields.iter().any(|raw| raw == field.key()))
    }

    /// Whether the scalar value differs from its built-in default.
    pub fn scalar_value_differs_from_default(&self, field: ScalarField) -> bool {
        match field {
            ScalarField::GroupSel => self.connections.group_sel != GroupSelection::All,
            ScalarField::Density => self.connections.density != ListDensity::Comfortable,
            ScalarField::FilePanelWidth => self.file_panel_width != FILE_PANEL_WIDTH_DEFAULT,
            ScalarField::SettingsDialogSize => self.settings_dialog_size != DialogSize::default(),
            ScalarField::CloseAction => self.close_action != CloseAction::Ask,
        }
    }

    /// True when a scalar field is protected from legacy re-import overwrite:
    /// either recorded as explicit/imported provenance, or not equal to the
    /// built-in default (covers v1 files written before provenance existed).
    pub fn is_scalar_explicit(&self, field: ScalarField) -> bool {
        self.scalar_provenance_explicit(field) || self.scalar_value_differs_from_default(field)
    }

    /// Record that the user explicitly chose `field`. This matters when the
    /// chosen value equals the built-in default: without this marker a later
    /// legacy import would treat it as an untouched auto-generated default.
    pub fn mark_scalar_explicit(&mut self, field: ScalarField) {
        let mut fields: Vec<ScalarField> = ScalarField::ALL
            .into_iter()
            .filter(|candidate| *candidate == field || self.scalar_provenance_explicit(*candidate))
            .collect();
        fields.sort();
        fields.dedup();
        self.scalar_provenance = ScalarProvenance::from_fields(&fields);
    }

    /// Clear provenance for one scalar field (e.g. after an explicit reset).
    pub fn clear_scalar_explicit(&mut self, field: ScalarField) {
        let fields: Vec<ScalarField> = ScalarField::ALL
            .into_iter()
            .filter(|candidate| *candidate != field && self.scalar_provenance_explicit(*candidate))
            .collect();
        self.scalar_provenance = ScalarProvenance::from_fields(&fields);
    }

    /// Validate all structural / range / whitelist invariants.
    pub fn validate(&self) -> Result<(), PrefsError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(PrefsError::UnsupportedSchemaVersion(self.schema_version));
        }
        if let Some(prov) = &self.scalar_provenance {
            if prov.explicit_fields.len() > ScalarField::ALL.len() {
                return Err(PrefsError::invalid_field(
                    "scalarProvenance.explicitFields",
                    format!(
                        "too many scalar provenance entries (limit {})",
                        ScalarField::ALL.len()
                    ),
                ));
            }
            let mut seen = HashSet::new();
            for raw in &prov.explicit_fields {
                if ScalarField::parse_key(raw).is_none() {
                    return Err(PrefsError::invalid_field(
                        "scalarProvenance.explicitFields",
                        format!("unknown scalar field {:?}", snippet(raw)),
                    ));
                }
                if !seen.insert(raw.as_str()) {
                    return Err(PrefsError::invalid_field(
                        "scalarProvenance.explicitFields",
                        format!("duplicate scalar field {:?}", snippet(raw)),
                    ));
                }
            }
        }
        validate_optional_meta("exportedAt", &self.exported_at)?;
        validate_optional_meta("sourceVersion", &self.source_version)?;

        if self.groups.len() > MAX_NATIVE_GROUPS {
            return Err(PrefsError::invalid_field(
                "groups",
                format!("too many groups (limit {MAX_NATIVE_GROUPS})"),
            ));
        }
        let mut seen = HashSet::new();
        for group in &self.groups {
            validate_group_name(group)?;
            if !seen.insert(group.as_str()) {
                return Err(PrefsError::invalid_field(
                    "groups",
                    format!("duplicate group {:?}", snippet(group)),
                ));
            }
        }
        if let GroupSelection::Custom(name) = &self.connections.group_sel {
            validate_group_name(name).map_err(|_| {
                PrefsError::invalid_field(
                    "connections.groupSel",
                    format!(
                        "custom group name {:?} is not normalized (1-{} trimmed characters)",
                        snippet(name),
                        MAX_GROUP_NAME_CHARS
                    ),
                )
            })?;
        }

        if self.pane_layout.by_profile.len() > MAX_PANE_PROFILES {
            return Err(PrefsError::invalid_field(
                "paneLayout.byProfile",
                format!("too many pane profiles (limit {MAX_PANE_PROFILES})"),
            ));
        }
        for (profile_id, template) in &self.pane_layout.by_profile {
            let count = profile_id.chars().count();
            if count == 0 || count > MAX_PROFILE_ID_CHARS || profile_id.trim().is_empty() {
                return Err(PrefsError::invalid_field(
                    "paneLayout.byProfile",
                    format!(
                        "profile id {:?} must be 1-{MAX_PROFILE_ID_CHARS} non-blank characters",
                        snippet(profile_id)
                    ),
                ));
            }
            template.validate().map_err(|reason| {
                PrefsError::invalid_field(
                    format!("paneLayout.byProfile[{}]", snippet(profile_id)),
                    reason,
                )
            })?;
        }

        if self.shortcuts.custom.len() > EDITABLE_SHORTCUT_IDS.len() {
            return Err(PrefsError::invalid_field(
                "shortcuts.custom",
                "too many shortcut bindings",
            ));
        }
        for id in self.shortcuts.custom.keys() {
            if !EDITABLE_SHORTCUT_IDS.contains(&id.as_str()) {
                return Err(PrefsError::invalid_field(
                    "shortcuts.custom",
                    format!("unknown shortcut action id {:?}", snippet(id)),
                ));
            }
        }
        let mut accepted: BTreeMap<String, String> = BTreeMap::new();
        for id in EDITABLE_SHORTCUT_IDS {
            let Some(combo) = self.shortcuts.custom.get(id) else {
                continue;
            };
            if normalize_shortcut_combo(combo) != *combo {
                return Err(PrefsError::invalid_field(
                    format!("shortcuts.custom.{id}"),
                    format!("combo {:?} must be normalized", snippet(combo)),
                ));
            }
            validate_shortcut_syntax(combo).map_err(|reason| {
                PrefsError::invalid_field(format!("shortcuts.custom.{id}"), reason.to_string())
            })?;
            if let Some(conflict) = find_shortcut_conflict(id, combo, &accepted) {
                return Err(PrefsError::invalid_field(
                    format!("shortcuts.custom.{id}"),
                    format!(
                        "{} {:?} conflicts with {} ({})",
                        snippet(combo),
                        conflict.label,
                        conflict.source,
                        conflict.combo
                    ),
                ));
            }
            accepted.insert(id.to_string(), combo.clone());
        }

        if !(FILE_PANEL_WIDTH_MIN..=FILE_PANEL_WIDTH_MAX).contains(&self.file_panel_width) {
            return Err(PrefsError::invalid_field(
                "filePanelWidth",
                format!(
                    "must be within {FILE_PANEL_WIDTH_MIN}..={FILE_PANEL_WIDTH_MAX}, got {}",
                    self.file_panel_width
                ),
            ));
        }

        let size = self.settings_dialog_size;
        if !(size.w.is_finite()
            && size.h.is_finite()
            && size.w > 0.0
            && size.h > 0.0
            && size.w <= DIALOG_VALIDATE_MAX
            && size.h <= DIALOG_VALIDATE_MAX)
        {
            return Err(PrefsError::invalid_field(
                "settingsDialogSize",
                format!(
                    "w/h must be finite positive numbers <= {DIALOG_VALIDATE_MAX}, got {}x{}",
                    size.w, size.h
                ),
            ));
        }

        if let Some(gfx) = &self.legacy_gfx_renderer {
            if gfx.chars().count() > MAX_LEGACY_GFX_RENDERER_CHARS {
                return Err(PrefsError::invalid_field(
                    "legacyGfxRenderer",
                    format!("must be at most {MAX_LEGACY_GFX_RENDERER_CHARS} characters"),
                ));
            }
        }

        if let Some(meta) = &self.migration {
            if meta.source_fingerprint.is_empty()
                || meta.source_fingerprint.chars().count() > 128
                || meta.source_fingerprint.chars().any(|c| c.is_control())
            {
                return Err(PrefsError::invalid_field(
                    "migration.sourceFingerprint",
                    "must be 1-128 printable characters",
                ));
            }
            if meta.imported_from.is_empty()
                || meta.imported_from.chars().count() > 64
                || meta.imported_from.chars().any(|c| c.is_control())
            {
                return Err(PrefsError::invalid_field(
                    "migration.importedFrom",
                    "must be 1-64 printable characters",
                ));
            }
        }

        Ok(())
    }

    /// Serialize to stable pretty JSON (BTreeMap ordering, fixed field order,
    /// trailing newline). Validates first and enforces the size limit.
    pub fn to_json_pretty(&self) -> Result<String, PrefsError> {
        self.validate()?;
        let mut out = serde_json::to_string_pretty(self).map_err(|e| {
            PrefsError::InvalidFormat(format!("failed to serialize preferences: {e}"))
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

    /// Parse and strictly validate native preferences JSON.
    pub fn from_json(input: &str) -> Result<Self, PrefsError> {
        if input.len() > MAX_INPUT_BYTES {
            return Err(PrefsError::InputTooLarge {
                size: input.len(),
                limit: MAX_INPUT_BYTES,
            });
        }
        // Parse once as Value to reject credential-like fields with a dedicated error.
        let value: serde_json::Value =
            serde_json::from_str(input).map_err(|e| PrefsError::InvalidJson(e.to_string()))?;
        if let Some(field) = find_credential_key(&value) {
            return Err(PrefsError::CredentialField { field });
        }
        // Preserve the dedicated "unsupported schemaVersion" classification for
        // native files written by a newer build (never degrade to a generic parse error).
        if let Some(version) = value.get("schemaVersion").and_then(|v| v.as_u64()) {
            if version != u64::from(SCHEMA_VERSION) && version <= u64::from(u32::MAX) {
                return Err(PrefsError::UnsupportedSchemaVersion(version as u32));
            }
        }
        serde_json::from_value::<NativePreferences>(value).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("credential-like field") {
                PrefsError::CredentialField { field: msg }
            } else {
                PrefsError::InvalidFormat(msg)
            }
        })
    }

    /// Combine associated (database-backed) groups into `groups` and fall back
    /// `groupSel` to `all` if a selected custom group no longer exists.
    /// Returns whether anything changed.
    pub fn reconcile_group_selection(&mut self, associated_groups: &[String]) -> bool {
        let before_groups = self.groups.clone();
        let before_sel = self.connections.group_sel.clone();
        self.groups = combine_groups(&self.groups, associated_groups);
        if let GroupSelection::Custom(name) = &self.connections.group_sel {
            if !self.groups.contains(name) {
                self.connections.group_sel = GroupSelection::All;
            }
        }
        self.groups != before_groups || self.connections.group_sel != before_sel
    }

    /// Alias for [`Self::reconcile_group_selection`].
    pub fn combine_associated_groups(&mut self, associated_groups: &[String]) -> bool {
        self.reconcile_group_selection(associated_groups)
    }

    /// Clamp `settings_dialog_size` to the workspace viewport (or reasonable
    /// defaults when `workspace` is `None`). Returns whether it changed.
    pub fn clamp_settings_dialog_size(&mut self, workspace: Option<(f64, f64)>) -> bool {
        let clamped = clamp_dialog_size(self.settings_dialog_size, workspace);
        if clamped != self.settings_dialog_size {
            self.settings_dialog_size = clamped;
            true
        } else {
            false
        }
    }

    /// Effective close action: when the desktop has no tray, `tray` falls back
    /// to `ask` so the close is explicit and recoverable instead of hiding.
    pub fn effective_close_action(&self, has_tray: bool) -> CloseAction {
        match self.close_action {
            CloseAction::Tray if !has_tray => CloseAction::Ask,
            other => other,
        }
    }

    /// Custom shortcuts annotated for a platform (macOS Cmd labels / notes).
    pub fn platform_shortcuts(
        &self,
        platform: crate::shortcuts::Platform,
    ) -> Vec<PlatformShortcut> {
        EDITABLE_SHORTCUT_IDS
            .iter()
            .filter_map(|id| {
                self.shortcuts
                    .custom
                    .get(*id)
                    .map(|combo| shortcut_for_platform(id, combo, platform))
            })
            .collect()
    }
}
