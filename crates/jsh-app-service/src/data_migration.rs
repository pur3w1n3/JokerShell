//! 安全数据迁移 / 一致性备份 API（无 UI，可独立验证）。
//!
//! 设计目标（对应 docs/13 §4 与 docs/11 数据交接）：
//! - 明确源目录与目标目录；不隐式触碰用户真实数据目录（自动发现由调用方显式开启）。
//! - 迁移前生成计划并检测冲突，冲突策略必须显式选择（失败 / 跳过已有 / 覆盖）。
//! - SQLite 使用在线 backup API 生成一致性单文件备份，不直接热拷 `-wal`/`-shm`。
//! - 所有条目先写入目标目录内的暂存目录，逐项校验（SQLite integrity_check +
//!   逻辑摘要 + 文件 SHA-256）后再原子切换；任一步失败回滚，源目录只读不改。
//! - 成功后原子写入迁移标记（记录来源、条目哈希、日志目录与可回滚备份位置）。
//! - 旧审计日志可能在程序旁 `logs/`，服务默认使用 `<data_dir>/logs`；计划与标记
//!   会明确记录源/目标日志位置，并可选迁移日志目录。

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 成功迁移后写入目标目录的标记文件（原子替换写入）。
pub const MIGRATION_MARKER_FILE: &str = ".jokershell-migration.json";
/// 迁移期间的独占锁文件（目标目录内，进程退出/正常结束删除）。
pub const MIGRATION_LOCK_FILE: &str = ".jokershell-migration.lock";
const MARKER_SCHEMA_VERSION: u32 = 1;
const COPY_CHUNK: usize = 128 * 1024;
/// 迁移标记文件大小上限（防止超大/异常文件耗尽内存）。
const MAX_MARKER_BYTES: u64 = 1024 * 1024;

/// 目标已存在条目时的显式策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum MigrationConflictPolicy {
    /// 默认：任何目标冲突都中止，不改动目标。
    #[default]
    Fail,
    /// 仅允许跳过与数据库/密钥/主机配置无关的独立条目（当前仅 `logs`）。
    /// 数据库、vault.key、known_hosts、layout/window-state、sessions 及目标中
    /// 源不存在的关联条目发生冲突时仍直接失败，避免产生混合数据。
    SkipExisting,
    /// 显式覆盖：把目标已有条目（含目标中源不存在的关联条目）移入回滚备份目录后替换/清理，
    /// 成功后保留备份目录。
    Overwrite,
}

/// 迁移选项。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DataMigrationOptions {
    pub conflict_policy: MigrationConflictPolicy,
    /// 是否把源日志目录（`<source>/logs`，或便携布局下程序旁 `logs/`）迁移到 `<target>/logs`。
    pub include_logs: bool,
    /// 目标已有完成标记时是否强制重新执行（默认幂等返回 alreadyCompleted）。
    pub force_rerun: bool,
}

impl Default for DataMigrationOptions {
    fn default() -> Self {
        Self {
            conflict_policy: MigrationConflictPolicy::Fail,
            include_logs: false,
            force_rerun: false,
        }
    }
}

/// 迁移错误（全部可展示，不静默成功）。
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("源目录不存在: {0}")]
    SourceMissing(String),
    #[error("源目录没有可迁移的数据库（jokershell.db / jockershell.db）: {0}")]
    NoDatabase(String),
    #[error("目标路径不可用: {0}")]
    TargetInvalid(String),
    #[error("已有迁移正在进行（锁文件存在）: {0}")]
    Locked(String),
    #[error("目标存在冲突（{0}），请显式选择覆盖（Overwrite）或清理目标后再迁移")]
    Conflict(String),
    #[error("SQLite 一致性备份失败: {0}")]
    Database(String),
    #[error("迁移校验失败: {0}")]
    Verification(String),
    #[error("迁移 I/O 失败: {0}")]
    Io(String),
}

impl From<std::io::Error> for MigrationError {
    fn from(e: std::io::Error) -> Self {
        MigrationError::Io(e.to_string())
    }
}

/// 计划中的一个迁移条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationItem {
    /// 目标目录内使用的名称（数据库统一为 jokershell.db）。
    pub name: String,
    /// database / file / directory
    pub kind: String,
    pub source: String,
    pub target: String,
    pub size: u64,
    pub files: u64,
    pub exists_in_target: bool,
}

fn default_source_exists() -> bool {
    true
}

/// 冲突条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationConflict {
    pub name: String,
    pub kind: String,
    /// 源条目不存在的目标残留关联条目（stale target）该字段为 false 且 source 为空。
    pub source: String,
    pub target: String,
    pub source_size: u64,
    pub target_size: u64,
    pub target_kind: String,
    #[serde(default = "default_source_exists")]
    pub source_exists: bool,
}

/// 与数据库/凭证/布局强关联的条目：冲突时禁止 SkipExisting，避免混合数据。
fn is_coupled_migration_item(name: &str) -> bool {
    matches!(
        name,
        "jokershell.db"
            | "jokershell.db-wal"
            | "jokershell.db-shm"
            | "jockershell.db"
            | "jockershell.db-wal"
            | "jockershell.db-shm"
            | "known_hosts"
            | "vault.key"
            | "layout.json"
            | "window-state.json"
            | "sessions"
    )
}

/// 目标目录中属于关联组、但源目录不存在的残留条目（防止迁入新 DB 后保留旧密钥/配置）。
const COUPLED_TARGET_ENTRIES: &[(&str, &str)] = &[
    ("jokershell.db", "database"),
    ("jokershell.db-wal", "file"),
    ("jokershell.db-shm", "file"),
    ("jockershell.db", "database"),
    ("jockershell.db-wal", "file"),
    ("jockershell.db-shm", "file"),
    ("known_hosts", "file"),
    ("vault.key", "file"),
    ("layout.json", "file"),
    ("window-state.json", "file"),
    ("sessions", "directory"),
];

/// 迁移计划（供桌面展示来源、条目数、冲突与日志位置）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationPlan {
    pub source: String,
    pub target: String,
    pub items: Vec<MigrationItem>,
    pub conflicts: Vec<MigrationConflict>,
    pub source_logs_dir: Option<String>,
    pub legacy_audit_logs_dir: Option<String>,
    pub target_logs_dir: String,
    pub database_name: Option<String>,
    pub existing_marker: Option<MigrationMarker>,
    pub already_completed: bool,
}

/// 单个已迁移条目记录（写入标记与报告）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationItemRecord {
    pub name: String,
    pub kind: String,
    pub target: String,
    pub size: u64,
    pub sha256: String,
    /// migrated / overwritten
    pub status: String,
}

/// 原子写入目标目录的迁移标记。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationMarker {
    pub schema_version: u32,
    /// completed / completed_with_skips
    pub status: String,
    pub source: String,
    pub target: String,
    pub database_name: Option<String>,
    pub started_at: String,
    pub completed_at: String,
    pub items: Vec<MigrationItemRecord>,
    pub skipped: Vec<MigrationConflict>,
    pub source_logs_dir: Option<String>,
    pub legacy_audit_logs_dir: Option<String>,
    pub target_logs_dir: String,
    pub rollback_backup_dir: Option<String>,
    pub warnings: Vec<String>,
}

/// 迁移执行报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReport {
    /// completed / completed_with_skips / already_completed / skipped_all
    pub status: String,
    pub source: String,
    pub target: String,
    pub items: Vec<MigrationItemRecord>,
    pub skipped: Vec<MigrationConflict>,
    pub conflicts: Vec<MigrationConflict>,
    pub source_logs_dir: Option<String>,
    pub legacy_audit_logs_dir: Option<String>,
    pub target_logs_dir: String,
    pub marker_path: String,
    pub rollback_backup_dir: Option<String>,
    pub warnings: Vec<String>,
    pub marker: Option<MigrationMarker>,
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn now_unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{nanos}-{:016x}",
        std::process::id(),
        rand::random::<u64>()
    )
}

/// 以 0700 创建单个新目录（已存在则失败，不静默复用）。
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)
    }
}

/// 递归创建私有目录（已存在目录不改其既有内容；Unix 新建目录 0700）。
fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)?;
    }
    Ok(())
}

/// 是否为真实目录（不跟随符号链接）。
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
}

/// 规范化路径用于重叠检测：存在则 canonicalize；不存在则规范化最近存在祖先再拼回后缀。
fn normalize_for_compare(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = fs::canonicalize(path) {
        return Some(canon);
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut existing = abs.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.as_os_str().is_empty() && !existing.exists() {
        let Some(name) = existing.file_name().map(|n| n.to_os_string()) else {
            break;
        };
        tail.push(name);
        if !existing.pop() {
            break;
        }
    }
    let base = fs::canonicalize(&existing).ok()?;
    let mut out = base;
    for name in tail.into_iter().rev() {
        out.push(name);
    }
    Some(out)
}

/// 拒绝迁移源与目标重叠（相同、目标位于源内或源位于目标内）。
fn validate_source_target(source: &Path, target: &Path) -> Result<(), MigrationError> {
    let src = normalize_for_compare(source)
        .ok_or_else(|| MigrationError::TargetInvalid(path_string(source)))?;
    let tgt = normalize_for_compare(target)
        .ok_or_else(|| MigrationError::TargetInvalid(path_string(target)))?;
    if tgt == src || tgt.starts_with(&src) || src.starts_with(&tgt) {
        return Err(MigrationError::TargetInvalid(format!(
            "源目录与目标目录重叠（源={}，目标={}），拒绝迁移",
            path_string(source),
            path_string(target)
        )));
    }
    Ok(())
}

/// 自动发现旧数据目录的候选列表（纯函数，便于测试注入）。
///
/// 覆盖：显式环境变量 `JSH_LEGACY_DATA_DIR`、历史 LocalAppData 目录
/// `JokerShell` / `JockerShell`、以及可执行文件旁便携目录 `data/`。
/// 自动排除与目标相同的目录，去重后按优先级返回。
pub fn legacy_data_dirs_from(
    explicit_env: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    exe_dir: Option<PathBuf>,
    target: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(p) = explicit_env {
        candidates.push(p);
    }
    if let Some(base) = local_app_data {
        candidates.push(base.join("JokerShell"));
        candidates.push(base.join("JockerShell"));
    }
    if let Some(dir) = exe_dir {
        candidates.push(dir.join("data"));
    }
    let target_canon = target.and_then(|p| fs::canonicalize(p).ok());
    let mut out: Vec<PathBuf> = Vec::new();
    for cand in candidates {
        if target.is_some_and(|t| t == cand.as_path()) {
            continue;
        }
        if let (Some(tc), Ok(cc)) = (&target_canon, fs::canonicalize(&cand)) {
            if &cc == tc {
                continue;
            }
        }
        if !out.iter().any(|p| p == &cand) {
            out.push(cand);
        }
    }
    out
}

/// 使用当前进程环境与可执行文件位置发现旧数据目录。
pub fn legacy_data_dirs(target: Option<&Path>) -> Vec<PathBuf> {
    let explicit_env = std::env::var_os("JSH_LEGACY_DATA_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    legacy_data_dirs_from(explicit_env, local_app_data, exe_dir, target)
}

fn find_source_database(source: &Path) -> Option<(String, PathBuf)> {
    for name in ["jokershell.db", "jockershell.db"] {
        let p = source.join(name);
        if p.is_file() {
            return Some((name.to_string(), p));
        }
    }
    None
}

fn is_portable_data_dir(source: &Path) -> bool {
    source
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("data"))
}

fn logs_dirs(source: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let own = source.join("logs");
    // 不跟随符号链接目录：符号链接源目录跳过（nil）。
    let own = is_real_dir(&own).then_some(own);
    let sibling = if is_portable_data_dir(source) {
        source
            .parent()
            .map(|p| p.join("logs"))
            .filter(|p| is_real_dir(p))
    } else {
        None
    };
    let source_logs = own.clone().or_else(|| sibling.clone());
    (source_logs, sibling)
}

fn dir_stats(dir: &Path) -> Result<(u64, u64), MigrationError> {
    // 根目录本身是符号链接/非目录时不跟随，按空统计处理。
    let root_meta = fs::symlink_metadata(dir)?;
    if !root_meta.file_type().is_dir() {
        return Ok((0, 0));
    }
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in fs::read_dir(&cur)? {
            let entry = entry?;
            let meta = fs::symlink_metadata(entry.path())?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                files += 1;
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    Ok((bytes, files))
}

fn target_kind_of(path: &Path) -> Option<(String, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        Some(("symlink".to_string(), meta.len()))
    } else if ft.is_dir() {
        let (bytes, _) = dir_stats(path).unwrap_or((0, 0));
        Some(("directory".to_string(), bytes))
    } else {
        Some(("file".to_string(), meta.len()))
    }
}

fn read_marker(target: &Path) -> Result<Option<MigrationMarker>, MigrationError> {
    let path = target.join(MIGRATION_MARKER_FILE);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MigrationError::Verification(
                    "迁移标记不能是符号链接".to_string(),
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(MigrationError::Verification(format!(
                "检查迁移标记失败: {e}"
            )))
        }
    }
    let file = File::open(&path)
        .map_err(|e| MigrationError::Verification(format!("读取迁移标记失败: {e}")))?;
    let len = file
        .metadata()
        .map_err(|e| MigrationError::Verification(format!("读取迁移标记失败: {e}")))?
        .len();
    if len > MAX_MARKER_BYTES {
        return Err(MigrationError::Verification(format!(
            "迁移标记过大（{len} 字节，上限 {MAX_MARKER_BYTES} 字节）"
        )));
    }
    let mut raw = String::new();
    let mut limited = file.take(MAX_MARKER_BYTES + 1);
    limited
        .read_to_string(&mut raw)
        .map_err(|e| MigrationError::Verification(format!("读取迁移标记失败: {e}")))?;
    if raw.len() as u64 > MAX_MARKER_BYTES {
        return Err(MigrationError::Verification(format!(
            "迁移标记过大（上限 {MAX_MARKER_BYTES} 字节）"
        )));
    }
    let marker: MigrationMarker = serde_json::from_str(&raw)
        .map_err(|e| MigrationError::Verification(format!("解析迁移标记失败: {e}")))?;
    Ok(Some(marker))
}

/// 生成迁移计划（默认选项）。
pub fn plan_data_migration(source: &Path, target: &Path) -> Result<MigrationPlan, MigrationError> {
    plan_data_migration_with_options(source, target, &DataMigrationOptions::default())
}

/// 生成迁移计划：列出条目、冲突、日志位置与已有标记，不修改任何文件。
pub fn plan_data_migration_with_options(
    source: &Path,
    target: &Path,
    options: &DataMigrationOptions,
) -> Result<MigrationPlan, MigrationError> {
    if !source.is_dir() {
        return Err(MigrationError::SourceMissing(path_string(source)));
    }
    if target.exists() && !target.is_dir() {
        return Err(MigrationError::TargetInvalid(path_string(target)));
    }
    validate_source_target(source, target)?;
    let Some((db_name, db_path)) = find_source_database(source) else {
        return Err(MigrationError::NoDatabase(path_string(source)));
    };
    let (source_logs, legacy_audit_logs) = logs_dirs(source);
    let mut items: Vec<MigrationItem> = Vec::new();
    // 数据库统一落到目标 jokershell.db（兼容旧 jockershell.db 命名）。
    let db_target = target.join("jokershell.db");
    items.push(MigrationItem {
        name: "jokershell.db".to_string(),
        kind: "database".to_string(),
        source: path_string(&db_path),
        target: path_string(&db_target),
        size: fs::metadata(&db_path)?.len(),
        files: 1,
        exists_in_target: fs::symlink_metadata(&db_target).is_ok(),
    });
    for (name, kind) in [
        ("known_hosts", "file"),
        ("vault.key", "file"),
        ("layout.json", "file"),
        ("window-state.json", "file"),
    ] {
        let src = source.join(name);
        let meta = match fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let target_path = target.join(name);
        items.push(MigrationItem {
            name: name.to_string(),
            kind: kind.to_string(),
            source: path_string(&src),
            target: path_string(&target_path),
            size: meta.len(),
            files: 1,
            exists_in_target: fs::symlink_metadata(&target_path).is_ok(),
        });
    }
    let sessions = source.join("sessions");
    // 不跟随符号链接：源 sessions 若为符号链接则跳过（不迁移链接指向的外部目录）。
    if is_real_dir(&sessions) {
        let (bytes, files) = dir_stats(&sessions)?;
        let target_path = target.join("sessions");
        items.push(MigrationItem {
            name: "sessions".to_string(),
            kind: "directory".to_string(),
            source: path_string(&sessions),
            target: path_string(&target_path),
            size: bytes,
            files,
            exists_in_target: fs::symlink_metadata(&target_path).is_ok(),
        });
    }
    if options.include_logs {
        if let Some(logs) = &source_logs {
            let (bytes, files) = dir_stats(logs)?;
            let target_path = target.join("logs");
            items.push(MigrationItem {
                name: "logs".to_string(),
                kind: "directory".to_string(),
                source: path_string(logs),
                target: path_string(&target_path),
                size: bytes,
                files,
                exists_in_target: fs::symlink_metadata(&target_path).is_ok(),
            });
        }
    }
    let mut conflicts = Vec::new();
    for item in &items {
        if !item.exists_in_target {
            continue;
        }
        let target_path = PathBuf::from(&item.target);
        let (target_kind, target_size) =
            target_kind_of(&target_path).unwrap_or(("file".to_string(), 0));
        conflicts.push(MigrationConflict {
            name: item.name.clone(),
            kind: item.kind.clone(),
            source: item.source.clone(),
            target: item.target.clone(),
            source_size: item.size,
            target_size,
            target_kind,
            source_exists: true,
        });
    }
    // 目标目录中源不存在的关联残留条目也必须视为冲突：
    // 否则迁入源 DB 后会与旧 vault.key/known_hosts/layout 等混合。
    for (name, kind) in COUPLED_TARGET_ENTRIES {
        if items.iter().any(|i| i.name == *name) {
            continue;
        }
        let target_path = target.join(name);
        if fs::symlink_metadata(&target_path).is_err() {
            continue;
        }
        let (target_kind, target_size) =
            target_kind_of(&target_path).unwrap_or(("file".to_string(), 0));
        conflicts.push(MigrationConflict {
            name: (*name).to_string(),
            kind: (*kind).to_string(),
            source: String::new(),
            target: path_string(&target_path),
            source_size: 0,
            target_size,
            target_kind,
            source_exists: false,
        });
    }
    let existing_marker = read_marker(target)?;
    let already_completed = existing_marker.as_ref().is_some_and(|m| {
        matches!(m.status.as_str(), "completed" | "completed_with_skips") && !options.force_rerun
    });
    Ok(MigrationPlan {
        source: path_string(source),
        target: path_string(target),
        items,
        conflicts,
        source_logs_dir: source_logs.as_deref().map(path_string),
        legacy_audit_logs_dir: legacy_audit_logs.as_deref().map(path_string),
        target_logs_dir: path_string(&target.join("logs")),
        database_name: Some(db_name),
        existing_marker,
        already_completed,
    })
}

fn open_sqlite_read_only(path: &Path) -> Result<Connection, MigrationError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| MigrationError::Database(format!("只读打开源数据库失败: {e}")))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    Ok(conn)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DbSummary {
    user_version: i64,
    integrity_ok: bool,
    profiles: Option<i64>,
    config: Option<i64>,
}

fn table_count(conn: &Connection, table: &str) -> Result<Option<i64>, MigrationError> {
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            [table],
            |r| r.get(0),
        )
        .map_err(|e| MigrationError::Database(format!("检查表 {table} 失败: {e}")))?;
    if exists == 0 {
        return Ok(None);
    }
    let sql = format!("SELECT COUNT(*) FROM \"{table}\"");
    let count: i64 = conn
        .query_row(&sql, [], |r| r.get(0))
        .map_err(|e| MigrationError::Database(format!("统计表 {table} 失败: {e}")))?;
    Ok(Some(count))
}

fn read_db_summary(conn: &Connection) -> Result<DbSummary, MigrationError> {
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| MigrationError::Database(format!("读取 schema 版本失败: {e}")))?;
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| MigrationError::Database(format!("SQLite integrity_check 失败: {e}")))?;
    let integrity_ok = integrity.trim().eq_ignore_ascii_case("ok");
    if !integrity_ok {
        return Err(MigrationError::Verification(format!(
            "SQLite integrity_check 未通过: {integrity}"
        )));
    }
    let profiles = table_count(conn, "profiles")?;
    let config = table_count(conn, "config")?;
    Ok(DbSummary {
        user_version,
        integrity_ok,
        profiles,
        config,
    })
}

/// SQLite 一致性备份：优先只读打开源库并用在线 backup API；
/// 若源库带 WAL 但只读连接无法建立（缺少 shm），先在暂存目录内复制
/// db/wal/shm 快照并恢复后做一致性备份（最终目标仍是单文件备份，不直接热拷 WAL）。
fn backup_sqlite_consistent(
    src: &Path,
    dst: &Path,
    scratch_dir: &Path,
) -> Result<DbSummary, MigrationError> {
    if let Ok(conn) = open_sqlite_read_only(src) {
        let summary = read_db_summary(&conn)?;
        conn.backup("main", dst, None::<fn(rusqlite::backup::Progress)>)
            .map_err(|e| MigrationError::Database(format!("SQLite 在线备份失败: {e}")))?;
        return Ok(summary);
    }
    // 回退：仅在临时暂存目录操作副本，源目录保持只读不改。
    let snapshot_dir = scratch_dir.join("source-snapshot");
    fs::create_dir_all(&snapshot_dir)?;
    let snap_db = snapshot_dir.join("source.db");
    fs::copy(src, &snap_db)?;
    for suffix in ["-wal", "-shm"] {
        let mut os = src.as_os_str().to_os_string();
        os.push(suffix);
        let side = PathBuf::from(os);
        if side.is_file() {
            let mut dst_os = snap_db.as_os_str().to_os_string();
            dst_os.push(suffix);
            fs::copy(&side, PathBuf::from(dst_os))?;
        }
    }
    let conn = Connection::open(&snap_db)
        .map_err(|e| MigrationError::Database(format!("打开源库快照失败: {e}")))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let summary = read_db_summary(&conn)?;
    conn.backup("main", dst, None::<fn(rusqlite::backup::Progress)>)
        .map_err(|e| MigrationError::Database(format!("SQLite 快照备份失败: {e}")))?;
    drop(conn);
    let _ = fs::remove_dir_all(&snapshot_dir);
    Ok(summary)
}

fn verify_sqlite_backup(path: &Path, expected: &DbSummary) -> Result<(), MigrationError> {
    let conn = open_sqlite_read_only(path)
        .map_err(|e| MigrationError::Verification(format!("无法打开备份数据库校验: {e}")))?;
    let actual = read_db_summary(&conn)?;
    if &actual != expected {
        return Err(MigrationError::Verification(format!(
            "备份数据库逻辑摘要不一致: 源={expected:?} 目标={actual:?}"
        )));
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, MigrationError> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; COPY_CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn copy_file_verified(src: &Path, dst: &Path) -> Result<(u64, String), MigrationError> {
    if let Some(parent) = dst.parent() {
        create_private_dir_all(parent)?;
    }
    let mut input = File::open(src)?;
    // Unix 上创建瞬间即 0600，避免敏感迁移文件（数据库/vault.key 等）出现可读窗口。
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut output = opts.open(dst)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 已存在文件/umask 影响下也立即收紧到 0600 再写内容。
        fs::set_permissions(dst, fs::Permissions::from_mode(0o600))?;
    }
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; COPY_CHUNK];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    output.sync_all()?;
    drop(output);
    let expected = format!("{:x}", hasher.finalize());
    let written = sha256_file(dst)?;
    if written != expected {
        return Err(MigrationError::Verification(format!(
            "复制文件校验失败（{}）：写入内容与源不一致",
            path_string(dst)
        )));
    }
    Ok((total, expected))
}

fn copy_dir_verified(
    src: &Path,
    dst: &Path,
) -> Result<(u64, u64, String, Vec<String>), MigrationError> {
    // 源目录自身若是符号链接或非普通目录，拒绝跟随以防迁移外部目录。
    let root_meta = fs::symlink_metadata(src)?;
    if !root_meta.file_type().is_dir() {
        return Err(MigrationError::Verification(format!(
            "迁移目录源不是普通目录（拒绝跟随符号链接）: {}",
            path_string(src)
        )));
    }
    create_private_dir_all(dst)?;
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut warnings = Vec::new();
    let mut stack = vec![(src.to_path_buf(), String::new())];
    while let Some((cur, rel_base)) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&cur)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if rel_base.is_empty() {
                name.clone()
            } else {
                format!("{rel_base}/{name}")
            };
            let meta = fs::symlink_metadata(entry.path())?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                warnings.push(format!(
                    "跳过符号链接（不跟随）: {}",
                    path_string(&entry.path())
                ));
            } else if ft.is_dir() {
                dirs.push((rel.clone(), entry.path()));
                stack.push((entry.path(), rel));
            } else if ft.is_file() {
                files.push((rel, entry.path()));
            } else {
                warnings.push(format!("跳过特殊文件: {}", path_string(&entry.path())));
            }
        }
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, _) in &dirs {
        create_private_dir_all(&dst.join(rel))?;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut digest = Sha256::new();
    let mut total_bytes = 0u64;
    for (rel, src_path) in &files {
        let dst_path = dst.join(rel);
        let (size, hash) = copy_file_verified(src_path, &dst_path)?;
        total_bytes = total_bytes.saturating_add(size);
        digest.update(rel.as_bytes());
        digest.update([0u8]);
        digest.update(hash.as_bytes());
        digest.update([0u8]);
    }
    Ok((
        total_bytes,
        files.len() as u64,
        format!("{:x}", digest.finalize()),
        warnings,
    ))
}

fn set_private_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), MigrationError> {
    let parent = path
        .parent()
        .ok_or_else(|| MigrationError::Io("标记文件缺少父目录".into()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("marker");
    let tmp = parent.join(format!(".{file_name}.tmp-{}", now_unique()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(MigrationError::Io(format!("写入临时标记失败: {e}")));
    }
    set_private_permissions(&tmp);
    if let Err(first) = fs::rename(&tmp, path) {
        // Windows 上 rename 不能覆盖已存在的目标标记：先删除旧标记再重命名。
        if path.exists() {
            if let Err(remove_err) = fs::remove_file(path) {
                let _ = fs::remove_file(&tmp);
                return Err(MigrationError::Io(format!(
                    "替换迁移标记失败: {first}; 删除旧标记失败: {remove_err}"
                )));
            }
            fs::rename(&tmp, path).map_err(|e| {
                let _ = fs::remove_file(&tmp);
                MigrationError::Io(format!("替换迁移标记失败: {e}"))
            })?;
        } else {
            let _ = fs::remove_file(&tmp);
            return Err(MigrationError::Io(format!("写入迁移标记失败: {first}")));
        }
    }
    Ok(())
}

struct MigrationLock {
    path: PathBuf,
    token: String,
}

impl Drop for MigrationLock {
    fn drop(&mut self) {
        // 只删除仍属于本次持有的锁，避免误删已被判定过期后重建的新锁。
        if let Ok(content) = fs::read_to_string(&self.path) {
            if content.contains(&self.token) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// 超过该年龄的迁移锁按过期处理（同时结合 PID 存活判断）。
const MIGRATION_LOCK_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    let mut sys = sysinfo::System::new();
    let target = sysinfo::Pid::from_u32(pid);
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
    sys.process(target).is_some()
}

/// 判断已有迁移锁是否来自已崩溃/过期的进程。
/// - 锁内 PID 已不存在 → 立即判为过期；
/// - 锁时间戳/文件 mtime 超过 `MIGRATION_LOCK_MAX_AGE` → 判为过期；
/// - 无法解析且仍新鲜的锁保守视为“迁移进行中”，避免误删活动迁移。
fn migration_lock_is_stale(path: &Path) -> bool {
    let content = fs::read_to_string(path).unwrap_or_default();
    let mut pid: Option<u32> = None;
    let mut started: Option<chrono::DateTime<chrono::Utc>> = None;
    for token in content.split_whitespace() {
        if let Some(v) = token.strip_prefix("pid=") {
            pid = v.parse::<u32>().ok();
        } else if let Some(v) = token.strip_prefix("started=") {
            started = chrono::DateTime::parse_from_rfc3339(v)
                .ok()
                .map(|d| d.with_timezone(&chrono::Utc));
        }
    }
    let age = started
        .map(|s| {
            chrono::Utc::now()
                .signed_duration_since(s)
                .to_std()
                .unwrap_or(Duration::ZERO)
        })
        .or_else(|| {
            fs::metadata(path)
                .ok()?
                .modified()
                .ok()?
                .elapsed()
                .ok()
        });
    if let Some(age) = age {
        if age > MIGRATION_LOCK_MAX_AGE {
            return true;
        }
    }
    match pid {
        Some(p) => !process_alive(p),
        None => false,
    }
}

fn acquire_migration_lock(target: &Path) -> Result<MigrationLock, MigrationError> {
    let path = target.join(MIGRATION_LOCK_FILE);
    let token = format!("{}-{}", std::process::id(), now_unique());
    for _ in 0..3 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                let _ = writeln!(
                    f,
                    "pid={} started={} token={}",
                    std::process::id(),
                    chrono::Local::now().to_rfc3339(),
                    token
                );
                let _ = f.sync_all();
                return Ok(MigrationLock { path, token });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if migration_lock_is_stale(&path) {
                    tracing::warn!(
                        "发现过期迁移锁（{}），清理后重试获取",
                        path_string(&path)
                    );
                    match fs::remove_file(&path) {
                        Ok(()) => continue,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => {
                            return Err(MigrationError::Io(format!(
                                "清理过期迁移锁失败（{}）: {e}",
                                path_string(&path)
                            )))
                        }
                    }
                }
                return Err(MigrationError::Locked(path_string(&path)));
            }
            Err(e) => return Err(MigrationError::Io(format!("创建迁移锁失败: {e}"))),
        }
    }
    Err(MigrationError::Locked(path_string(&path)))
}

/// 持有迁移锁后清理历史崩溃遗留的暂存目录（只删目录、不跟随符号链接）。
/// 由于已独占迁移锁，此时不存在活动的迁移，删除是安全的。
fn cleanup_abandoned_staging_dirs(target: &Path) {
    let Ok(entries) = fs::read_dir(target) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(".jokershell-migration-staging-") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => tracing::debug!("已清理遗留迁移暂存目录: {}", path_string(&path)),
            Err(e) => tracing::warn!(
                "清理遗留迁移暂存目录失败（{}）: {e}",
                path_string(&path)
            ),
        }
    }
}

struct StagingGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[derive(Debug, Clone)]
struct StagedItem {
    name: String,
    kind: String,
    staged: PathBuf,
    target: PathBuf,
    size: u64,
    sha256: String,
}

fn remove_path(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

/// 已提交条目的回滚句柄：在迁移标记原子写入失败时恢复目标原状。
#[derive(Debug)]
struct CommitUndo {
    placed_new: Vec<PathBuf>,
    moved_originals: Vec<(PathBuf, PathBuf)>,
    backup_dir: PathBuf,
    backup_used: bool,
}

impl CommitUndo {
    fn rollback(&self) {
        for p in self.placed_new.iter().rev() {
            remove_path(p);
        }
        for (orig, backup) in self.moved_originals.iter().rev() {
            let _ = fs::rename(backup, orig);
        }
        if self.backup_used {
            let _ = fs::remove_dir_all(&self.backup_dir);
        }
    }
}

/// 把已校验的暂存条目切换到目标目录；任何一步失败都回滚已切换条目与已移走的原目标。
/// `stale_targets` 为 Overwrite 策略下需要备份并移出目标目录的关联残留条目（源中不存在）。
fn commit_staged_items(
    items: &[StagedItem],
    stale_targets: &[PathBuf],
    policy: MigrationConflictPolicy,
    backup_dir: &Path,
) -> Result<
    (
        Vec<MigrationItemRecord>,
        Vec<MigrationConflict>,
        Option<PathBuf>,
        CommitUndo,
    ),
    MigrationError,
> {
    let mut records: Vec<MigrationItemRecord> = Vec::new();
    let mut skipped: Vec<MigrationConflict> = Vec::new();
    let mut moved_originals: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut placed_new: Vec<PathBuf> = Vec::new();
    let mut backup_used = false;

    let result: Result<(), MigrationError> = (|| {
        // 先备份并移走目标中源不存在的关联残留条目，确保覆盖后目标整组与源一致。
        for stale in stale_targets {
            if fs::symlink_metadata(stale).is_err() {
                continue;
            }
            if !backup_used {
                create_private_dir(backup_dir)?;
                backup_used = true;
            }
            let name = stale.file_name().map(|n| n.to_os_string()).ok_or_else(|| {
                MigrationError::Io(format!("非法残留条目路径: {}", stale.display()))
            })?;
            let backup_path = backup_dir.join(name);
            fs::rename(stale, &backup_path)?;
            moved_originals.push((stale.clone(), backup_path));
        }
        for item in items {
            let target_exists = fs::symlink_metadata(&item.target).is_ok();
            let mut overwritten = false;
            if target_exists {
                match policy {
                    MigrationConflictPolicy::Fail => {
                        return Err(MigrationError::Conflict(item.name.clone()));
                    }
                    MigrationConflictPolicy::SkipExisting => {
                        let (target_kind, target_size) =
                            target_kind_of(&item.target).unwrap_or(("file".to_string(), 0));
                        skipped.push(MigrationConflict {
                            name: item.name.clone(),
                            kind: item.kind.clone(),
                            source: path_string(&item.staged),
                            target: path_string(&item.target),
                            source_size: item.size,
                            target_size,
                            target_kind,
                            source_exists: true,
                        });
                        continue;
                    }
                    MigrationConflictPolicy::Overwrite => {
                        if !backup_used {
                            create_private_dir(backup_dir)?;
                            backup_used = true;
                        }
                        let backup_path = backup_dir.join(&item.name);
                        fs::rename(&item.target, &backup_path)?;
                        moved_originals.push((item.target.clone(), backup_path));
                        overwritten = true;
                    }
                }
            }
            if let Some(parent) = item.target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&item.staged, &item.target)?;
            placed_new.push(item.target.clone());
            records.push(MigrationItemRecord {
                name: item.name.clone(),
                kind: item.kind.clone(),
                target: path_string(&item.target),
                size: item.size,
                sha256: item.sha256.clone(),
                status: if overwritten {
                    "overwritten"
                } else {
                    "migrated"
                }
                .to_string(),
            });
        }
        Ok(())
    })();

    let undo = CommitUndo {
        placed_new,
        moved_originals,
        backup_dir: backup_dir.to_path_buf(),
        backup_used,
    };
    if let Err(e) = result {
        undo.rollback();
        return Err(e);
    }
    let backup = undo.backup_used.then(|| undo.backup_dir.clone());
    Ok((records, skipped, backup, undo))
}

fn conflict_names(conflicts: &[MigrationConflict]) -> String {
    conflicts
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// 执行安全迁移：计划 → 一致性备份到暂存 → 校验 → 原子切换/失败回滚 → 原子写标记。
pub fn execute_data_migration(
    source: &Path,
    target: &Path,
    options: DataMigrationOptions,
) -> Result<MigrationReport, MigrationError> {
    if !source.is_dir() {
        return Err(MigrationError::SourceMissing(path_string(source)));
    }
    if target.exists() && !target.is_dir() {
        return Err(MigrationError::TargetInvalid(path_string(target)));
    }
    // 拒绝源/目标重叠：目标位于源内（或相同/源位于目标内）会污染源或反复迁移自身。
    validate_source_target(source, target)?;
    let target_existed = target.exists();
    if !target_existed {
        create_private_dir_all(target)?;
    }
    let result = execute_data_migration_inner(source, target, &options);
    if result.is_err() && !target_existed {
        // 只在目标由本次新建且仍为空时清理；已有内容/回滚后残留绝不删除。
        let _ = fs::remove_dir(target);
    }
    result
}

fn execute_data_migration_inner(
    source: &Path,
    target: &Path,
    options: &DataMigrationOptions,
) -> Result<MigrationReport, MigrationError> {
    let started_at = chrono::Local::now().to_rfc3339();
    let _lock = acquire_migration_lock(target)?;
    cleanup_abandoned_staging_dirs(target);
    let plan = plan_data_migration_with_options(source, target, options)?;
    let marker_path = target.join(MIGRATION_MARKER_FILE);

    if plan.already_completed {
        let marker = plan.existing_marker.clone();
        return Ok(MigrationReport {
            status: "already_completed".to_string(),
            source: plan.source.clone(),
            target: plan.target.clone(),
            items: marker.as_ref().map(|m| m.items.clone()).unwrap_or_default(),
            skipped: Vec::new(),
            conflicts: plan.conflicts.clone(),
            source_logs_dir: plan.source_logs_dir.clone(),
            legacy_audit_logs_dir: plan.legacy_audit_logs_dir.clone(),
            target_logs_dir: plan.target_logs_dir.clone(),
            marker_path: path_string(&marker_path),
            rollback_backup_dir: marker.as_ref().and_then(|m| m.rollback_backup_dir.clone()),
            warnings: marker
                .as_ref()
                .map(|m| m.warnings.clone())
                .unwrap_or_default(),
            marker,
        });
    }
    if !plan.conflicts.is_empty() {
        match options.conflict_policy {
            MigrationConflictPolicy::Fail => {
                return Err(MigrationError::Conflict(conflict_names(&plan.conflicts)));
            }
            MigrationConflictPolicy::SkipExisting => {
                let blocked: Vec<&MigrationConflict> = plan
                    .conflicts
                    .iter()
                    .filter(|c| is_coupled_migration_item(&c.name))
                    .collect();
                if !blocked.is_empty() {
                    let blocked_names = blocked
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(MigrationError::Conflict(format!(
                        "{}（关联条目 {blocked_names} 不允许 SkipExisting，避免数据库与密钥/主机配置混合；请显式选择 Overwrite 或清理目标）",
                        conflict_names(&plan.conflicts)
                    )));
                }
            }
            MigrationConflictPolicy::Overwrite => {}
        }
    }

    // 不可预测随机后缀 + create_dir（已存在即失败）+ Unix 0700。
    let staging_path = target.join(format!(".jokershell-migration-staging-{}", now_unique()));
    create_private_dir(&staging_path)?;
    let mut staging = StagingGuard {
        path: staging_path.clone(),
        keep: false,
    };

    let mut staged_items: Vec<StagedItem> = Vec::new();
    let mut skipped: Vec<MigrationConflict> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let conflict_by_name: std::collections::BTreeMap<&str, &MigrationConflict> = plan
        .conflicts
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();

    for item in &plan.items {
        if let Some(conflict) = conflict_by_name.get(item.name.as_str()) {
            if options.conflict_policy == MigrationConflictPolicy::SkipExisting {
                skipped.push((*conflict).clone());
                continue;
            }
        }
        let src = PathBuf::from(&item.source);
        let staged_path = staging.path.join(&item.name);
        let target_path = PathBuf::from(&item.target);
        match item.kind.as_str() {
            "database" => {
                let source_summary = backup_sqlite_consistent(&src, &staged_path, &staging.path)?;
                verify_sqlite_backup(&staged_path, &source_summary)?;
                set_private_permissions(&staged_path);
                let size = fs::metadata(&staged_path)?.len();
                let sha = sha256_file(&staged_path)?;
                staged_items.push(StagedItem {
                    name: item.name.clone(),
                    kind: item.kind.clone(),
                    staged: staged_path,
                    target: target_path,
                    size,
                    sha256: sha,
                });
            }
            "file" => {
                let (size, sha) = copy_file_verified(&src, &staged_path)?;
                if item.name == "vault.key" {
                    set_private_permissions(&staged_path);
                }
                staged_items.push(StagedItem {
                    name: item.name.clone(),
                    kind: item.kind.clone(),
                    staged: staged_path,
                    target: target_path,
                    size,
                    sha256: sha,
                });
            }
            "directory" => {
                let (size, files, sha, dir_warnings) = copy_dir_verified(&src, &staged_path)?;
                warnings.extend(dir_warnings);
                let _ = files;
                staged_items.push(StagedItem {
                    name: item.name.clone(),
                    kind: item.kind.clone(),
                    staged: staged_path,
                    target: target_path,
                    size,
                    sha256: sha,
                });
            }
            other => {
                return Err(MigrationError::Verification(format!(
                    "未知迁移条目类型: {other}"
                )));
            }
        }
    }

    // 提交前最终检查：所有暂存条目必须存在。
    for item in &staged_items {
        if fs::symlink_metadata(&item.staged).is_err() {
            return Err(MigrationError::Verification(format!(
                "暂存条目缺失: {}",
                item.name
            )));
        }
    }

    if staged_items.is_empty() {
        // 全部条目因冲突被跳过：不改动目标，不写完成标记。
        let report = MigrationReport {
            status: "skipped_all".to_string(),
            source: plan.source.clone(),
            target: plan.target.clone(),
            items: Vec::new(),
            skipped: skipped.clone(),
            conflicts: plan.conflicts.clone(),
            source_logs_dir: plan.source_logs_dir.clone(),
            legacy_audit_logs_dir: plan.legacy_audit_logs_dir.clone(),
            target_logs_dir: plan.target_logs_dir.clone(),
            marker_path: path_string(&marker_path),
            rollback_backup_dir: None,
            warnings,
            marker: None,
        };
        drop(staging);
        return Ok(report);
    }

    let stale_targets: Vec<PathBuf> =
        if options.conflict_policy == MigrationConflictPolicy::Overwrite {
            plan.conflicts
                .iter()
                .filter(|c| !c.source_exists && is_coupled_migration_item(&c.name))
                .map(|c| PathBuf::from(&c.target))
                .collect()
        } else {
            Vec::new()
        };
    if !stale_targets.is_empty() {
        let names = plan
            .conflicts
            .iter()
            .filter(|c| !c.source_exists && is_coupled_migration_item(&c.name))
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        warnings.push(format!(
            "覆盖迁移将目标中源不存在的关联残留条目移入回滚备份: {names}"
        ));
    }

    let backup_dir = target.join(format!(".jokershell-migration-backup-{}", now_unique()));
    let (records, extra_skipped, backup_used, undo) = commit_staged_items(
        &staged_items,
        &stale_targets,
        options.conflict_policy,
        &backup_dir,
    )?;
    skipped.extend(extra_skipped);

    // 提交成功：清理暂存目录（回滚备份保留到标记写入成功）。
    let _ = fs::remove_dir_all(&staging.path);
    staging.keep = true;

    let status = if skipped.is_empty() {
        "completed"
    } else {
        "completed_with_skips"
    };
    let completed_at = chrono::Local::now().to_rfc3339();
    let marker = MigrationMarker {
        schema_version: MARKER_SCHEMA_VERSION,
        status: status.to_string(),
        source: plan.source.clone(),
        target: plan.target.clone(),
        database_name: plan.database_name.clone(),
        started_at,
        completed_at,
        items: records.clone(),
        skipped: skipped.clone(),
        source_logs_dir: plan.source_logs_dir.clone(),
        legacy_audit_logs_dir: plan.legacy_audit_logs_dir.clone(),
        target_logs_dir: plan.target_logs_dir.clone(),
        rollback_backup_dir: backup_used.as_ref().map(|p| path_string(p)),
        warnings: warnings.clone(),
    };
    let marker_json = serde_json::to_vec_pretty(&marker)
        .map_err(|e| MigrationError::Io(format!("序列化迁移标记失败: {e}")))?;
    if let Err(e) = atomic_write_file(&marker_path, &marker_json) {
        // 标记写入失败：整组回滚已切换条目并恢复原目标。
        undo.rollback();
        return Err(e);
    }
    Ok(MigrationReport {
        status: status.to_string(),
        source: plan.source.clone(),
        target: plan.target.clone(),
        items: records,
        skipped,
        conflicts: plan.conflicts.clone(),
        source_logs_dir: plan.source_logs_dir.clone(),
        legacy_audit_logs_dir: plan.legacy_audit_logs_dir.clone(),
        target_logs_dir: plan.target_logs_dir.clone(),
        marker_path: path_string(&marker_path),
        rollback_backup_dir: backup_used.as_ref().map(|p| path_string(p)),
        warnings,
        marker: Some(marker),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jsh-data-migration-{tag}-{}", now_unique()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn create_source_db(path: &Path, profile_name: &str) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS profiles (id INTEGER PRIMARY KEY, name TEXT NOT NULL, data_json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS config (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO profiles (id, name, data_json) VALUES (1, ?1, '{}')",
            [profile_name],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO config (key, value) VALUES ('display', '{\"fontSize\":16}')",
            [],
        )
        .unwrap();
        conn
    }

    fn build_source(tag: &str) -> (PathBuf, PathBuf, Connection) {
        let root = temp_dir(tag);
        let source = root.join("old-data");
        fs::create_dir_all(source.join("sessions")).unwrap();
        fs::create_dir_all(source.join("logs")).unwrap();
        let db_path = source.join("jokershell.db");
        let conn = create_source_db(&db_path, "Prod");
        fs::write(source.join("known_hosts"), "example.com ssh-ed25519 AAAA\n").unwrap();
        fs::write(source.join("vault.key"), [7u8; 32]).unwrap();
        fs::write(source.join("layout.json"), "{\"root\":null}").unwrap();
        fs::write(source.join("window-state.json"), "{\"width\":960}").unwrap();
        fs::write(source.join("sessions").join("rec.txt"), "recording").unwrap();
        fs::write(source.join("logs").join("old.log"), "old log").unwrap();
        (root, source, conn)
    }

    #[test]
    fn plan_and_execute_consistent_backup_and_marker() {
        let (root, source, source_conn) = build_source("ok");
        let target = root.join("new-data");
        fs::create_dir_all(&target).unwrap();
        let source_hash_before = sha256_file(&source.join("jokershell.db")).unwrap();

        let plan = plan_data_migration(&source, &target).unwrap();
        assert!(plan.conflicts.is_empty());
        assert_eq!(
            plan.source_logs_dir.as_deref(),
            Some(path_string(&source.join("logs")).as_str())
        );
        assert_eq!(plan.target_logs_dir, path_string(&target.join("logs")));
        let db_item = plan.items.iter().find(|i| i.kind == "database").unwrap();
        assert_eq!(db_item.name, "jokershell.db");

        let mut opts = DataMigrationOptions::default();
        opts.include_logs = true;
        let report = execute_data_migration(&source, &target, opts).unwrap();
        assert_eq!(report.status, "completed");
        assert!(report.skipped.is_empty());
        assert!(target.join("jokershell.db").is_file());
        assert!(target.join("known_hosts").is_file());
        assert!(target.join("vault.key").is_file());
        assert!(target.join("layout.json").is_file());
        assert!(target.join("window-state.json").is_file());
        assert!(target.join("sessions").join("rec.txt").is_file());
        assert!(target.join("logs").join("old.log").is_file());
        assert!(target.join(MIGRATION_MARKER_FILE).is_file());
        assert!(
            !target.join(MIGRATION_LOCK_FILE).exists(),
            "完成后应释放迁移锁"
        );
        assert!(report.marker.is_some());
        assert!(report
            .marker
            .as_ref()
            .unwrap()
            .items
            .iter()
            .any(|i| i.name == "jokershell.db"));

        // 备份数据库包含 WAL 中尚未 checkpoint 的数据（源连接仍保持打开）。
        let verify = Connection::open(target.join("jokershell.db")).unwrap();
        let name: String = verify
            .query_row("SELECT name FROM profiles WHERE id=1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "Prod");
        let integrity: String = verify
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        drop(verify);

        // 源文件未被改写。
        let source_hash_after = sha256_file(&source.join("jokershell.db")).unwrap();
        assert_eq!(source_hash_before, source_hash_after);
        drop(source_conn);

        // 重复执行默认幂等，不重复导入。
        let again =
            execute_data_migration(&source, &target, DataMigrationOptions::default()).unwrap();
        assert_eq!(again.status, "already_completed");
        assert_eq!(again.items, report.items);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn conflict_requires_explicit_policy_and_overwrite_keeps_backup() {
        let (root, source, _conn) = build_source("conflict");
        let target = root.join("new-data");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("known_hosts"), "existing\n").unwrap();
        fs::write(target.join("jokershell.db"), b"existing-db").unwrap();

        let plan = plan_data_migration(&source, &target).unwrap();
        let names: Vec<&str> = plan.conflicts.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"known_hosts"));
        assert!(names.contains(&"jokershell.db"));

        let err =
            execute_data_migration(&source, &target, DataMigrationOptions::default()).unwrap_err();
        assert!(matches!(err, MigrationError::Conflict(_)), "{err}");
        assert_eq!(
            fs::read_to_string(target.join("known_hosts")).unwrap(),
            "existing\n"
        );
        assert_eq!(
            fs::read(target.join("jokershell.db")).unwrap(),
            b"existing-db"
        );

        // SkipExisting 不再允许跳过与数据库/密钥/配置关联的冲突，避免混合数据。
        let err = execute_data_migration(
            &source,
            &target,
            DataMigrationOptions {
                conflict_policy: MigrationConflictPolicy::SkipExisting,
                include_logs: false,
                force_rerun: false,
            },
        )
        .unwrap_err();
        assert!(matches!(err, MigrationError::Conflict(_)), "{err}");
        assert_eq!(
            fs::read_to_string(target.join("known_hosts")).unwrap(),
            "existing\n"
        );
        assert_eq!(
            fs::read(target.join("jokershell.db")).unwrap(),
            b"existing-db"
        );

        // Overwrite + force_rerun：备份原目标并覆盖。
        let report = execute_data_migration(
            &source,
            &target,
            DataMigrationOptions {
                conflict_policy: MigrationConflictPolicy::Overwrite,
                include_logs: false,
                force_rerun: true,
            },
        )
        .unwrap();
        assert_eq!(report.status, "completed");
        let backup = report
            .rollback_backup_dir
            .clone()
            .expect("覆盖后保留回滚备份");
        assert!(Path::new(&backup).join("known_hosts").is_file());
        assert_eq!(
            fs::read_to_string(Path::new(&backup).join("known_hosts")).unwrap(),
            "existing\n"
        );
        assert!(fs::read_to_string(target.join("known_hosts"))
            .unwrap()
            .contains("example.com"));
        let verify = Connection::open(target.join("jokershell.db")).unwrap();
        let integrity: String = verify
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn target_only_key_config_logs_without_db_blocks_migration_and_overwrite_backs_up() {
        let root = temp_dir("target-only");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(target.join("logs")).unwrap();
        let conn = create_source_db(&source.join("jokershell.db"), "OnlyDb");
        drop(conn);
        let source_hash_before = sha256_file(&source.join("jokershell.db")).unwrap();
        // 目标无 DB，但有旧密钥/主机/布局与日志。
        fs::write(target.join("vault.key"), b"old-vault-key").unwrap();
        fs::write(target.join("known_hosts"), b"old-known-hosts").unwrap();
        fs::write(target.join("layout.json"), b"{\"old\":true}").unwrap();
        fs::write(target.join("logs").join("keep.log"), b"old-log").unwrap();
        let old_files = [
            ("vault.key", b"old-vault-key".as_slice()),
            ("known_hosts", b"old-known-hosts".as_slice()),
            ("layout.json", b"{\"old\":true}".as_slice()),
        ];

        let plan = plan_data_migration(&source, &target).unwrap();
        for (name, _) in old_files {
            let c = plan
                .conflicts
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("缺少目标残留冲突 {name}: {:?}", plan.conflicts));
            assert!(!c.source_exists, "应为源中不存在的目标残留冲突: {c:?}");
            assert!(c.source.is_empty());
        }

        // 默认 Fail：整组中止，不修改目标任何字节。
        let err =
            execute_data_migration(&source, &target, DataMigrationOptions::default()).unwrap_err();
        assert!(matches!(err, MigrationError::Conflict(_)), "{err}");
        for (name, expected) in old_files {
            assert_eq!(fs::read(target.join(name)).unwrap(), expected, "{name}");
        }
        assert_eq!(
            fs::read(target.join("logs").join("keep.log")).unwrap(),
            b"old-log"
        );
        assert!(!target.join("jokershell.db").exists());
        assert!(!target.join(MIGRATION_MARKER_FILE).exists());
        assert_eq!(
            sha256_file(&source.join("jokershell.db")).unwrap(),
            source_hash_before,
            "源不得被修改"
        );

        // SkipExisting 也不能跳过关联残留条目。
        let err = execute_data_migration(
            &source,
            &target,
            DataMigrationOptions {
                conflict_policy: MigrationConflictPolicy::SkipExisting,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, MigrationError::Conflict(_)), "{err}");
        for (name, expected) in old_files {
            assert_eq!(fs::read(target.join(name)).unwrap(), expected, "{name}");
        }
        assert!(!target.join("jokershell.db").exists());

        // 显式 Overwrite：旧关联文件进入回滚备份，目标迁入 DB 且不再混留旧密钥/配置；日志不动。
        let report = execute_data_migration(
            &source,
            &target,
            DataMigrationOptions {
                conflict_policy: MigrationConflictPolicy::Overwrite,
                include_logs: false,
                force_rerun: false,
            },
        )
        .unwrap();
        assert_eq!(report.status, "completed");
        assert!(target.join("jokershell.db").is_file());
        for (name, _) in old_files {
            assert!(!target.join(name).exists(), "残留 {name} 应移出目标");
        }
        let backup = report.rollback_backup_dir.clone().expect("应保留回滚备份");
        for (name, expected) in old_files {
            assert_eq!(
                fs::read(Path::new(&backup).join(name)).unwrap(),
                expected,
                "备份 {name}"
            );
        }
        assert_eq!(
            fs::read(target.join("logs").join("keep.log")).unwrap(),
            b"old-log",
            "非迁移日志保持原样"
        );
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("vault.key") && w.contains("known_hosts")));
        assert_eq!(
            sha256_file(&source.join("jokershell.db")).unwrap(),
            source_hash_before
        );
        let verify = Connection::open(target.join("jokershell.db")).unwrap();
        let integrity: String = verify
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skip_existing_only_allows_independent_logs_conflict() {
        let (root, source, _conn) = build_source("skip-logs");
        let target = root.join("new-data");
        fs::create_dir_all(target.join("logs")).unwrap();
        fs::write(target.join("logs").join("existing.log"), b"keep").unwrap();
        let report = execute_data_migration(
            &source,
            &target,
            DataMigrationOptions {
                conflict_policy: MigrationConflictPolicy::SkipExisting,
                include_logs: true,
                force_rerun: false,
            },
        )
        .unwrap();
        assert_eq!(report.status, "completed_with_skips");
        assert!(report.skipped.iter().any(|c| c.name == "logs"));
        assert!(target.join("jokershell.db").is_file());
        assert_eq!(
            fs::read(target.join("logs").join("existing.log")).unwrap(),
            b"keep"
        );
        assert!(!target.join("logs").join("old.log").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_source_fails_without_touching_target() {
        let (root, source, conn) = build_source("corrupt");
        let target = root.join("new-data");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("known_hosts"), "keep\n").unwrap();
        // 关闭源连接并清理 WAL 旁路文件后破坏源数据库（不是合法 SQLite 文件）。
        drop(conn);
        for suffix in ["-wal", "-shm"] {
            let mut os = source.join("jokershell.db").into_os_string();
            os.push(suffix);
            let _ = fs::remove_file(PathBuf::from(os));
        }
        fs::write(source.join("jokershell.db"), b"not a sqlite database").unwrap();
        let err = execute_data_migration(
            &source,
            &target,
            DataMigrationOptions {
                conflict_policy: MigrationConflictPolicy::Overwrite,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                MigrationError::Database(_) | MigrationError::Verification(_)
            ),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(target.join("known_hosts")).unwrap(),
            "keep\n"
        );
        assert!(!target.join("jokershell.db").exists());
        assert!(!target.join(MIGRATION_MARKER_FILE).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn commit_failure_rolls_back_already_placed_items_and_originals() {
        let root = temp_dir("rollback");
        let target = root.join("target");
        let staging = root.join("staging");
        let backup = root.join("backup");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(target.join("a.txt"), b"old-a").unwrap();
        fs::write(staging.join("a.txt"), b"new-a").unwrap();
        fs::write(staging.join("b.txt"), b"new-b").unwrap();
        // 第二项暂存文件缺失 -> rename 失败，应回滚第一项并恢复原 a.txt。
        let items = vec![
            StagedItem {
                name: "a.txt".into(),
                kind: "file".into(),
                staged: staging.join("a.txt"),
                target: target.join("a.txt"),
                size: 5,
                sha256: "x".into(),
            },
            StagedItem {
                name: "b.txt".into(),
                kind: "file".into(),
                staged: staging.join("missing-b.txt"),
                target: target.join("b.txt"),
                size: 5,
                sha256: "y".into(),
            },
        ];
        let err = commit_staged_items(&items, &[], MigrationConflictPolicy::Overwrite, &backup)
            .unwrap_err();
        assert!(matches!(err, MigrationError::Io(_)), "{err}");
        assert_eq!(fs::read(target.join("a.txt")).unwrap(), b"old-a");
        assert!(!target.join("b.txt").exists());
        assert!(!backup.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lock_and_invalid_target_are_rejected_without_changes() {
        let (root, source, _conn) = build_source("locked");
        let target = root.join("new-data");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join(MIGRATION_LOCK_FILE), "held").unwrap();
        let err =
            execute_data_migration(&source, &target, DataMigrationOptions::default()).unwrap_err();
        assert!(matches!(err, MigrationError::Locked(_)), "{err}");
        assert!(!target.join("jokershell.db").exists());
        fs::remove_file(target.join(MIGRATION_LOCK_FILE)).unwrap();

        let file_target = root.join("not-a-dir");
        fs::write(&file_target, b"x").unwrap();
        let err = execute_data_migration(&source, &file_target, DataMigrationOptions::default())
            .unwrap_err();
        assert!(matches!(err, MigrationError::TargetInvalid(_)), "{err}");
        assert_eq!(fs::read(&file_target).unwrap(), b"x");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_migration_lock_is_recovered_and_abandoned_staging_cleaned() {
        let (root, source, _conn) = build_source("stale-lock");
        let target = root.join("new-data");
        fs::create_dir_all(&target).unwrap();
        // 崩溃遗留：已不存在 PID 的锁 + 旧时间戳锁都必须可恢复。
        let now = chrono::Local::now().to_rfc3339();
        fs::write(
            target.join(MIGRATION_LOCK_FILE),
            format!("pid=0 started={now} token=dead\n"),
        )
        .unwrap();
        let abandoned = target.join(".jokershell-migration-staging-abandoned");
        fs::create_dir_all(&abandoned).unwrap();
        fs::write(abandoned.join("partial.db"), b"half-written").unwrap();

        let report = execute_data_migration(&source, &target, DataMigrationOptions::default())
            .expect("过期锁不得永久阻塞启动/迁移");
        assert_eq!(report.status, "completed");
        assert!(!abandoned.exists(), "崩溃遗留暂存目录应被安全清理");
        assert!(!target.join(MIGRATION_LOCK_FILE).exists());

        // 仅时间戳过期（无 PID）的锁同样可恢复。
        let target2 = root.join("new-data-old-ts");
        fs::create_dir_all(&target2).unwrap();
        fs::write(
            target2.join(MIGRATION_LOCK_FILE),
            "started=2000-01-01T00:00:00+00:00\n",
        )
        .unwrap();
        let report2 = execute_data_migration(&source, &target2, DataMigrationOptions::default())
            .expect("过期时间戳锁应可恢复");
        assert_eq!(report2.status, "completed");

        // 活跃 PID（当前进程）的新鲜锁仍必须阻止并发迁移。
        let target3 = root.join("new-data-active");
        fs::create_dir_all(&target3).unwrap();
        fs::write(
            target3.join(MIGRATION_LOCK_FILE),
            format!("pid={} started={now} token=live\n", std::process::id()),
        )
        .unwrap();
        let err = execute_data_migration(&source, &target3, DataMigrationOptions::default())
            .unwrap_err();
        assert!(matches!(err, MigrationError::Locked(_)), "{err}");
        assert!(target3.join(MIGRATION_LOCK_FILE).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn portable_layout_reports_sibling_audit_logs_and_optional_copy() {
        let root = temp_dir("portable-logs");
        let app = root.join("app");
        let source = app.join("data");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(app.join("logs")).unwrap();
        fs::write(app.join("logs").join("audit.log"), "audit line").unwrap();
        let conn = create_source_db(&source.join("jokershell.db"), "Portable");
        drop(conn);
        let target = root.join("new-data");
        let plan = plan_data_migration(&source, &target).unwrap();
        assert_eq!(
            plan.source_logs_dir.as_deref(),
            Some(path_string(&app.join("logs")).as_str())
        );
        assert_eq!(
            plan.legacy_audit_logs_dir.as_deref(),
            Some(path_string(&app.join("logs")).as_str())
        );
        let mut opts = DataMigrationOptions::default();
        opts.include_logs = true;
        let report = execute_data_migration(&source, &target, opts).unwrap();
        assert_eq!(report.status, "completed");
        assert_eq!(
            fs::read_to_string(target.join("logs").join("audit.log")).unwrap(),
            "audit line"
        );
        let marker: MigrationMarker =
            serde_json::from_str(&fs::read_to_string(target.join(MIGRATION_MARKER_FILE)).unwrap())
                .unwrap();
        assert_eq!(marker.target_logs_dir, path_string(&target.join("logs")));
        // 原子标记不残留临时文件。
        let leftovers: Vec<_> = fs::read_dir(&target)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_discovery_includes_portable_and_excludes_target() {
        let root = temp_dir("discover");
        let local = root.join("local");
        let exe = root.join("app");
        let target = exe.join("data");
        fs::create_dir_all(&target).unwrap();
        let found = legacy_data_dirs_from(
            Some(root.join("explicit")),
            Some(local.clone()),
            Some(exe.clone()),
            Some(&target),
        );
        assert!(found.contains(&root.join("explicit")));
        assert!(found.contains(&local.join("JokerShell")));
        assert!(found.contains(&local.join("JockerShell")));
        assert!(!found.contains(&target), "目标自身不应作为旧数据源");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn source_target_overlap_is_rejected() {
        let (root, source, _conn) = build_source("overlap");
        // 目标等于源。
        let err = plan_data_migration(&source, &source).unwrap_err();
        assert!(matches!(err, MigrationError::TargetInvalid(_)), "{err}");
        // 目标位于源目录内（尚不存在，也不得被创建）。
        let nested = source.join("nested-target");
        let err = execute_data_migration(&source, &nested, DataMigrationOptions::default())
            .unwrap_err();
        assert!(matches!(err, MigrationError::TargetInvalid(_)), "{err}");
        assert!(!nested.exists(), "重叠目标不得被创建");
        // 源位于目标内同样拒绝。
        let err = execute_data_migration(&source, &root, DataMigrationOptions::default())
            .unwrap_err();
        assert!(matches!(err, MigrationError::TargetInvalid(_)), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_migration_marker_is_rejected() {
        let (root, source, _conn) = build_source("big-marker");
        let target = root.join("new-data");
        fs::create_dir_all(&target).unwrap();
        let marker = target.join(MIGRATION_MARKER_FILE);
        let f = File::create(&marker).unwrap();
        f.set_len(MAX_MARKER_BYTES + 1).unwrap();
        drop(f);
        let err = plan_data_migration(&source, &target).unwrap_err();
        assert!(matches!(err, MigrationError::Verification(_)), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn symlink_sessions_dir_is_not_followed() {
        let (root, source, _conn) = build_source("symlink-sessions");
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "outside-secret").unwrap();
        fs::remove_dir_all(source.join("sessions")).unwrap();
        std::os::unix::fs::symlink(&outside, source.join("sessions")).unwrap();
        let target = root.join("new-data");
        fs::create_dir_all(&target).unwrap();
        let plan = plan_data_migration(&source, &target).unwrap();
        assert!(
            !plan.items.iter().any(|i| i.name == "sessions"),
            "符号链接 sessions 不应进入迁移计划: {:?}",
            plan.items
        );
        let report = execute_data_migration(&source, &target, DataMigrationOptions::default())
            .unwrap();
        assert_eq!(report.status, "completed");
        assert!(!target.join("sessions").exists());
        assert!(!target.join("sessions").join("secret.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn migrated_files_are_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let (root, source, _conn) = build_source("private-perms");
        let target = root.join("new-data");
        fs::create_dir_all(&target).unwrap();
        let report = execute_data_migration(&source, &target, DataMigrationOptions::default())
            .unwrap();
        assert_eq!(report.status, "completed");
        for rel in [
            "jokershell.db",
            "known_hosts",
            "vault.key",
            "sessions/rec.txt",
        ] {
            let mode = fs::metadata(target.join(rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{rel} 权限应为 0600");
        }
        let _ = fs::remove_dir_all(&root);
    }
}
