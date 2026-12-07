//! tar.gz 打包/解包：用于压缩传输（本地目录 ↔ 单个归档文件）。
//! 走 flate2 + tar，纯 Rust，无外部进程依赖。

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use jsh_core::{DomainError, Result};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder, Header};

/// 单归档允许的最大条目数（防止条目炸弹）。
const MAX_ENTRIES: usize = 10_000;
/// 单归档允许的最大解压总字节数（防止解压炸弹）。
const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;

/// 校验归档条目路径（以及符号/硬链接目标）：拒绝绝对路径、`..`、盘符前缀。
/// 纯函数，便于单测覆盖各种穿越写法。
fn validate_entry_path(path: &Path, link_name: Option<&Path>) -> Result<()> {
    fn unsafe_path(p: &Path) -> bool {
        p.as_os_str().is_empty()
            || p.is_absolute()
            || p.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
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
/// 防止经由已存在的符号链接跳出目标目录。
fn ensure_parent_within(dest_root: &Path, parent: &Path) -> Result<()> {
    let mut current = dest_root.to_path_buf();
    for comp in parent.components() {
        match comp {
            Component::Normal(part) => current.push(part),
            Component::CurDir => continue,
            // 路径已在第一遍扫描中校验，这里只做防御性拒绝。
            _ => return Err(DomainError::user("归档包含不安全路径，已拒绝解包")),
        }
        std::fs::create_dir_all(&current)
            .map_err(|e| DomainError::storage(format!("创建解包目录失败: {e}")))?;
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

/// 把本地路径（文件或目录）打包为 .tar.gz。
pub fn pack_targz(source: &str, output: &str) -> Result<u64> {
    let src = Path::new(source);
    if !src.exists() {
        return Err(DomainError::user(format!("路径不存在: {source}")));
    }
    let file = std::fs::File::create(output)
        .map_err(|e| DomainError::storage(format!("创建归档失败: {e}")))?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    let base = src
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "data".into());
    if src.is_dir() {
        builder
            .append_dir_all(&base, src)
            .map_err(|e| DomainError::storage(format!("打包目录失败: {e}")))?;
    } else {
        let mut f = std::fs::File::open(src)
            .map_err(|e| DomainError::storage(format!("打开文件失败: {e}")))?;
        let len = std::fs::metadata(src)
            .map_err(|e| DomainError::storage(format!("读取文件大小失败: {e}")))?
            .len();
        let mut header = Header::new_gnu();
        header.set_size(len);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, &base, &mut f)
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
pub fn unpack_targz(archive: &str, dest: &str) -> Result<usize> {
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
        if count >= MAX_ENTRIES {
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
        if total_bytes > MAX_TOTAL_BYTES {
            return Err(DomainError::user("归档解压总大小超过上限，已拒绝解包"));
        }
        count += 1;
    }

    // ── 第二遍：实际解包 ─────────────────────────────────────────────────
    let file = std::fs::File::open(archive)
        .map_err(|e| DomainError::storage(format!("打开归档失败: {e}")))?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);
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
        if let Some(parent) = path.parent() {
            ensure_parent_within(&dest_root, parent)?;
        }
        let unpacked = entry
            .unpack_in(&dest_root)
            .map_err(|e| DomainError::storage(format!("解包失败: {e}")))?;
        if !unpacked {
            return Err(DomainError::user("归档包含不安全路径，已拒绝解包"));
        }
    }
    Ok(count)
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
}
