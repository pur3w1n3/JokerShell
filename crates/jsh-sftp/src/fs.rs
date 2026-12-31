//! SFTP 文件系统：实现 jsh-core 的 FileSystem trait。

use std::collections::HashSet;

use async_trait::async_trait;
use russh_sftp::client::fs::File as SftpFile;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;

use jsh_core::FileSystem;
use jsh_core::{DomainError, FileEntry, FileMeta, Result};

/// 判断一个路径是否可安全删除。
///
/// 递归删除前用它做护栏，拒绝文件系统根 `/`、空路径以及 `.` / `..`
/// 之类的特殊目录，避免误删整个文件系统或跳到父目录。
fn is_safe_remove_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    // SFTP 线上路径始终用 `/`，这里仍把 `\` 归一化以防误判。
    let normalized = path.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        // "/"、"///"、"\\"：文件系统根，拒绝。
        return false;
    }
    // 任意一段为 "." / ".."（含末尾）都拒绝，避免跳到父目录或指向当前目录。
    if trimmed.split('/').any(|seg| seg == "." || seg == "..") {
        return false;
    }
    let stripped = trimmed.trim_start_matches('/');
    if stripped.is_empty() {
        return false;
    }
    // Windows 盘符根：`C:` / `C:/` / `/C:/`（尾斜杠已被去掉）。
    let bytes = stripped.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    // UNC 根：`//server`、`//server/share`（`\\server\share` 已归一化）。
    if trimmed.starts_with("//") {
        let parts: Vec<&str> = stripped.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() <= 2 {
            return false;
        }
    }
    true
}

/// 递归删除时拼接子项路径：SFTP 线上路径统一 POSIX 分隔符。
fn child_path(parent: &str, name: &str) -> String {
    if parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}/{name}")
    }
}

/// 复用中的远端流式句柄：避免分块读写（transfer / preview）每 64–256KB 重复 OPEN/CLOSE。
struct CachedStream {
    path: String,
    is_write: bool,
    pos: u64,
    file: SftpFile,
}

/// 包装 russh-sftp 会话，提供稳定的文件系统端口实现。
pub struct SftpFileSystem {
    session: SftpSession,
    /// 最多缓存 4 个并发流式句柄（LRU），避免双任务并发上传/下载/预览时互相驱逐。
    streams: Mutex<Vec<CachedStream>>,
}

impl SftpFileSystem {
    /// 从已建立的 SFTP 会话构造。
    pub fn new(session: SftpSession) -> Self {
        Self {
            session,
            streams: Mutex::new(Vec::new()),
        }
    }

    /// 路径被删除/重命名/改权限时释放可能缓存的同路径句柄。
    async fn invalidate_stream(&self, path: &str) {
        let mut guard = self.streams.lock().await;
        guard.retain(|c| c.path != path);
    }

    /// 在已有 SSH 会话上开启 sftp subsystem 并创建会话。
    pub async fn from_session(
        session: &russh::client::Handle<jsh_ssh::SshClientHandle>,
    ) -> Result<Self> {
        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("打开 channel 失败: {e}")))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("请求 sftp 子系统失败: {e}")))?;
        let sftp = SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("创建 SFTP 会话失败: {e}")))?;
        Ok(Self::new(sftp))
    }

    /// 递归删除目录：迭代后序遍历，列出目录项、删除文件/链接、子目录清空后 RMD。
    ///
    /// 注意：`russh_sftp::client::fs::ReadDir` 迭代器已自动跳过 `.` 与 `..`，
    /// 这里仍显式过滤一次，作为二次防御，避免误删父目录。
    /// SFTP 线上路径始终使用 `/` 分隔，因此子项路径自行拼接即可，
    /// 不依赖服务端是否返回绝对路径（相对路径同样能正确递归）。
    ///
    /// 使用显式栈代替递归：深层目录树不会因 64 层深度上限被中途截断；
    /// 同时用已访问集合 + 总条目上限防御恶意服务端把自引用链接报成目录造成的循环。
    async fn remove_dir_all(&self, root: &str) -> Result<()> {
        const MAX_REMOVE_ENTRIES: usize = 1_000_000;
        if !is_safe_remove_path(root) {
            return Err(DomainError::protocol(
                "sftp",
                format!("拒绝删除不安全路径: {root}"),
            ));
        }
        // (路径, expanded)：expanded=false 表示待展开；true 表示子项已删完、可 RMD。
        let mut stack: Vec<(String, bool)> = vec![(root.to_string(), false)];
        let mut visited: HashSet<String> = HashSet::new();
        let mut seen = 0usize;
        while let Some((dir, expanded)) = stack.pop() {
            if expanded {
                self.session
                    .remove_dir(&dir)
                    .await
                    .map_err(|e| DomainError::protocol("sftp", format!("删除目录失败: {e}")))?;
                continue;
            }
            if !is_safe_remove_path(&dir) {
                return Err(DomainError::protocol(
                    "sftp",
                    format!("拒绝删除不安全路径: {dir}"),
                ));
            }
            if !visited.insert(dir.clone()) {
                return Err(DomainError::protocol(
                    "sftp",
                    format!("递归删除检测到重复/循环目录，已中止: {dir}"),
                ));
            }
            seen += 1;
            if seen > MAX_REMOVE_ENTRIES {
                return Err(DomainError::protocol(
                    "sftp",
                    format!("递归删除超过 {MAX_REMOVE_ENTRIES} 个目录上限，已中止"),
                ));
            }
            let entries = self
                .session
                .read_dir(&dir)
                .await
                .map_err(|e| DomainError::protocol("sftp", format!("列目录失败: {e}")))?;
            // 先压入完成标记，再压入子目录：后进先出保证子项先于父目录处理。
            stack.push((dir.clone(), true));
            let mut child_dirs = Vec::new();
            for entry in entries {
                let name = entry.file_name();
                if name.is_empty() || name == "." || name == ".." {
                    continue;
                }
                let child = child_path(&dir, &name);
                if entry.file_type().is_dir() {
                    child_dirs.push(child);
                } else {
                    // 普通文件 / 符号链接：只删除条目本身，不跟随链接。
                    self.session
                        .remove_file(&child)
                        .await
                        .map_err(|e| DomainError::protocol("sftp", format!("删除失败: {e}")))?;
                }
            }
            for child in child_dirs.into_iter().rev() {
                stack.push((child, false));
            }
        }
        Ok(())
    }
}

#[async_trait]
impl FileSystem for SftpFileSystem {
    async fn readdir(&self, path: &str) -> Result<Vec<FileEntry>> {
        // 刷新目录前释放可能打开的写句柄，确保刚写入的新文件已关闭落盘。
        self.streams.lock().await.retain(|c| !c.is_write);
        let entries = self
            .session
            .read_dir(path)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("列目录失败: {e}")))?;
        // 上限保护：如 /usr/bin 含数百个软链时避免逐个 RTT 拖慢整目录加载。
        const MAX_SYMLINK_STATS: usize = 32;
        let mut symlink_stats = 0usize;
        let mut out = Vec::new();
        for e in entries {
            let name = e.file_name();
            let entry_path = e.path();
            let ft = e.file_type();
            let meta = e.metadata();
            let mut is_dir = ft.is_dir();
            let mut size = meta.size.unwrap_or(0);
            let mut permissions = meta.permissions;
            // 符号链接（如 Ubuntu 根目录下 /bin -> usr/bin、/lib -> usr/lib）：
            // 通过 stat（跟随链接）探测目标是否为目录，使目录树能直接展开进入；
            // 死链、无权限或超出上限时静默回退为原条目，不影响整目录加载。
            if ft.is_symlink() && symlink_stats < MAX_SYMLINK_STATS {
                symlink_stats += 1;
                let probe_path = child_path(path, &name);
                if let Ok(target) = self.session.metadata(&probe_path).await {
                    is_dir = target.file_type().is_dir();
                    if let Some(s) = target.size {
                        size = s;
                    }
                    if target.permissions.is_some() {
                        permissions = target.permissions;
                    }
                }
            }
            out.push(FileEntry {
                name,
                path: entry_path,
                is_dir,
                size,
                permissions: permissions.map(|p| format!("{:04o}", p & 0o7777)),
                modified_at: None,
            });
        }
        Ok(out)
    }

    async fn stat(&self, path: &str) -> Result<FileMeta> {
        // 先释放同路径写句柄，确保 stat 读到最新已刷盘大小。
        self.invalidate_stream(path).await;
        let meta = self
            .session
            .metadata(path)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("stat 失败: {e}")))?;
        Ok(FileMeta {
            path: path.into(),
            is_dir: meta.file_type().is_dir(),
            size: meta.size.unwrap_or(0),
            permissions: meta.permissions.map(|p| format!("{:04o}", p & 0o7777)),
        })
    }

    async fn read(&self, path: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        const MAX_CACHED_STREAMS: usize = 4;
        let mut guard = self.streams.lock().await;
        let idx = if let Some(pos) = guard.iter().position(|c| !c.is_write && c.path == path) {
            pos
        } else {
            if guard.len() >= MAX_CACHED_STREAMS {
                guard.remove(0);
            }
            let file = self
                .session
                .open_with_flags(path, OpenFlags::READ)
                .await
                .map_err(|e| DomainError::protocol("sftp", format!("打开文件失败: {e}")))?;
            guard.push(CachedStream {
                path: path.to_string(),
                is_write: false,
                pos: 0,
                file,
            });
            guard.len() - 1
        };
        let cached = &mut guard[idx];
        if cached.pos != offset {
            if let Err(e) = cached.file.seek(std::io::SeekFrom::Start(offset)).await {
                guard.remove(idx);
                return Err(DomainError::protocol("sftp", format!("定位失败: {e}")));
            }
            cached.pos = offset;
        }
        let mut buf = vec![0u8; len];
        match cached.file.read(&mut buf).await {
            Ok(n) => {
                buf.truncate(n);
                cached.pos += n as u64;
                if n == 0 {
                    guard.remove(idx);
                }
                Ok(buf)
            }
            Err(e) => {
                guard.remove(idx);
                Err(DomainError::protocol("sftp", format!("读取失败: {e}")))
            }
        }
    }

    async fn write(&self, path: &str, offset: u64, data: &[u8]) -> Result<()> {
        const MAX_CACHED_STREAMS: usize = 4;
        let mut guard = self.streams.lock().await;
        let idx = if offset > 0 {
            if let Some(pos) = guard.iter().position(|c| c.is_write && c.path == path) {
                pos
            } else {
                if guard.len() >= MAX_CACHED_STREAMS {
                    guard.remove(0);
                }
                let file = self
                    .session
                    .open_with_flags(path, OpenFlags::WRITE)
                    .await
                    .map_err(|e| DomainError::protocol("sftp", format!("打开文件失败: {e}")))?;
                guard.push(CachedStream {
                    path: path.to_string(),
                    is_write: true,
                    pos: 0,
                    file,
                });
                guard.len() - 1
            }
        } else {
            guard.retain(|c| c.path != path);
            if guard.len() >= MAX_CACHED_STREAMS {
                guard.remove(0);
            }
            let file = self
                .session
                .open_with_flags(path, OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE)
                .await
                .map_err(|e| DomainError::protocol("sftp", format!("打开文件失败: {e}")))?;
            guard.push(CachedStream {
                path: path.to_string(),
                is_write: true,
                pos: 0,
                file,
            });
            guard.len() - 1
        };
        let cached = &mut guard[idx];
        if cached.pos != offset {
            if let Err(e) = cached.file.seek(std::io::SeekFrom::Start(offset)).await {
                guard.remove(idx);
                return Err(DomainError::protocol("sftp", format!("定位失败: {e}")));
            }
            cached.pos = offset;
        }
        if let Err(e) = cached.file.write_all(data).await {
            guard.remove(idx);
            return Err(DomainError::protocol("sftp", format!("写入失败: {e}")));
        }
        cached.pos += data.len() as u64;
        if data.is_empty() {
            if let Err(e) = cached.file.flush().await {
                guard.remove(idx);
                return Err(DomainError::protocol("sftp", format!("刷新失败: {e}")));
            }
            guard.remove(idx);
        }
        Ok(())
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        self.session
            .create_dir(path)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("创建目录失败: {e}")))
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.invalidate_stream(from).await;
        self.invalidate_stream(to).await;
        self.session
            .rename(from, to)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("重命名失败: {e}")))
    }

    async fn remove(&self, path: &str) -> Result<()> {
        self.invalidate_stream(path).await;
        // 先按“文件 / 符号链接 / 空目录”尝试：这是绝大多数情况下的快速路径。
        if self.session.remove_file(path).await.is_ok() {
            return Ok(());
        }
        // remove_file 失败通常是目标为非空目录。用 lstat 判断真实类型
        // （不跟随符号链接，避免顺着链接删到目录内容）。
        let meta = self
            .session
            .symlink_metadata(path)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("删除失败: {e}")))?;
        if meta.file_type().is_dir() {
            // 目录：迭代删除子项后再删除目录本身。
            self.remove_dir_all(path).await
        } else {
            // 符号链接或其它特殊条目：再执行一次 remove_file 以返回真实错误。
            self.session
                .remove_file(path)
                .await
                .map_err(|e| DomainError::protocol("sftp", format!("删除失败: {e}")))
        }
    }

    async fn chmod(&self, path: &str, mode: u32) -> Result<()> {
        self.invalidate_stream(path).await;
        let attrs = FileAttributes {
            permissions: Some(mode & 0o7777),
            ..Default::default()
        };
        self.session
            .set_metadata(path, attrs)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("修改权限失败: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::{child_path, is_safe_remove_path};

    #[test]
    fn rejects_root_dot_and_empty_paths() {
        for p in [
            "",
            "/",
            "///",
            "\\",
            "\\\\",
            ".",
            "..",
            "./",
            "../",
            "/tmp/..",
            "/tmp/.",
            "a/../b",
            "a/./b",
        ] {
            assert!(!is_safe_remove_path(p), "应拒绝危险路径: {p}");
        }
    }

    #[test]
    fn rejects_windows_drive_and_unc_roots() {
        for p in [
            "C:",
            "C:/",
            "C:\\",
            "c:",
            "/C:",
            "/C:/",
            "/c:\\",
            "//server",
            "//server/",
            "//server/share",
            "//server/share/",
            r"\\server\share",
            r"\\server\share\",
            r"\\server",
        ] {
            assert!(!is_safe_remove_path(p), "应拒绝根路径: {p}");
        }
        // 非根的正常路径仍允许（包括 UNC 共享下的子路径）。
        for p in [
            r"\\server\share\file.txt",
            "//server/share/sub",
            "/C:/Users/user/file.txt",
            "C:relative-dir",
        ] {
            assert!(is_safe_remove_path(p), "应允许普通路径: {p}");
        }
    }

    #[test]
    fn recursive_child_paths_stay_under_parent() {
        assert_eq!(child_path("/home/u", "a"), "/home/u/a");
        assert_eq!(child_path("/home/u/", "a"), "/home/u/a");
        assert_eq!(child_path("/home/u/a", "b"), "/home/u/a/b");
        // 每一层都仍通过安全护栏，递归不会在上层目录停下。
        for p in ["/home/u", "/home/u/a", "/home/u/a/b", "/home/u/a/b/c"] {
            assert!(is_safe_remove_path(p), "递归路径应安全: {p}");
        }
    }

    #[test]
    fn accepts_normal_file_and_directory_paths() {
        for p in [
            "/home/user/file.txt",
            "/home/user/dir",
            "/home/user/dir/",
            "relative/path",
            "/a/b/c",
        ] {
            assert!(is_safe_remove_path(p), "应允许普通路径: {p}");
        }
    }
}
