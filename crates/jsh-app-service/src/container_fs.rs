//! 容器文件通道：复用当前 SSH 连接，在容器内通过独立 exec 通道执行 POSIX sh
//! 文件操作（列目录 / stat / 读写 / 新建 / 重命名 / 删除 / 改权限 / 流式上传下载）。
//!
//! 容器终端会话登录后位于容器内，宿主 SFTP 只能看到宿主机文件系统；本模块让
//! 文件面板真正落在容器命名空间里，而不是继续显示宿主文件。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use jsh_core::{DomainError, FileEntry, FileMeta, Result};
use russh::ChannelMsg;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::host_targets::HostContainer;
use crate::runtime::SshHandle;

const CHUNK: usize = 64 * 1024;
const META_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_TIMEOUT: Duration = Duration::from_secs(600);
/// 元数据类命令（列目录/stat/mkdir/...）stdout 上限：16 MiB。
const META_STDOUT_CAP: usize = 16 * 1024 * 1024;
/// 元数据/流式命令 stderr 上限：1 MiB。
const META_STDERR_CAP: usize = 1024 * 1024;
/// 单文件读取（cat）stdout 上限：64 MiB。
const READ_FILE_STDOUT_CAP: usize = 64 * 1024 * 1024;
/// 写入/上传命令的 stdout/stderr 上限：1 MiB（它们不需要大量输出）。
const STREAM_STDOUT_CAP: usize = 1024 * 1024;
const STREAM_STDERR_CAP: usize = 1024 * 1024;

/// 会话绑定的容器上下文：用于文件通道与原地重连（重连后继续进入容器）。
#[derive(Clone)]
pub(crate) struct ContainerBinding {
    pub container: HostContainer,
    pub command: String,
}

#[derive(Clone)]
pub(crate) struct ContainerFs {
    handle: Arc<SshHandle>,
    container: HostContainer,
}

struct ExecOutput {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl ExecOutput {
    fn error_text(&self) -> String {
        let stderr = String::from_utf8_lossy(&self.stderr).trim().to_string();
        if !stderr.is_empty() {
            return stderr;
        }
        let stdout = String::from_utf8_lossy(&self.stdout).trim().to_string();
        if !stdout.is_empty() {
            return stdout;
        }
        format!("容器文件命令失败（退出码 {}）", self.code)
    }

    fn into_result(self) -> Result<Self> {
        if self.code == 0 {
            Ok(self)
        } else {
            let msg = self.error_text();
            Err(proto_err(msg))
        }
    }
}

fn proto_err(msg: impl Into<String>) -> DomainError {
    DomainError::protocol("container-fs", msg)
}

fn net_err(msg: impl Into<String>) -> DomainError {
    DomainError::network("container-fs", msg, true)
}

fn user_err(msg: impl Into<String>) -> DomainError {
    DomainError::user(msg)
}

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn validate_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return Err(proto_err("路径不能为空"));
    }
    if path.contains('\0') {
        return Err(proto_err("路径不能包含 NUL 字符"));
    }
    Ok(())
}

fn join_child(dir: &str, name: &str) -> String {
    if dir == "/" || dir.is_empty() {
        format!("/{name}")
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

fn is_safe_remove_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let normalized = path.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    let last = trimmed.rsplit('/').next().unwrap_or("");
    !last.is_empty() && last != "." && last != ".."
}

fn list_script(path: &str) -> String {
    r#"dir=@PATH@
[ -d "$dir" ] || { printf '目录不存在或不是目录' >&2; exit 1; }
prefix="$dir"
[ "$prefix" = "/" ] && prefix=""
for p in "$prefix"/* "$prefix"/.[!.]* "$prefix"/..?*; do
  [ -e "$p" ] || [ -L "$p" ] || continue
  name=${p##*/}
  if [ -d "$p" ]; then kind=d; elif [ -L "$p" ]; then kind=l; elif [ -f "$p" ]; then kind=f; else kind=o; fi
  meta='0|0|0'
  if command -v stat >/dev/null 2>&1; then
    m=$(stat -c '%s|%a|%Y' "$p" 2>/dev/null) && meta="$m"
  fi
  size=${meta%%|*}; rest=${meta#*|}; perm=${rest%%|*}; mtime=${rest#*|}
  printf '%s\000%s\000%s\000%s\000%s\000' "$name" "$kind" "$size" "$perm" "$mtime"
done
"#
    .replace("@PATH@", &sh_quote(path))
}

fn stat_script(path: &str) -> String {
    r#"p=@PATH@
if [ ! -e "$p" ] && [ ! -L "$p" ]; then printf '路径不存在' >&2; exit 1; fi
if [ -d "$p" ]; then kind=d; else kind=f; fi
meta='0|0'
if command -v stat >/dev/null 2>&1; then
  m=$(stat -c '%s|%a' "$p" 2>/dev/null) && meta="$m"
fi
size=${meta%%|*}; perm=${meta#*|}
printf '%s\000%s\000%s\000' "$kind" "$size" "$perm"
"#
    .replace("@PATH@", &sh_quote(path))
}

fn mkdir_script(path: &str) -> String {
    format!("mkdir -p -- {}", sh_quote(path))
}

fn rename_script(from: &str, to: &str) -> String {
    format!("mv -- {} {}", sh_quote(from), sh_quote(to))
}

fn remove_script(path: &str) -> String {
    r#"p=@PATH@
if [ -L "$p" ]; then rm -f -- "$p"
elif [ -d "$p" ]; then rm -rf -- "$p"
elif [ -e "$p" ]; then rm -f -- "$p"
else printf '路径不存在' >&2; exit 1; fi
"#
    .replace("@PATH@", &sh_quote(path))
}

fn chmod_script(path: &str, mode: u32) -> String {
    format!("chmod {:o} -- {}", mode & 0o7777, sh_quote(path))
}

fn parse_num(field: &[u8]) -> u64 {
    std::str::from_utf8(field)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn parse_perm(field: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(field).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let mode = u32::from_str_radix(text, 8).ok()?;
    Some(format!("{:04o}", mode & 0o7777))
}

fn parse_dir_output(dir: &str, bytes: &[u8]) -> Result<Vec<FileEntry>> {
    let mut fields: Vec<&[u8]> = bytes.split(|b| *b == 0).collect();
    while fields.last().is_some_and(|f| f.is_empty()) {
        fields.pop();
    }
    if fields.len() % 5 != 0 {
        return Err(proto_err("容器目录列表响应格式无效"));
    }
    let mut out = Vec::with_capacity(fields.len() / 5);
    for rec in fields.chunks_exact(5) {
        let name = String::from_utf8_lossy(rec[0]).into_owned();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let kind = rec[1].first().copied().unwrap_or(b'f');
        out.push(FileEntry {
            path: join_child(dir, &name),
            name,
            is_dir: kind == b'd',
            size: parse_num(rec[2]),
            permissions: parse_perm(rec[3]),
            modified_at: None,
        });
    }
    Ok(out)
}

fn parse_stat_output(path: &str, bytes: &[u8]) -> Result<FileMeta> {
    let fields: Vec<&[u8]> = bytes.split(|b| *b == 0).collect();
    if fields.len() < 3 {
        return Err(proto_err("容器文件属性响应格式无效"));
    }
    let kind = fields[0].first().copied().unwrap_or(b'f');
    Ok(FileMeta {
        path: path.to_string(),
        is_dir: kind == b'd',
        size: parse_num(fields[1]),
        permissions: parse_perm(fields[2]),
    })
}

impl ContainerFs {
    pub(crate) fn new(handle: Arc<SshHandle>, container: HostContainer) -> Self {
        Self { handle, container }
    }

    async fn run_script_timeout(
        &self,
        script: &str,
        timeout: Duration,
        max_stdout: usize,
    ) -> Result<ExecOutput> {
        let command = self
            .container
            .file_channel_command(script)
            .map_err(DomainError::user)?;
        let work = async {
            let mut channel = self
                .handle
                .channel_open_session()
                .await
                .map_err(|e| net_err(format!("打开容器 exec 通道失败: {e}")))?;
            channel
                .exec(true, command.as_bytes())
                .await
                .map_err(|e| proto_err(format!("发起容器 exec 失败: {e}")))?;
            let _ = channel.eof().await;
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut code: Option<i32> = None;
            loop {
                match channel.wait().await {
                    Some(ChannelMsg::Data { data }) => {
                        if stdout.len().saturating_add(data.len()) > max_stdout {
                            let _ = channel.close().await;
                            return Err(proto_err(format!(
                                "容器文件命令输出超过上限（{max_stdout} 字节）"
                            )));
                        }
                        stdout.extend_from_slice(&data);
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        if stderr.len().saturating_add(data.len()) > META_STDERR_CAP {
                            let _ = channel.close().await;
                            return Err(proto_err(format!(
                                "容器文件命令错误输出超过上限（{META_STDERR_CAP} 字节）"
                            )));
                        }
                        stderr.extend_from_slice(&data);
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => code = Some(exit_status as i32),
                    Some(ChannelMsg::Failure) => return Err(proto_err("远端拒绝执行容器文件命令")),
                    Some(ChannelMsg::Close) => break,
                    None => {
                        if code.is_none() {
                            return Err(net_err("容器文件 exec 通道在返回前关闭"));
                        }
                        break;
                    }
                    _ => {}
                }
            }
            let code = code.ok_or_else(|| net_err("容器文件 exec 通道未返回退出码"))?;
            Ok(ExecOutput {
                code,
                stdout,
                stderr,
            })
        };
        match tokio::time::timeout(timeout, work).await {
            Ok(r) => r,
            Err(_) => Err(user_err("容器文件操作超时")),
        }
    }

    pub(crate) async fn exec_script(&self, script: &str, timeout: Duration) -> Result<()> {
        self.run_script_timeout(script, timeout, META_STDOUT_CAP)
            .await?
            .into_result()
            .map(|_| ())
    }

    pub(crate) async fn readdir(&self, path: &str) -> Result<Vec<FileEntry>> {
        validate_path(path)?;
        let out = self
            .run_script_timeout(&list_script(path), META_TIMEOUT, META_STDOUT_CAP)
            .await?
            .into_result()?;
        parse_dir_output(path, &out.stdout)
    }

    pub(crate) async fn stat(&self, path: &str) -> Result<FileMeta> {
        validate_path(path)?;
        let out = self
            .run_script_timeout(&stat_script(path), META_TIMEOUT, META_STDOUT_CAP)
            .await?
            .into_result()?;
        parse_stat_output(path, &out.stdout)
    }

    pub(crate) async fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        validate_path(path)?;
        let script = format!("cat < {}", sh_quote(path));
        let out = self
            .run_script_timeout(&script, STREAM_TIMEOUT, READ_FILE_STDOUT_CAP)
            .await?
            .into_result()?;
        Ok(out.stdout)
    }

    pub(crate) async fn write_file(&self, path: &str, data: &[u8]) -> Result<()> {
        validate_path(path)?;
        let script = format!("cat > {}", sh_quote(path));
        let command = self
            .container
            .file_channel_command(&script)
            .map_err(DomainError::user)?;
        let data = data.to_vec();
        let work = async {
            let channel = self
                .handle
                .channel_open_session()
                .await
                .map_err(|e| net_err(format!("打开容器 exec 通道失败: {e}")))?;
            channel
                .exec(true, command.as_bytes())
                .await
                .map_err(|e| proto_err(format!("发起容器 exec 失败: {e}")))?;
            let (mut read, write) = channel.split();
            let send = async {
                for chunk in data.chunks(CHUNK) {
                    write
                        .data_bytes(chunk.to_vec())
                        .await
                        .map_err(|e| proto_err(format!("写入容器文件失败: {e}")))?;
                }
                write
                    .eof()
                    .await
                    .map_err(|e| proto_err(format!("结束容器文件写入失败: {e}")))?;
                Ok::<(), DomainError>(())
            };
            let recv = async {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let mut code = None;
                loop {
                    match read.wait().await {
                        Some(ChannelMsg::Data { data }) => {
                            if stdout.len().saturating_add(data.len()) > STREAM_STDOUT_CAP {
                                return Err(proto_err(format!(
                                    "容器文件命令输出超过上限（{STREAM_STDOUT_CAP} 字节）"
                                )));
                            }
                            stdout.extend_from_slice(&data);
                        }
                        Some(ChannelMsg::ExtendedData { data, .. }) => {
                            if stderr.len().saturating_add(data.len()) > STREAM_STDERR_CAP {
                                return Err(proto_err(format!(
                                    "容器文件命令错误输出超过上限（{STREAM_STDERR_CAP} 字节）"
                                )));
                            }
                            stderr.extend_from_slice(&data);
                        }
                        Some(ChannelMsg::ExitStatus { exit_status }) => {
                            code = Some(exit_status as i32)
                        }
                        Some(ChannelMsg::Failure) => {
                            return Err(proto_err("远端拒绝执行容器文件命令"))
                        }
                        Some(ChannelMsg::Close) => break,
                        None => {
                            if code.is_none() {
                                return Err(net_err("容器文件 exec 通道在写入完成前关闭"));
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                let code = code.ok_or_else(|| net_err("容器文件 exec 通道未返回退出码"))?;
                ExecOutput {
                    code,
                    stdout,
                    stderr,
                }
                .into_result()
                .map(|_| ())
            };
            tokio::pin!(send);
            tokio::pin!(recv);
            let early_recv = tokio::select! {
                r = &mut recv => Some(r),
                s = &mut send => {
                    s?;
                    None
                }
            };
            match early_recv {
                Some(r) => r,
                None => recv.await,
            }
        };
        match tokio::time::timeout(STREAM_TIMEOUT, work).await {
            Ok(r) => r,
            Err(_) => Err(user_err("写入容器文件超时")),
        }
    }

    pub(crate) async fn mkdir(&self, path: &str) -> Result<()> {
        validate_path(path)?;
        self.exec_script(&mkdir_script(path), META_TIMEOUT).await
    }

    pub(crate) async fn rename(&self, from: &str, to: &str) -> Result<()> {
        validate_path(from)?;
        validate_path(to)?;
        self.exec_script(&rename_script(from, to), META_TIMEOUT)
            .await
    }

    pub(crate) async fn remove(&self, path: &str) -> Result<()> {
        validate_path(path)?;
        if !is_safe_remove_path(path) {
            return Err(proto_err(format!("拒绝删除不安全路径: {path}")));
        }
        self.exec_script(&remove_script(path), META_TIMEOUT).await
    }

    pub(crate) async fn chmod(&self, path: &str, mode: u32) -> Result<()> {
        validate_path(path)?;
        if mode > 0o7777 {
            return Err(proto_err("权限模式超出范围"));
        }
        self.exec_script(&chmod_script(path, mode), META_TIMEOUT)
            .await
    }

    /// 把本地文件流式写入容器内路径（stdin），每块回调进度；回调返回 false 表示暂停/取消。
    pub(crate) async fn upload_local_file(
        &self,
        local: &Path,
        remote: &str,
        mut progress: Option<&mut (dyn FnMut(u64) -> bool + Send)>,
    ) -> Result<u64> {
        validate_path(remote)?;
        let script = format!("cat > {}", sh_quote(remote));
        let command = self
            .container
            .file_channel_command(&script)
            .map_err(DomainError::user)?;
        let work = async {
            let mut file = tokio::fs::File::open(local)
                .await
                .map_err(|e| user_err(format!("打开本地文件失败: {e}")))?;
            let channel = self
                .handle
                .channel_open_session()
                .await
                .map_err(|e| net_err(format!("打开容器 exec 通道失败: {e}")))?;
            channel
                .exec(true, command.as_bytes())
                .await
                .map_err(|e| proto_err(format!("发起容器 exec 失败: {e}")))?;
            let (mut read, write) = channel.split();
            let send = async {
                let mut buf = vec![0u8; CHUNK];
                let mut done = 0u64;
                loop {
                    let n = match file.read(&mut buf).await {
                        Ok(n) => n,
                        Err(e) => {
                            let _ = write.close().await;
                            return Err(user_err(format!("读取本地文件失败: {e}")));
                        }
                    };
                    if n == 0 {
                        break;
                    }
                    if let Err(e) = write.data_bytes(buf[..n].to_vec()).await {
                        return Err(proto_err(format!("写入容器文件失败: {e}")));
                    }
                    done += n as u64;
                    if let Some(hook) = progress.as_deref_mut() {
                        if !hook(done) {
                            let _ = write.close().await;
                            return Err(user_err("传输已暂停或取消"));
                        }
                    }
                }
                write
                    .eof()
                    .await
                    .map_err(|e| proto_err(format!("结束容器文件写入失败: {e}")))?;
                Ok::<u64, DomainError>(done)
            };
            let recv = async {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let mut code = None;
                loop {
                    match read.wait().await {
                        Some(ChannelMsg::Data { data }) => {
                            if stdout.len().saturating_add(data.len()) > STREAM_STDOUT_CAP {
                                return Err(proto_err(format!(
                                    "容器文件命令输出超过上限（{STREAM_STDOUT_CAP} 字节）"
                                )));
                            }
                            stdout.extend_from_slice(&data);
                        }
                        Some(ChannelMsg::ExtendedData { data, .. }) => {
                            if stderr.len().saturating_add(data.len()) > STREAM_STDERR_CAP {
                                return Err(proto_err(format!(
                                    "容器文件命令错误输出超过上限（{STREAM_STDERR_CAP} 字节）"
                                )));
                            }
                            stderr.extend_from_slice(&data);
                        }
                        Some(ChannelMsg::ExitStatus { exit_status }) => {
                            code = Some(exit_status as i32)
                        }
                        Some(ChannelMsg::Failure) => {
                            return Err(proto_err("远端拒绝执行容器文件命令"))
                        }
                        Some(ChannelMsg::Close) => break,
                        None => {
                            if code.is_none() {
                                return Err(net_err("容器文件 exec 通道在写入完成前关闭"));
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                let code = code.ok_or_else(|| net_err("容器文件 exec 通道未返回退出码"))?;
                ExecOutput {
                    code,
                    stdout,
                    stderr,
                }
                .into_result()
                .map(|_| ())
            };
            tokio::pin!(send);
            tokio::pin!(recv);
            let mut done = 0u64;
            let early_recv = tokio::select! {
                r = &mut recv => Some(r),
                s = &mut send => {
                    done = s?;
                    None
                }
            };
            match early_recv {
                Some(r) => {
                    r?;
                    Ok(done)
                }
                None => {
                    recv.await?;
                    Ok(done)
                }
            }
        };
        match tokio::time::timeout(STREAM_TIMEOUT, work).await {
            Ok(r) => r,
            Err(_) => Err(user_err("上传到容器超时")),
        }
    }

    /// 把容器内文件流式读取到本地路径（stdout），每块回调进度；回调返回 false 表示暂停/取消。
    ///
    /// 先写入同目录随机临时文件，完整成功后再重命名覆盖目标；任何错误/取消只清理临时文件，
    /// 绝不提前截断或误删已有本地文件。
    pub(crate) async fn download_remote_file(
        &self,
        remote: &str,
        local: &Path,
        mut progress: Option<&mut (dyn FnMut(u64) -> bool + Send)>,
    ) -> Result<u64> {
        validate_path(remote)?;
        let script = format!("cat < {}", sh_quote(remote));
        let command = self
            .container
            .file_channel_command(&script)
            .map_err(DomainError::user)?;
        // 记录原目标权限，成功替换时尽量保留（Windows 为只读标志，尽力而为）。
        let existing_perms = tokio::fs::metadata(local)
            .await
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.permissions());
        let (temp_path, mut file) = create_download_part(local)
            .await
            .map_err(|e| user_err(format!("创建本地临时文件失败: {e}")))?;
        let work = async {
            let mut channel = self
                .handle
                .channel_open_session()
                .await
                .map_err(|e| net_err(format!("打开容器 exec 通道失败: {e}")))?;
            channel
                .exec(true, command.as_bytes())
                .await
                .map_err(|e| proto_err(format!("发起容器 exec 失败: {e}")))?;
            let _ = channel.eof().await;
            let mut stderr = Vec::new();
            let mut code: Option<i32> = None;
            let mut done = 0u64;
            loop {
                match channel.wait().await {
                    Some(ChannelMsg::Data { data }) => {
                        if let Err(e) = file.write_all(&data).await {
                            let _ = channel.close().await;
                            return Err(user_err(format!("写入本地文件失败: {e}")));
                        }
                        done += data.len() as u64;
                        if let Some(hook) = progress.as_deref_mut() {
                            if !hook(done) {
                                let _ = channel.close().await;
                                return Err(user_err("传输已暂停或取消"));
                            }
                        }
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        if stderr.len().saturating_add(data.len()) > META_STDERR_CAP {
                            let _ = channel.close().await;
                            return Err(proto_err(format!(
                                "容器文件命令错误输出超过上限（{META_STDERR_CAP} 字节）"
                            )));
                        }
                        stderr.extend_from_slice(&data);
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => code = Some(exit_status as i32),
                    Some(ChannelMsg::Failure) => {
                        let _ = channel.close().await;
                        return Err(proto_err("远端拒绝执行容器文件命令"));
                    }
                    Some(ChannelMsg::Close) => break,
                    None => {
                        if code.is_none() {
                            return Err(net_err("容器文件 exec 通道在下载完成前关闭"));
                        }
                        break;
                    }
                    _ => {}
                }
            }
            file.flush()
                .await
                .map_err(|e| user_err(format!("刷新本地文件失败: {e}")))?;
            file.sync_all()
                .await
                .map_err(|e| user_err(format!("同步本地文件失败: {e}")))?;
            let code = code.ok_or_else(|| net_err("容器文件 exec 通道未返回退出码"))?;
            ExecOutput {
                code,
                stdout: Vec::new(),
                stderr,
            }
            .into_result()?;
            Ok(done)
        };
        let result = match tokio::time::timeout(STREAM_TIMEOUT, work).await {
            Ok(r) => r,
            Err(_) => Err(user_err("从容器下载超时")),
        };
        // 先关闭临时文件句柄，再删除/替换目标（Windows 必须）。
        drop(file);
        match result {
            Ok(done) => {
                if let Err(e) = commit_download_part(&temp_path, local, existing_perms).await {
                    let _ = tokio::fs::remove_file(&temp_path).await;
                    return Err(user_err(format!("替换本地文件失败: {e}")));
                }
                Ok(done)
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&temp_path).await;
                Err(e)
            }
        }
    }
}

/// 生成本地下载临时文件路径：与目标同目录、固定短随机名（不拼接原文件名，
/// 避免长文件名触发 ENAMETOOLONG），且不覆盖已有文件。
fn download_part_path(local: &Path) -> std::path::PathBuf {
    let parent = local
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!(".jsh-{:016x}.part", rand::random::<u64>()))
}

async fn create_download_part(
    local: &Path,
) -> std::io::Result<(std::path::PathBuf, tokio::fs::File)> {
    for _ in 0..8 {
        let temp = download_part_path(local);
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .await
        {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "随机临时文件名冲突",
    ))
}

/// 原子替换目标文件：
/// - Unix: `rename` 原子覆盖；
/// - Windows: 先尝试 `rename`（MoveFileEx 替换），失败且目标是普通文件时回退为
///   同目录随机备份交换，成功删备份、失败恢复，避免丢失原文件。
async fn replace_file_atomic(temp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        tokio::fs::rename(temp, dest).await
    }
    #[cfg(windows)]
    {
        match tokio::fs::rename(temp, dest).await {
            Ok(()) => Ok(()),
            Err(first_err) => {
                let is_file = tokio::fs::symlink_metadata(dest)
                    .await
                    .map(|m| m.is_file())
                    .unwrap_or(false);
                if !is_file {
                    return Err(first_err);
                }
                let parent = dest
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let mut backup =
                    parent.join(format!(".jsh-bak-{:016x}.tmp", rand::random::<u64>()));
                for _ in 0..8 {
                    if !tokio::fs::try_exists(&backup).await.unwrap_or(false) {
                        break;
                    }
                    backup = parent.join(format!(".jsh-bak-{:016x}.tmp", rand::random::<u64>()));
                }
                tokio::fs::rename(dest, &backup).await?;
                match tokio::fs::rename(temp, dest).await {
                    Ok(()) => {
                        let _ = tokio::fs::remove_file(&backup).await;
                        Ok(())
                    }
                    Err(second_err) => {
                        let _ = tokio::fs::rename(&backup, dest).await;
                        Err(second_err)
                    }
                }
            }
        }
    }
}

/// 提交下载临时文件：尽量恢复原目标权限后再原子替换。
async fn commit_download_part(
    temp: &Path,
    local: &Path,
    existing_perms: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    if let Some(perms) = existing_perms {
        let _ = tokio::fs::set_permissions(temp, perms).await;
    }
    replace_file_atomic(temp, local).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nul_delimited_directory_output() {
        let mut bytes = Vec::new();
        for (name, kind, size, perm, mtime) in [
            ("bin", "d", "4096", "755", "1700000000"),
            ("a b.txt", "f", "12", "644", "1700000001"),
            ("link", "l", "5", "777", "1700000002"),
        ] {
            for field in [name, kind, size, perm, mtime] {
                bytes.extend_from_slice(field.as_bytes());
                bytes.push(0);
            }
        }
        let entries = parse_dir_output("/", &bytes).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "bin");
        assert_eq!(entries[0].path, "/bin");
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].size, 4096);
        assert_eq!(entries[0].permissions.as_deref(), Some("0755"));
        assert_eq!(entries[1].name, "a b.txt");
        assert_eq!(entries[1].path, "/a b.txt");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].permissions.as_deref(), Some("0644"));
        assert_eq!(entries[2].name, "link");
        assert!(!entries[2].is_dir);
    }

    #[test]
    fn parses_stat_output_and_rejects_malformed() {
        let meta = parse_stat_output("/etc/passwd", b"f\0 123 \0010644\0").unwrap();
        assert_eq!(meta.path, "/etc/passwd");
        assert!(!meta.is_dir);
        assert_eq!(meta.size, 123);
        assert_eq!(meta.permissions.as_deref(), Some("0644"));

        let dir = parse_stat_output("/tmp", b"d\0004096\0001777\0").unwrap();
        assert!(dir.is_dir);
        assert_eq!(dir.permissions.as_deref(), Some("1777"));

        assert!(parse_stat_output("/x", b"only-two\0").is_err());
    }

    #[test]
    fn quotes_paths_and_guards_removal() {
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
        let script = list_script("/tmp/a'b");
        assert!(script.contains("dir='/tmp/a'\\''b'"));
        assert!(stat_script("/tmp/a'b").contains("p='/tmp/a'\\''b'"));
        assert!(remove_script("/tmp/x").contains("p='/tmp/x'"));

        assert!(!is_safe_remove_path(""));
        assert!(!is_safe_remove_path("/"));
        assert!(!is_safe_remove_path("///"));
        assert!(!is_safe_remove_path("/tmp/."));
        assert!(!is_safe_remove_path("/tmp/.."));
        assert!(is_safe_remove_path("/tmp/foo"));
        assert!(is_safe_remove_path("relative/file.txt"));
    }

    #[test]
    fn script_commands_use_double_dash_before_operands() {
        assert!(mkdir_script("-x").contains("mkdir -p -- "));
        assert!(rename_script("a", "-b").contains("mv -- "));
        assert!(remove_script("/tmp/x").contains("rm -f -- \"$p\""));
        assert!(chmod_script("/tmp/x", 0o644).contains("chmod 644 -- "));
    }

    #[test]
    fn download_part_path_is_sibling_short_and_random() {
        let local = Path::new("/tmp/out/file.bin");
        let a = download_part_path(local);
        let b = download_part_path(local);
        assert_ne!(a, b, "临时文件名必须随机唯一");
        assert_eq!(a.parent(), local.parent());
        let name = a.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".jsh-"), "name={name}");
        assert!(name.ends_with(".part"), "name={name}");
        assert!(name.len() <= 32, "临时文件名必须短且有界: {name}");

        let long = Path::new("/tmp/out").join("a".repeat(250));
        let long_temp = download_part_path(&long);
        assert_eq!(long_temp.parent(), long.parent());
        let long_name = long_temp.file_name().unwrap().to_string_lossy();
        assert!(long_name.len() <= 32, "长文件名不应撑爆临时名: {long_name}");

        let fallback = download_part_path(Path::new(""));
        assert!(fallback
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".jsh-"));
    }

    #[tokio::test]
    async fn download_commit_handles_long_filename_and_replaces_existing() {
        let dir = std::env::temp_dir().join(format!(
            "jsh-cfs-test-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        // 接近常见 255 字节文件名上限的目标：旧实现拼接前缀会 ENAMETOOLONG。
        let local = dir.join(format!("a{}.bin", "b".repeat(236)));
        tokio::fs::write(&local, b"OLD").await.unwrap();

        let (temp, mut file) = create_download_part(&local).await.unwrap();
        assert_eq!(temp.parent(), local.parent());
        assert!(temp.file_name().unwrap().to_string_lossy().len() <= 32);
        file.write_all(b"NEW-CONTENT").await.unwrap();
        file.flush().await.unwrap();
        drop(file);

        #[cfg(unix)]
        let perms = {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(&local, perms.clone()).unwrap();
            Some(perms)
        };
        #[cfg(not(unix))]
        let perms = None;

        commit_download_part(&temp, &local, perms).await.unwrap();
        assert_eq!(tokio::fs::read(&local).await.unwrap(), b"NEW-CONTENT");
        assert!(!tokio::fs::try_exists(&temp).await.unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&local)
                .await
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "替换后应保留原目标权限");
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
