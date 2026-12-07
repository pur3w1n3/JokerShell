//! SFTP 文件系统：实现 jsh-core 的 FileSystem trait。

use async_trait::async_trait;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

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
        // "/" 或 "///"：文件系统根，拒绝。
        return false;
    }
    let last = trimmed.rsplit('/').next().unwrap_or("");
    !last.is_empty() && last != "." && last != ".."
}

/// 递归删除时拼接子项路径：SFTP 线上路径统一 POSIX 分隔符。
fn child_path(parent: &str, name: &str) -> String {
    if parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}/{name}")
    }
}

/// 包装 russh-sftp 会话，提供稳定的文件系统端口实现。
pub struct SftpFileSystem {
    session: SftpSession,
}

impl SftpFileSystem {
    /// 从已建立的 SFTP 会话构造。
    pub fn new(session: SftpSession) -> Self {
        Self { session }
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

    /// 递归删除目录：列出目录项，逐项删除（子目录继续递归），最后删除目录本身。
    ///
    /// 注意：`russh_sftp::client::fs::ReadDir` 迭代器已自动跳过 `.` 与 `..`，
    /// 这里仍显式过滤一次，作为二次防御，避免误删父目录。
    /// SFTP 线上路径始终使用 `/` 分隔，因此子项路径自行拼接即可，
    /// 不依赖服务端是否返回绝对路径（相对路径同样能正确递归）。
    async fn remove_dir_all(&self, path: &str, depth: usize) -> Result<()> {
        // 深度上限：恶意/异常服务端把自引用链接报成目录时，递归必须终止。
        const MAX_DEPTH: usize = 64;
        if depth > MAX_DEPTH {
            return Err(DomainError::protocol(
                "sftp",
                format!("递归删除超过 {MAX_DEPTH} 层，已中止（服务端目录结构异常）"),
            ));
        }
        if !is_safe_remove_path(path) {
            return Err(DomainError::protocol(
                "sftp",
                format!("拒绝删除不安全路径: {path}"),
            ));
        }
        let entries = self
            .session
            .read_dir(path)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("列目录失败: {e}")))?;
        for entry in entries {
            let name = entry.file_name();
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            let child = child_path(path, &name);
            if entry.file_type().is_dir() {
                // 子目录：递归删除（每个子目录路径都会经过安全护栏）。
                // 递归 async 需要 Box::pin 打断无限大小的 future 类型。
                Box::pin(self.remove_dir_all(&child, depth + 1)).await?;
            } else {
                // 普通文件 / 符号链接：只删除条目本身，不跟随链接。
                self.session
                    .remove_file(&child)
                    .await
                    .map_err(|e| DomainError::protocol("sftp", format!("删除失败: {e}")))?;
            }
        }
        // 子项已清空，目录现在为空，可以安全删除。
        self.session
            .remove_dir(path)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("删除目录失败: {e}")))
    }
}

#[async_trait]
impl FileSystem for SftpFileSystem {
    async fn readdir(&self, path: &str) -> Result<Vec<FileEntry>> {
        let entries = self
            .session
            .read_dir(path)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("列目录失败: {e}")))?;
        Ok(entries
            .into_iter()
            .map(|e| FileEntry {
                name: e.file_name(),
                path: e.path(),
                is_dir: e.file_type().is_dir(),
                size: e.metadata().size.unwrap_or(0),
                permissions: None,
                modified_at: None,
            })
            .collect())
    }

    async fn stat(&self, path: &str) -> Result<FileMeta> {
        let meta = self
            .session
            .metadata(path)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("stat 失败: {e}")))?;
        Ok(FileMeta {
            path: path.into(),
            is_dir: meta.file_type().is_dir(),
            size: meta.size.unwrap_or(0),
            permissions: None,
        })
    }

    async fn read(&self, path: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut file = self
            .session
            .open_with_flags(path, OpenFlags::READ)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("打开文件失败: {e}")))?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("定位失败: {e}")))?;
        let mut buf = vec![0u8; len];
        let n = file
            .read(&mut buf)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("读取失败: {e}")))?;
        buf.truncate(n);
        Ok(buf)
    }

    async fn write(&self, path: &str, offset: u64, data: &[u8]) -> Result<()> {
        let flags = if offset == 0 {
            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE
        } else {
            OpenFlags::WRITE
        };
        let mut file = self
            .session
            .open_with_flags(path, flags)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("打开文件失败: {e}")))?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("定位失败: {e}")))?;
        file.write_all(data)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("写入失败: {e}")))?;
        file.flush()
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("刷新失败: {e}")))?;
        Ok(())
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        self.session
            .create_dir(path)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("创建目录失败: {e}")))
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.session
            .rename(from, to)
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("重命名失败: {e}")))
    }

    async fn remove(&self, path: &str) -> Result<()> {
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
            // 目录：递归删除子项后再删除目录本身。
            self.remove_dir_all(path, 0).await
        } else {
            // 符号链接或其它特殊条目：再执行一次 remove_file 以返回真实错误。
            self.session
                .remove_file(path)
                .await
                .map_err(|e| DomainError::protocol("sftp", format!("删除失败: {e}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{child_path, is_safe_remove_path};

    #[test]
    fn rejects_root_dot_and_empty_paths() {
        for p in ["", "/", "///", ".", "..", "./", "../", "/tmp/..", "/tmp/."] {
            assert!(!is_safe_remove_path(p), "应拒绝危险路径: {p}");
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
