//! tar.gz 打包/解包：用于压缩传输（本地目录 ↔ 单个归档文件）。
//! 走 flate2 + tar，纯 Rust，无外部进程依赖。

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use jsh_core::{DomainError, Result};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder, Header};

/// 归档打包/解包限制。
///
/// 默认值面向合法的大型/深层目录树（百万条目、1 TiB 总量、4096 层目录），
/// 同时保留对归档炸弹/失控目录树的 DoS 保护；调用方可按需覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    pub max_entries: usize,
    pub max_total_bytes: u64,
    pub max_pack_entries: usize,
    pub max_pack_depth: usize,
    pub max_pack_bytes: u64,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_entries: 1_000_000,
            max_total_bytes: 1u64 << 40,
            max_pack_entries: 1_000_000,
            max_pack_depth: 4096,
            max_pack_bytes: 1u64 << 40,
        }
    }
}

/// Windows NTFS 备用数据流（`name:stream`）与盘符相对路径：仅 Windows 上危险。
/// Unix 文件名中的冒号（时间戳、systemd/docker 日志等）完全合法，不能拒绝。
fn unsafe_colon_component(part: &std::ffi::OsStr) -> bool {
    #[cfg(windows)]
    {
        part.to_string_lossy().contains(':')
    }
    #[cfg(not(windows))]
    {
        let _ = part;
        false
    }
}

/// 校验归档条目路径（以及符号/硬链接目标）：拒绝绝对路径、`..`、盘符前缀。
/// 纯函数，便于单测覆盖各种穿越写法。
fn validate_entry_path(path: &Path, link_name: Option<&Path>) -> Result<()> {
    fn unsafe_path(p: &Path) -> bool {
        p.as_os_str().is_empty()
            || p.is_absolute()
            || p.components().any(|c| match c {
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => true,
                Component::Normal(part) => unsafe_colon_component(part),
                _ => false,
            })
    }
    if unsafe_path(path) {
        return Err(DomainError::user("归档包含不安全路径，已拒绝解包"));
    }
    if let Some(link) = link_name {
        // 关键：tar-rs 的 Entry::unpack 不校验 link_name，符号/硬链接目标
        // 必须在此显式校验，否则可借链接写出目标目录之外（zip-slip 变体）。
        if unsafe_path(link) {
            return Err(DomainError::user(
                "归档包含不安全的符号/硬链接目标，已拒绝解包",
            ));
        }
    }
    Ok(())
}

/// 逐级创建父目录后，用 canonicalize 校验解析结果仍在 dest_root 内，
/// 防止经由已存在的符号链接跳出目标目录。记录本次创建的目录便于失败清理。
fn ensure_parent_within(
    dest_root: &Path,
    parent: &Path,
    created_dirs: &mut Vec<PathBuf>,
) -> Result<()> {
    let mut current = dest_root.to_path_buf();
    for comp in parent.components() {
        match comp {
            Component::Normal(part) => current.push(part),
            Component::CurDir => continue,
            // 路径已在第一遍扫描中校验，这里只做防御性拒绝。
            _ => return Err(DomainError::user("归档包含不安全路径，已拒绝解包")),
        }
        let existed = current.exists();
        std::fs::create_dir_all(&current)
            .map_err(|e| DomainError::storage(format!("创建解包目录失败: {e}")))?;
        if !existed {
            created_dirs.push(current.clone());
        }
        let root_canon = std::fs::canonicalize(dest_root)
            .map_err(|e| DomainError::storage(format!("解析解包根目录失败: {e}")))?;
        let cur_canon = std::fs::canonicalize(&current)
            .map_err(|e| DomainError::storage(format!("解析解包目录失败: {e}")))?;
        if !cur_canon.starts_with(&root_canon) {
            return Err(DomainError::user("归档解包路径越界，已拒绝"));
        }
    }
    Ok(())
}

struct PackStats {
    entries: usize,
    bytes: u64,
}

struct PackItem {
    path: PathBuf,
    archive_path: PathBuf,
    depth: usize,
    is_dir: bool,
}

/// 读取一个目录的条目并按字典序压栈（逆序压入以保证出栈顺序稳定）。
/// 不跟随符号链接，跳过输出归档自身，并检查条目/深度/总大小限制。
fn push_dir_children(
    dir: &Path,
    archive_prefix: &Path,
    child_dir_depth: usize,
    output_canon: Option<&Path>,
    limits: &ArchiveLimits,
    stats: &mut PackStats,
    stack: &mut Vec<PackItem>,
) -> Result<()> {
    let mut entries = std::fs::read_dir(dir)
        .map_err(|e| DomainError::storage(format!("读取目录失败: {e}")))?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| DomainError::storage(format!("读取目录项失败: {e}")))?;
    entries.sort_by_key(|e| e.file_name());
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| DomainError::storage(format!("读取文件信息失败: {e}")))?;
        // 输出归档本身可能位于待打包目录内：正在写入的文件必须跳过，否则会打包自身。
        if let Some(out) = output_canon {
            if path == out
                || (!meta.file_type().is_symlink()
                    && std::fs::canonicalize(&path).ok().as_deref() == Some(out))
            {
                continue;
            }
        }
        stats.entries += 1;
        if stats.entries > limits.max_pack_entries {
            return Err(DomainError::user("打包条目过多，已拒绝"));
        }
        let is_dir = meta.file_type().is_dir();
        if is_dir && child_dir_depth > limits.max_pack_depth {
            return Err(DomainError::user("打包目录层级过深，已拒绝"));
        }
        if meta.file_type().is_file() {
            stats.bytes = stats.bytes.saturating_add(meta.len());
            if stats.bytes > limits.max_pack_bytes {
                return Err(DomainError::user("打包文件总大小超过上限，已拒绝"));
            }
        }
        items.push(PackItem {
            path,
            archive_path: archive_prefix.join(entry.file_name()),
            depth: child_dir_depth,
            is_dir,
        });
    }
    for item in items.into_iter().rev() {
        stack.push(item);
    }
    Ok(())
}

/// 迭代追加目录内容（避免深层目录递归栈溢出）：不跟随符号链接，跳过输出归档自身。
fn append_dir_iterative(
    builder: &mut Builder<GzEncoder<std::fs::File>>,
    root_dir: &Path,
    root_archive_prefix: &Path,
    output_canon: Option<&Path>,
    limits: &ArchiveLimits,
    stats: &mut PackStats,
) -> Result<()> {
    if limits.max_pack_depth < 1 {
        return Err(DomainError::user("打包目录层级过深，已拒绝"));
    }
    let mut stack = Vec::new();
    push_dir_children(
        root_dir,
        root_archive_prefix,
        2,
        output_canon,
        limits,
        stats,
        &mut stack,
    )?;
    while let Some(item) = stack.pop() {
        if item.is_dir {
            builder
                .append_dir(&item.archive_path, &item.path)
                .map_err(|e| DomainError::storage(format!("打包目录失败: {e}")))?;
            push_dir_children(
                &item.path,
                &item.archive_path,
                item.depth + 1,
                output_canon,
                limits,
                stats,
                &mut stack,
            )?;
        } else {
            // follow_symlinks(false)：符号链接按链接条目写入，绝不读取/打包目标内容。
            builder
                .append_path_with_name(&item.path, &item.archive_path)
                .map_err(|e| DomainError::storage(format!("写入归档失败: {e}")))?;
        }
    }
    Ok(())
}

/// 把本地路径（文件或目录）打包为 .tar.gz。符号链接不跟随；跳过输出归档自身。
pub fn pack_targz(source: &str, output: &str) -> Result<u64> {
    pack_targz_with_limits(source, output, ArchiveLimits::default())
}

/// 同 [`pack_targz`]，但允许自定义条目/深度/总大小限制。
/// 打包失败时会删除写了一半的输出归档，避免留下损坏的半成品。
pub fn pack_targz_with_limits(source: &str, output: &str, limits: ArchiveLimits) -> Result<u64> {
    let result = pack_targz_inner(source, output, &limits);
    if result.is_err() {
        let _ = std::fs::remove_file(output);
    }
    result
}

fn pack_targz_inner(source: &str, output: &str, limits: &ArchiveLimits) -> Result<u64> {
    let src = Path::new(source);
    if !src.exists() {
        return Err(DomainError::user(format!("路径不存在: {source}")));
    }
    let file = std::fs::File::create(output)
        .map_err(|e| DomainError::storage(format!("创建归档失败: {e}")))?;
    let output_canon = std::fs::canonicalize(output).ok();
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    builder.follow_symlinks(false);
    let base = src
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "data".into());
    let root_meta = std::fs::symlink_metadata(src)
        .map_err(|e| DomainError::storage(format!("读取文件信息失败: {e}")))?;
    if root_meta.file_type().is_dir() {
        builder
            .append_dir(&base, src)
            .map_err(|e| DomainError::storage(format!("打包目录失败: {e}")))?;
        let mut stats = PackStats {
            entries: 1,
            bytes: 0,
        };
        append_dir_iterative(
            &mut builder,
            src,
            Path::new(&base),
            output_canon.as_deref(),
            limits,
            &mut stats,
        )?;
    } else if root_meta.file_type().is_file() {
        if root_meta.len() > limits.max_pack_bytes {
            return Err(DomainError::user("打包文件总大小超过上限，已拒绝"));
        }
        let mut f = std::fs::File::open(src)
            .map_err(|e| DomainError::storage(format!("打开文件失败: {e}")))?;
        let mut header = Header::new_gnu();
        header.set_size(root_meta.len());
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, &base, &mut f)
            .map_err(|e| DomainError::storage(format!("写入归档失败: {e}")))?;
    } else {
        builder
            .append_path_with_name(src, &base)
            .map_err(|e| DomainError::storage(format!("写入归档失败: {e}")))?;
    }
    let encoder = builder
        .into_inner()
        .map_err(|e| DomainError::storage(format!("结束归档失败: {e}")))?;
    let file = encoder
        .finish()
        .map_err(|e| DomainError::storage(format!("完成压缩失败: {e}")))?;
    file.metadata()
        .map(|m| m.len())
        .map_err(|e| DomainError::storage(format!("读取归档大小失败: {e}")))
}

/// 把 .tar.gz 解包到本地目录（防目录穿越）。
///
/// 两遍扫描：第一遍只读元数据并校验全部条目（路径、链接目标、条目数、总大小），
/// 全通过后才在第二遍实际落盘，避免已写入的符号链接影响后续条目校验。
/// 落盘使用 `Entry::unpack_in`（库内做路径规范化校验），并在写入前逐级
/// create_dir_all + canonicalize 校验，兼容没有显式目录条目的归档。
/// 第二遍中途失败时清理已写入的部分文件/目录，并在错误中报告已写入条目数。
pub fn unpack_targz(archive: &str, dest: &str) -> Result<usize> {
    unpack_targz_with_limits(archive, dest, ArchiveLimits::default())
}

/// 同 [`unpack_targz`]，但允许自定义条目数/总大小限制。
pub fn unpack_targz_with_limits(
    archive: &str,
    dest: &str,
    limits: ArchiveLimits,
) -> Result<usize> {
    let dest_root = PathBuf::from(dest);
    std::fs::create_dir_all(&dest_root)
        .map_err(|e| DomainError::storage(format!("创建目标目录失败: {e}")))?;

    // ── 第一遍：只校验，不写入 ───────────────────────────────────────────
    let file = std::fs::File::open(archive)
        .map_err(|e| DomainError::storage(format!("打开归档失败: {e}")))?;
    let decoder = GzDecoder::new(file);
    let mut inspect = Archive::new(decoder);
    let mut count = 0usize;
    let mut total_bytes = 0u64;
    for entry in inspect
        .entries()
        .map_err(|e| DomainError::storage(format!("读取归档条目失败: {e}")))?
    {
        let entry = entry.map_err(|e| DomainError::storage(format!("解析归档条目失败: {e}")))?;
        if count >= limits.max_entries {
            return Err(DomainError::user("归档条目过多，已拒绝解包"));
        }
        let path = entry
            .path()
            .map_err(|e| DomainError::storage(format!("无效归档路径: {e}")))?
            .into_owned();
        let link_name = entry
            .link_name()
            .map_err(|e| DomainError::storage(format!("无效归档链接目标: {e}")))?
            .map(|c| c.into_owned());
        validate_entry_path(&path, link_name.as_deref())?;
        total_bytes = total_bytes.saturating_add(entry.size());
        if total_bytes > limits.max_total_bytes {
            return Err(DomainError::user("归档解压总大小超过上限，已拒绝解包"));
        }
        count += 1;
    }

    // ── 第二遍：实际解包（失败时清理已写入部分）─────────────────────────
    let mut written_entries: Vec<WrittenEntry> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();
    match unpack_entries(
        archive,
        &dest_root,
        &limits,
        &mut written_entries,
        &mut created_dirs,
    ) {
        Ok(written) => Ok(written),
        Err(e) => {
            let partial = written_entries.len();
            cleanup_partial_extraction(&dest_root, &written_entries, &created_dirs);
            Err(annotate_partial_cleanup(e, partial))
        }
    }
}

struct WrittenEntry {
    /// 相对 dest_root 的归档条目路径（已经过 validate_entry_path 校验）。
    path: PathBuf,
}

fn cleanup_partial_extraction(
    dest_root: &Path,
    wrote: &[WrittenEntry],
    created_dirs: &[PathBuf],
) {
    // 逆序清理：文件/符号链接先删，最后尝试删除本次创建的空目录。
    for entry in wrote.iter().rev() {
        let full = dest_root.join(&entry.path);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_dir() && !ft.is_symlink() {
            let _ = std::fs::remove_dir(&full);
        } else {
            let _ = std::fs::remove_file(&full);
        }
    }
    for dir in created_dirs.iter().rev() {
        let _ = std::fs::remove_dir(dir);
    }
}

fn annotate_partial_cleanup(err: DomainError, partial: usize) -> DomainError {
    if partial == 0 {
        return err;
    }
    let suffix = format!("（解包失败前已写入 {partial} 个条目，已清理部分文件）");
    match err {
        DomainError::UserError { message } => DomainError::user(format!("{message}{suffix}")),
        DomainError::ProtocolError { backend, detail } => {
            DomainError::protocol(backend, format!("{detail}{suffix}"))
        }
        DomainError::StorageError { detail } => {
            DomainError::storage(format!("{detail}{suffix}"))
        }
        DomainError::NetworkError {
            kind,
            detail,
            retryable,
        } => DomainError::network(kind, format!("{detail}{suffix}"), retryable),
        DomainError::AuthError { reason } => DomainError::auth(format!("{reason}{suffix}")),
        DomainError::Cancelled => DomainError::Cancelled,
    }
}

fn unpack_entries(
    archive_path: &str,
    dest_root: &Path,
    limits: &ArchiveLimits,
    written_entries: &mut Vec<WrittenEntry>,
    created_dirs: &mut Vec<PathBuf>,
) -> Result<usize> {
    let file = std::fs::File::open(archive_path)
        .map_err(|e| DomainError::storage(format!("打开归档失败: {e}")))?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    let mut written = 0usize;
    let mut written_bytes = 0u64;
    for entry in archive
        .entries()
        .map_err(|e| DomainError::storage(format!("读取归档条目失败: {e}")))?
    {
        let mut entry =
            entry.map_err(|e| DomainError::storage(format!("解析归档条目失败: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| DomainError::storage(format!("无效归档路径: {e}")))?
            .into_owned();
        let link_name = entry
            .link_name()
            .map_err(|e| DomainError::storage(format!("无效归档链接目标: {e}")))?
            .map(|c| c.into_owned());
        // 第二遍写入前重新校验（防止两遍扫描之间归档被替换/篡改的 TOCTOU）。
        validate_entry_path(&path, link_name.as_deref())?;
        if written >= limits.max_entries {
            return Err(DomainError::user("归档条目过多，已拒绝解包"));
        }
        written_bytes = written_bytes.saturating_add(entry.size());
        if written_bytes > limits.max_total_bytes {
            return Err(DomainError::user("归档解压总大小超过上限，已拒绝解包"));
        }
        if let Some(parent) = path.parent() {
            ensure_parent_within(dest_root, parent, created_dirs)?;
        }
        let unpacked = entry
            .unpack_in(dest_root)
            .map_err(|e| DomainError::storage(format!("解包失败: {e}")))?;
        if !unpacked {
            return Err(DomainError::user("归档包含不安全路径，已拒绝解包"));
        }
        written_entries.push(WrittenEntry { path: path.clone() });
        written += 1;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn file_header(len: u64) -> Header {
        let mut header = Header::new_gnu();
        header.set_size(len);
        header.set_mode(0o644);
        header.set_cksum();
        header
    }

    fn symlink_header(target: &str) -> Header {
        let mut header = Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_link_name(target).unwrap();
        header.set_size(0);
        header.set_mode(0o777);
        header.set_cksum();
        header
    }

    fn hardlink_header(target: &str) -> Header {
        let mut header = Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_link_name(target).unwrap();
        header.set_size(0);
        header.set_mode(0o644);
        header.set_cksum();
        header
    }

    /// (header, 归档内路径, 文件内容)
    fn build_targz(entries: Vec<(Header, String, Vec<u8>)>) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = Builder::new(encoder);
        for (mut header, path, data) in entries {
            builder
                .append_data(&mut header, path, &mut Cursor::new(data))
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn write_archive(tag: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "jsh-sftp-archive-{}-{tag}.tar.gz",
            std::process::id()
        ));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn dest(tag: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("jsh-sftp-unpack-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn validate_path_rejects_traversal_and_bad_links() {
        assert!(validate_entry_path(Path::new("a/b.txt"), None).is_ok());
        assert!(validate_entry_path(Path::new("a/b.txt"), Some(Path::new("c.txt"))).is_ok());
        assert!(validate_entry_path(Path::new("/etc/passwd"), None).is_err());
        assert!(validate_entry_path(Path::new("../etc/passwd"), None).is_err());
        assert!(validate_entry_path(Path::new("a/../b"), None).is_err());
        assert!(validate_entry_path(Path::new("a/b"), Some(Path::new("/etc"))).is_err());
        assert!(validate_entry_path(Path::new("a/b"), Some(Path::new("../../etc"))).is_err());
        // 冒号：Windows 上是 NTFS ADS / 盘符相对路径，必须拒绝；Unix 上是合法文件名。
        #[cfg(windows)]
        {
            assert!(validate_entry_path(Path::new("a/file.txt:ads"), None).is_err());
            assert!(validate_entry_path(Path::new("file:stream"), None).is_err());
            assert!(
                validate_entry_path(Path::new("a/b"), Some(Path::new("target:stream"))).is_err()
            );
        }
        #[cfg(not(windows))]
        {
            assert!(validate_entry_path(Path::new("a/file.txt:ads"), None).is_ok());
            assert!(validate_entry_path(Path::new("file:stream"), None).is_ok());
            assert!(
                validate_entry_path(Path::new("a/b"), Some(Path::new("target:stream"))).is_ok()
            );
        }
    }

    #[test]
    fn default_limits_are_generous() {
        let l = ArchiveLimits::default();
        assert!(l.max_entries >= 100_000);
        assert!(l.max_total_bytes >= 64u64 << 30);
        assert!(l.max_pack_entries >= 100_000);
        assert!(l.max_pack_depth >= 1024);
        assert!(l.max_pack_bytes >= 64u64 << 30);
    }

    #[test]
    fn unpack_limits_are_configurable_and_fail_before_partial_write() {
        let bytes = build_targz(vec![
            (file_header(1), "a.txt".into(), b"a".to_vec()),
            (file_header(1), "b.txt".into(), b"b".to_vec()),
        ]);
        let archive = write_archive("limits-entries", &bytes);
        let out = dest("limits-entries");
        let limits = ArchiveLimits {
            max_entries: 1,
            ..ArchiveLimits::default()
        };
        let err = unpack_targz_with_limits(
            archive.to_str().unwrap(),
            out.to_str().unwrap(),
            limits,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("条目过多"), "{err}");
        // 第一遍校验失败不写入任何文件。
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);

        let limits = ArchiveLimits {
            max_total_bytes: 1,
            ..ArchiveLimits::default()
        };
        let err = unpack_targz_with_limits(
            archive.to_str().unwrap(),
            out.to_str().unwrap(),
            limits,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("总大小"), "{err}");

        let _ = std::fs::remove_file(&archive);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn failed_extraction_cleans_up_partial_files_and_reports_count() {
        // 归档先写入 first.txt，随后写 a/b.txt；目标目录预先放置同名文件 a，
        // 第二遍创建父目录时失败，已写入的 first.txt 必须被清理并报告增量。
        let bytes = build_targz(vec![
            (file_header(5), "first.txt".into(), b"first".to_vec()),
            (file_header(3), "a/b.txt".into(), b"bad".to_vec()),
        ]);
        let archive = write_archive("partial-cleanup", &bytes);
        let out = dest("partial-cleanup");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("a"), b"pre-existing-file").unwrap();
        let err = unpack_targz(archive.to_str().unwrap(), out.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("已写入 1 个条目"), "{err}");
        assert!(err.contains("已清理"), "{err}");
        assert!(
            !out.join("first.txt").exists(),
            "失败后不应残留已解包的部分文件: {err}"
        );
        assert_eq!(
            std::fs::read(out.join("a")).unwrap(),
            b"pre-existing-file",
            "不得破坏目标目录已有文件"
        );
        let _ = std::fs::remove_file(&archive);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn pack_depth_limit_is_configurable() {
        let out = dest("pack-depth");
        let src = out.join("source");
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        std::fs::write(src.join("a/b/file.txt"), b"x").unwrap();
        let archive = out.join("limit.tar.gz");
        // 默认限制（4096）允许；收紧到 2 层则拒绝，且不留下半成品归档。
        let tight = ArchiveLimits {
            max_pack_depth: 2,
            ..ArchiveLimits::default()
        };
        let err = pack_targz_with_limits(src.to_str().unwrap(), archive.to_str().unwrap(), tight)
            .unwrap_err()
            .to_string();
        assert!(err.contains("层级过深"), "{err}");
        assert!(!archive.exists(), "失败的打包不应留下半成品归档");
        let size = pack_targz_with_limits(
            src.to_str().unwrap(),
            archive.to_str().unwrap(),
            ArchiveLimits::default(),
        )
        .unwrap();
        assert!(size > 0);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[cfg(unix)]
    #[test]
    fn unix_colon_filename_roundtrips() {
        let out = dest("colon-roundtrip");
        let src = out.join("source");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("app:2024-01-01:12:00.log"), b"ok").unwrap();
        let archive = out.join("colon.tar.gz");
        pack_targz(src.to_str().unwrap(), archive.to_str().unwrap()).unwrap();
        let restored = out.join("restored");
        unpack_targz(archive.to_str().unwrap(), restored.to_str().unwrap()).unwrap();
        assert_eq!(
            std::fs::read(restored.join("source/app:2024-01-01:12:00.log")).unwrap(),
            b"ok"
        );
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn symlink_escape_is_rejected_before_any_write() {
        // 经典 zip-slip：先建指向 /etc 的符号链接，再经该链接写文件。
        let bytes = build_targz(vec![
            (symlink_header("/etc"), "link".into(), vec![]),
            (file_header(4), "link/evil".into(), b"pwn!".to_vec()),
        ]);
        let archive = write_archive("symlink-escape", &bytes);
        let out = dest("symlink-escape");
        let err = unpack_targz(archive.to_str().unwrap(), out.to_str().unwrap());
        assert!(err.is_err(), "含绝对符号链接目标的归档必须被拒绝");
        assert_eq!(
            std::fs::read_dir(&out).unwrap().count(),
            0,
            "校验失败前不应写入任何文件"
        );
        let _ = std::fs::remove_file(&archive);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn hardlink_parent_escape_is_rejected() {
        let bytes = build_targz(vec![(
            hardlink_header("../../etc/passwd"),
            "hl".into(),
            vec![],
        )]);
        let archive = write_archive("hardlink-escape", &bytes);
        let out = dest("hardlink-escape");
        assert!(unpack_targz(archive.to_str().unwrap(), out.to_str().unwrap()).is_err());
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
        let _ = std::fs::remove_file(&archive);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn unpacks_archive_without_explicit_directory_entries() {
        // 回归：归档只有 a/b/c.txt、没有 a/ 与 a/b/ 目录条目时必须解包成功。
        let bytes = build_targz(vec![(
            file_header(5),
            "a/b/c.txt".into(),
            b"hello".to_vec(),
        )]);
        let archive = write_archive("no-dir-entries", &bytes);
        let out = dest("no-dir-entries");
        let count = unpack_targz(archive.to_str().unwrap(), out.to_str().unwrap()).unwrap();
        assert_eq!(count, 1);
        assert_eq!(std::fs::read(out.join("a/b/c.txt")).unwrap(), b"hello");
        let _ = std::fs::remove_file(&archive);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn pack_then_unpack_roundtrip() {
        let archive = write_archive("roundtrip", &[]);
        let out = dest("roundtrip");
        let src = out.join("source");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("f.txt"), b"content").unwrap();
        let size = pack_targz(src.to_str().unwrap(), archive.to_str().unwrap()).unwrap();
        assert!(size > 0);
        let restored = out.join("restored");
        let count = unpack_targz(archive.to_str().unwrap(), restored.to_str().unwrap()).unwrap();
        assert!(count >= 1);
        assert!(restored.join("source/f.txt").exists());
        let _ = std::fs::remove_file(&archive);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[cfg(any(unix, windows))]
    fn make_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link)
        }
    }

    #[test]
    fn pack_does_not_follow_symlinks() {
        let out = dest("pack-symlink");
        let src = out.join("source");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("real.txt"), b"real").unwrap();
        std::fs::write(src.join("secret.txt"), b"must-not-be-packed-via-link").unwrap();
        let link = src.join("link.txt");
        if make_file_symlink(Path::new("secret.txt"), &link).is_err() {
            // Windows 未开启开发者模式/无 symlink 权限时跳过链接断言，但仍验证普通打包。
            let archive = out.join("archive.tar.gz");
            pack_targz(src.to_str().unwrap(), archive.to_str().unwrap()).unwrap();
            let restored = out.join("restored");
            unpack_targz(archive.to_str().unwrap(), restored.to_str().unwrap()).unwrap();
            assert_eq!(
                std::fs::read(restored.join("source/real.txt")).unwrap(),
                b"real"
            );
            let _ = std::fs::remove_dir_all(&out);
            return;
        }
        let archive = out.join("archive.tar.gz");
        pack_targz(src.to_str().unwrap(), archive.to_str().unwrap()).unwrap();
        // 归档中必须存在链接条目本身，且不能包含目标文件内容。
        let file = std::fs::File::open(&archive).unwrap();
        let decoder = GzDecoder::new(file);
        let mut ar = Archive::new(decoder);
        let mut names = Vec::new();
        let mut link_entry_is_symlink = false;
        for entry in ar.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            names.push(path.clone());
            if path.ends_with("link.txt") {
                link_entry_is_symlink = entry.header().entry_type().is_symlink();
                assert_eq!(entry.size(), 0, "符号链接条目不应携带目标文件内容");
            }
        }
        assert!(names.iter().any(|n| n.ends_with("real.txt")));
        assert!(
            link_entry_is_symlink,
            "符号链接应以链接条目打包而非跟随为普通文件: {names:?}"
        );
        let restored = out.join("restored");
        unpack_targz(archive.to_str().unwrap(), restored.to_str().unwrap()).unwrap();
        assert_eq!(
            std::fs::read(restored.join("source/real.txt")).unwrap(),
            b"real"
        );
        assert!(
            std::fs::symlink_metadata(restored.join("source/link.txt"))
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false),
            "解包结果应还原符号链接而不是目标文件"
        );
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn pack_excludes_output_archive_inside_source_dir() {
        let out = dest("pack-self-output");
        let src = out.join("source");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"alpha").unwrap();
        let archive = src.join("archive.tar.gz");
        let size = pack_targz(src.to_str().unwrap(), archive.to_str().unwrap()).unwrap();
        assert!(size > 0);
        let restored = out.join("restored");
        let count = unpack_targz(archive.to_str().unwrap(), restored.to_str().unwrap()).unwrap();
        assert!(count >= 2);
        assert!(restored.join("source/a.txt").exists());
        assert!(
            !restored.join("source/archive.tar.gz").exists(),
            "输出归档自身不应被打包进归档"
        );
        let _ = std::fs::remove_dir_all(&out);
    }
}
