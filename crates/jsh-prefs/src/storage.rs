//! Native preference file load / atomic save, merge and file migration.

use crate::error::PrefsError;
use crate::legacy::{import_from_legacy_json_with_options, ImportOptions, ImportReport};
use crate::model::{
    combine_groups, NativePreferences, ScalarField, MAX_INPUT_BYTES, SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Explicit protection / read-only result API (for corrupt or future files)
// ---------------------------------------------------------------------------

/// Result of inspecting a native preferences file without ever substituting
/// defaults into the on-disk file.
///
/// - [`NativePrefsRead::Missing`]: file does not exist yet (safe to create).
/// - [`NativePrefsRead::Loaded`]: file parsed and validated (safe to update).
/// - [`NativePrefsRead::Protected`]: file exists but is corrupt, too new, too
///   large, not UTF-8/JSON or unreadable. Callers must treat it as read-only and
///   must not persist defaults or merged values over the original bytes until
///   the user explicitly repairs/resets it.
#[derive(Debug, Clone, PartialEq)]
pub enum NativePrefsRead {
    Missing,
    Loaded(NativePreferences),
    Protected { path: String, reason: PrefsError },
}

impl NativePrefsRead {
    pub fn loaded(&self) -> Option<&NativePreferences> {
        match self {
            NativePrefsRead::Loaded(prefs) => Some(prefs),
            _ => None,
        }
    }

    pub fn is_missing(&self) -> bool {
        matches!(self, NativePrefsRead::Missing)
    }

    pub fn is_protected(&self) -> bool {
        matches!(self, NativePrefsRead::Protected { .. })
    }

    pub fn protection_reason(&self) -> Option<&PrefsError> {
        match self {
            NativePrefsRead::Protected { reason, .. } => Some(reason),
            _ => None,
        }
    }
}

/// Inspect `path` and classify it as missing / loaded / protected without
/// modifying anything on disk.
pub fn inspect_native_prefs(path: &Path) -> NativePrefsRead {
    match fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => NativePrefsRead::Missing,
        Err(e) => NativePrefsRead::Protected {
            path: path.display().to_string(),
            reason: PrefsError::io(path, &e),
        },
        Ok(meta) if !meta.is_file() => NativePrefsRead::Protected {
            path: path.display().to_string(),
            reason: PrefsError::invalid_format("native preferences path is not a regular file"),
        },
        Ok(_) => match load_native_prefs(path) {
            Ok(prefs) => NativePrefsRead::Loaded(prefs),
            Err(reason) => NativePrefsRead::Protected {
                path: path.display().to_string(),
                reason,
            },
        },
    }
}

/// Guarded preferences handle: [`Self::save`] refuses to overwrite a protected
/// file; [`Self::reset_explicitly`] is the only path that may replace a
/// protected file after an explicit user reset/recovery action.
#[derive(Debug, Clone)]
pub struct NativePrefsGuard {
    path: PathBuf,
    state: NativePrefsRead,
}

impl NativePrefsGuard {
    pub fn open(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            state: inspect_native_prefs(path),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn state(&self) -> &NativePrefsRead {
        &self.state
    }

    pub fn prefs(&self) -> Option<&NativePreferences> {
        self.state.loaded()
    }

    pub fn is_protected(&self) -> bool {
        self.state.is_protected()
    }

    pub fn protection_reason(&self) -> Option<&PrefsError> {
        self.state.protection_reason()
    }

    pub fn can_save(&self) -> bool {
        !self.is_protected()
    }

    /// Atomically save preferences unless the file was classified as protected.
    pub fn save(&self, prefs: &NativePreferences) -> Result<(), PrefsError> {
        if let NativePrefsRead::Protected { path, reason } = &self.state {
            return Err(PrefsError::WriteProtected {
                path: path.clone(),
                reason: reason.to_string(),
            });
        }
        save_native_prefs_atomic(&self.path, prefs)
    }

    /// Explicit recovery path: replace even a protected/corrupt file after the
    /// caller has obtained the user's explicit reset confirmation.
    pub fn reset_explicitly(&self, prefs: &NativePreferences) -> Result<(), PrefsError> {
        save_native_prefs_atomic(&self.path, prefs)
    }
}

fn read_limited(path: &Path) -> Result<Vec<u8>, PrefsError> {
    let meta = fs::metadata(path).map_err(|e| PrefsError::io(path, &e))?;
    if meta.len() > MAX_INPUT_BYTES as u64 {
        return Err(PrefsError::InputTooLarge {
            size: meta.len() as usize,
            limit: MAX_INPUT_BYTES,
        });
    }
    let bytes = fs::read(path).map_err(|e| PrefsError::io(path, &e))?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(PrefsError::InputTooLarge {
            size: bytes.len(),
            limit: MAX_INPUT_BYTES,
        });
    }
    Ok(bytes)
}

/// Load and strictly validate a native preferences file from `path`.
pub fn load_native_prefs(path: &Path) -> Result<NativePreferences, PrefsError> {
    let bytes = read_limited(path)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| PrefsError::invalid_format("native preferences file is not valid UTF-8"))?;
    NativePreferences::from_json(&text)
}

/// Replace `dest` with `tmp` atomically.
///
/// - Unix: `rename(2)` atomically replaces an existing destination.
/// - Windows: first tries `fs::rename` (MoveFileEx replace). If that fails
///   because the destination exists/locked, moves the existing destination to
///   a sibling `.bak-<pid>-<seq>` backup, renames `tmp` into place, removes the
///   backup on success, and restores the backup if the second rename fails.
fn replace_file(tmp: &Path, dest: &Path, seq: u64) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        let _ = seq;
        fs::rename(tmp, dest)
    }
    #[cfg(windows)]
    {
        match fs::rename(tmp, dest) {
            Ok(()) => Ok(()),
            Err(first_err) => {
                if !dest.exists() {
                    return Err(first_err);
                }
                let parent = dest
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let name = dest
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "prefs".to_string());
                let mut backup =
                    parent.join(format!(".{}.bak-{}-{}", name, std::process::id(), seq));
                let mut bump = 1u32;
                while backup.exists() && bump < 64 {
                    backup = parent.join(format!(
                        ".{}.bak-{}-{}-{}",
                        name,
                        std::process::id(),
                        seq,
                        bump
                    ));
                    bump += 1;
                }
                fs::rename(dest, &backup)?;
                match fs::rename(tmp, dest) {
                    Ok(()) => {
                        let _ = fs::remove_file(&backup);
                        Ok(())
                    }
                    Err(second_err) => {
                        let _ = fs::rename(&backup, dest);
                        Err(second_err)
                    }
                }
            }
        }
    }
}

/// Atomically write native preferences: validate + stable JSON -> temp file in
/// the same directory -> write + `sync_all` -> rename over destination (see
/// [`replace_file`] for the Windows replace policy). On any failure the temp
/// file is removed and the previous destination is left intact.
pub fn save_native_prefs_atomic(path: &Path, prefs: &NativePreferences) -> Result<(), PrefsError> {
    let json = prefs.to_json_pretty()?;
    let bytes = json.as_bytes();

    // Never replace directories/devices/symlinks with a preferences file.
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_file() {
            return Err(PrefsError::invalid_field(
                "path",
                "preferences destination exists and is not a regular file",
            ));
        }
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| PrefsError::io(parent, &e))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| PrefsError::invalid_field("path", "destination path has no file name"))?
        .to_string_lossy()
        .into_owned();

    let mut last_err: Option<std::io::Error> = None;
    let mut created_tmp: Option<std::path::PathBuf> = None;
    let mut seq = 0u64;
    for _ in 0..8 {
        seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{}.tmp-{}-{}", file_name, std::process::id(), seq));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(mut file) => {
                created_tmp = Some(tmp);
                let write_result = (|| -> std::io::Result<()> {
                    file.write_all(bytes)?;
                    file.sync_all()?;
                    Ok(())
                })();
                drop(file);
                if let Err(e) = write_result {
                    let _ = fs::remove_file(created_tmp.as_ref().unwrap());
                    return Err(PrefsError::io(path, &e));
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(PrefsError::io(path, &e)),
        }
    }
    let Some(tmp) = created_tmp else {
        let e = last_err.unwrap_or_else(|| std::io::Error::other("could not create temp file"));
        return Err(PrefsError::io(path, &e));
    };

    if let Err(e) = replace_file(&tmp, path, seq) {
        let _ = fs::remove_file(&tmp);
        return Err(PrefsError::io(path, &e));
    }

    // Best effort: persist the directory entry on Unix.
    #[cfg(unix)]
    {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Report produced by [`merge`] / [`merge_with_options`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MergeReport {
    /// Existing file was imported from the same legacy source fingerprint; nothing changed.
    pub same_source_noop: bool,
    /// Result differs from the existing preferences (and should be saved).
    pub changed: bool,
    pub added_groups: Vec<String>,
    pub added_pane_layouts: Vec<String>,
    pub added_shortcuts: Vec<String>,
    /// Existing fields / entries kept instead of being overwritten by incoming values.
    pub preserved_fields: Vec<String>,
    /// Auto-generated default scalar fields that were populated from the import
    /// (and recorded as explicit provenance in the merged result).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adopted_fields: Vec<String>,
}

/// Explicit merge options for callers that know which scalar fields the user
/// modified in the current session (including changes back to a default value
/// before provenance metadata was persisted). Kept separate from
/// [`ImportOptions`](crate::ImportOptions) so existing struct literals remain
/// source-compatible.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MergeOptions {
    /// Caller-declared user-modified scalar fields; treated as protected even
    /// when the current value equals the built-in default.
    pub explicit_fields: Vec<ScalarField>,
}

impl MergeOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_explicit_fields(fields: impl IntoIterator<Item = ScalarField>) -> Self {
        let mut options = Self::default();
        for field in fields {
            options.mark_explicit(field);
        }
        options
    }

    pub fn mark_explicit(&mut self, field: ScalarField) {
        if !self.explicit_fields.contains(&field) {
            self.explicit_fields.push(field);
        }
    }
}

fn merge_scalar<T: Clone + PartialEq>(
    existing: &T,
    incoming: &T,
    existing_explicit: bool,
    incoming_explicit: bool,
    field: ScalarField,
    report: &mut MergeReport,
) -> (T, bool) {
    if existing == incoming {
        // Equal value: adopt provenance only when incoming came from an actual
        // legacy field and existing had no explicit provenance yet.
        (existing.clone(), incoming_explicit && !existing_explicit)
    } else if existing_explicit {
        report.preserved_fields.push(field.key().to_string());
        (existing.clone(), false)
    } else {
        // Existing value is an untouched auto-generated default: let the valid
        // imported value fill it and record explicit provenance for the result.
        report.adopted_fields.push(field.key().to_string());
        (incoming.clone(), true)
    }
}

/// Merge `incoming` legacy-imported preferences into `existing` native preferences.
///
/// Rules:
/// - Same legacy source fingerprint (repeat import, even after user edits):
///   no-op, existing preferences are returned unchanged (idempotent).
/// - Different / absent source fingerprint:
///   - scalar fields (groupSel, density, filePanelWidth, settingsDialogSize,
///     closeAction): an existing field is preserved only when it is explicit
///     (recorded in `scalarProvenance.explicitFields`, passed via
///     [`MergeOptions::explicit_fields`], or different from the built-in
///     default). Untouched auto-generated defaults are filled from the import
///     and recorded as explicit provenance; conflicts with explicit fields are
///     listed in [`MergeReport::preserved_fields`].
///   - `groups` are unioned (existing order first, new incoming groups appended).
///   - `paneLayout.byProfile` and `shortcuts.custom` only fill entries/actions
///     that are missing in the existing file; existing entries win.
///   - metadata is filled only when absent in existing.
pub fn merge(
    existing: &NativePreferences,
    incoming: &NativePreferences,
) -> (NativePreferences, MergeReport) {
    merge_with_options(existing, incoming, &MergeOptions::default())
}

/// Provenance-aware variant of [`merge`] accepting caller-declared explicit
/// scalar fields (for edits made in-memory before being persisted).
pub fn merge_with_options(
    existing: &NativePreferences,
    incoming: &NativePreferences,
    options: &MergeOptions,
) -> (NativePreferences, MergeReport) {
    let same_source = match (&existing.migration, &incoming.migration) {
        (Some(a), Some(b)) => a.source_fingerprint == b.source_fingerprint,
        _ => false,
    };
    if same_source {
        return (
            existing.clone(),
            MergeReport {
                same_source_noop: true,
                changed: false,
                ..MergeReport::default()
            },
        );
    }

    let mut merged = existing.clone();
    let mut report = MergeReport::default();

    let before_groups = existing.groups.clone();
    merged.groups = combine_groups(&existing.groups, &incoming.groups);
    for group in &merged.groups {
        if !before_groups.contains(group) {
            report.added_groups.push(group.clone());
        }
    }

    for (profile_id, template) in &incoming.pane_layout.by_profile {
        match existing.pane_layout.by_profile.get(profile_id) {
            None => {
                merged
                    .pane_layout
                    .by_profile
                    .insert(profile_id.clone(), template.clone());
                report.added_pane_layouts.push(profile_id.clone());
            }
            Some(existing_template) if existing_template != template => {
                report
                    .preserved_fields
                    .push(format!("paneLayout.byProfile.{profile_id}"));
            }
            Some(_) => {}
        }
    }

    for (action_id, combo) in &incoming.shortcuts.custom {
        match existing.shortcuts.custom.get(action_id) {
            None => {
                merged
                    .shortcuts
                    .custom
                    .insert(action_id.clone(), combo.clone());
                report.added_shortcuts.push(action_id.clone());
            }
            Some(existing_combo) if existing_combo != combo => {
                report
                    .preserved_fields
                    .push(format!("shortcuts.custom.{action_id}"));
            }
            Some(_) => {}
        }
    }

    if existing.exported_at.is_none() {
        merged.exported_at = incoming.exported_at.clone();
    }
    if existing.source_version.is_none() {
        merged.source_version = incoming.source_version.clone();
    }
    if existing.legacy_gfx_renderer.is_none() {
        merged.legacy_gfx_renderer = incoming.legacy_gfx_renderer.clone();
    }
    if existing.migration.is_none() {
        merged.migration = incoming.migration.clone();
    }
    merged.schema_version = SCHEMA_VERSION;

    let existing_explicit = |field: ScalarField| {
        options.explicit_fields.contains(&field) || existing.is_scalar_explicit(field)
    };
    let incoming_explicit = |field: ScalarField| incoming.scalar_provenance_explicit(field);

    let (group_sel, mark) = merge_scalar(
        &existing.connections.group_sel,
        &incoming.connections.group_sel,
        existing_explicit(ScalarField::GroupSel),
        incoming_explicit(ScalarField::GroupSel),
        ScalarField::GroupSel,
        &mut report,
    );
    merged.connections.group_sel = group_sel;
    if mark {
        merged.mark_scalar_explicit(ScalarField::GroupSel);
    }

    let (density, mark) = merge_scalar(
        &existing.connections.density,
        &incoming.connections.density,
        existing_explicit(ScalarField::Density),
        incoming_explicit(ScalarField::Density),
        ScalarField::Density,
        &mut report,
    );
    merged.connections.density = density;
    if mark {
        merged.mark_scalar_explicit(ScalarField::Density);
    }

    let (width, mark) = merge_scalar(
        &existing.file_panel_width,
        &incoming.file_panel_width,
        existing_explicit(ScalarField::FilePanelWidth),
        incoming_explicit(ScalarField::FilePanelWidth),
        ScalarField::FilePanelWidth,
        &mut report,
    );
    merged.file_panel_width = width;
    if mark {
        merged.mark_scalar_explicit(ScalarField::FilePanelWidth);
    }

    let (dialog_size, mark) = merge_scalar(
        &existing.settings_dialog_size,
        &incoming.settings_dialog_size,
        existing_explicit(ScalarField::SettingsDialogSize),
        incoming_explicit(ScalarField::SettingsDialogSize),
        ScalarField::SettingsDialogSize,
        &mut report,
    );
    merged.settings_dialog_size = dialog_size;
    if mark {
        merged.mark_scalar_explicit(ScalarField::SettingsDialogSize);
    }

    let (close_action, mark) = merge_scalar(
        &existing.close_action,
        &incoming.close_action,
        existing_explicit(ScalarField::CloseAction),
        incoming_explicit(ScalarField::CloseAction),
        ScalarField::CloseAction,
        &mut report,
    );
    merged.close_action = close_action;
    if mark {
        merged.mark_scalar_explicit(ScalarField::CloseAction);
    }
    // Caller-declared explicit fields must survive the merge in persisted
    // provenance too, otherwise a later import without options would see a
    // default-valued choice as an untouched auto default.
    for field in &options.explicit_fields {
        merged.mark_scalar_explicit(*field);
    }

    if existing.legacy_gfx_renderer != incoming.legacy_gfx_renderer
        && merged.legacy_gfx_renderer != incoming.legacy_gfx_renderer
    {
        report
            .preserved_fields
            .push("legacyGfxRenderer".to_string());
    }

    report.changed = merged != *existing;
    (merged, report)
}

/// Report produced by [`migrate_file`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReport {
    pub source: String,
    pub destination: String,
    /// Whether the destination native preference file already existed.
    pub destination_existed: bool,
    pub merged_with_existing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge: Option<MergeReport>,
    /// Whether the resulting preferences differ from the destination (or dest was new).
    pub changed: bool,
    pub wrote_destination: bool,
    pub import: ImportReport,
    /// Final preferences stored (or kept) at destination.
    pub preferences: NativePreferences,
}

/// Migrate a legacy export JSON file to a native preferences file.
///
/// - Destination absent: imports and atomically writes it.
/// - Destination present: loads and merges with [`merge`]; repeat imports of
///   the same source are no-ops and later user edits are never overwritten.
/// - Any failure (bad source, corrupt destination, I/O) leaves source and
///   destination untouched.
pub fn migrate_file(source: &Path, destination: &Path) -> Result<MigrationReport, PrefsError> {
    migrate_file_with_options(source, destination, &ImportOptions::default())
}

/// [`migrate_file`] with explicit import options (platform / associated groups / workspace).
pub fn migrate_file_with_options(
    source: &Path,
    destination: &Path,
    options: &ImportOptions,
) -> Result<MigrationReport, PrefsError> {
    migrate_file_with_options_and_merge(source, destination, options, &MergeOptions::default())
}

/// Full-control variant: [`ImportOptions`] for parsing the legacy export plus
/// [`MergeOptions`] for caller-declared explicit scalar fields when merging into
/// an existing native preferences file.
pub fn migrate_file_with_options_and_merge(
    source: &Path,
    destination: &Path,
    options: &ImportOptions,
    merge_options: &MergeOptions,
) -> Result<MigrationReport, PrefsError> {
    let bytes = read_limited(source)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| PrefsError::invalid_format("legacy export file is not valid UTF-8"))?;
    let imported = import_from_legacy_json_with_options(&text, options)?;

    let destination_existed = destination.exists();
    if destination_existed {
        let existing = load_native_prefs(destination)?;
        let (merged, merge_report) =
            merge_with_options(&existing, &imported.preferences, merge_options);
        let changed = merge_report.changed;
        if changed {
            save_native_prefs_atomic(destination, &merged)?;
        }
        Ok(MigrationReport {
            source: source.display().to_string(),
            destination: destination.display().to_string(),
            destination_existed,
            merged_with_existing: true,
            merge: Some(merge_report),
            changed,
            wrote_destination: changed,
            import: imported.report,
            preferences: merged,
        })
    } else {
        let prefs = imported.preferences;
        save_native_prefs_atomic(destination, &prefs)?;
        Ok(MigrationReport {
            source: source.display().to_string(),
            destination: destination.display().to_string(),
            destination_existed: false,
            merged_with_existing: false,
            merge: None,
            changed: true,
            wrote_destination: true,
            import: imported.report,
            preferences: prefs,
        })
    }
}
