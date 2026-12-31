//! WinSCP 式 SFTP 提权：不再用 `sftp` 子系统，而是经 exec 跑
//! `sudo -S sftp-server`，把 SFTP 服务端本身以 root 权限运行——
//! 解决「终端可 sudo、SFTP 权限不对等」的经典问题。
//!
//! 口令探测：`sudo -S` 把口令提示写到 stderr；russh channel 的 stderr
//! 以 ExtendedData 到达。这里以显式哨兵（sudo 提示 / SUDO_EXIT / SFTP
//! 版本报文）判断状态，而不是固定短超时猜测 NOPASSWD，慢 PAM/LDAP/2FA
//! 场景下也能等到口令提示；在真正收到 SFTP 版本报文前绝不把仍在等待
//! 输入的 sudo 通道交给 SFTP 协议层。

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use russh_sftp::client::SftpSession;
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use jsh_core::{DomainError, Result};

const PROMPT_MARKER: &str = "[JSHELL-SUDO]";
const SUDO_EXIT_MARKER: &str = "SUDO_EXIT:";
const MAX_PROBE_BYTES: usize = 64 * 1024;
const MAX_PENDING_STDOUT: usize = 1024 * 1024;

/// sudo SFTP 探测/初始化超时配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SudoSftpConfig {
    /// 等待 sudo 提示 / SFTP 版本报文 / SUDO_EXIT 的最长时间。
    /// 必须覆盖慢速 PAM/LDAP/2FA 认证，默认 15 秒。
    pub probe_timeout: Duration,
    /// 收到 SFTP 版本报文后，等待 SFTP 会话初始化/根目录读取的超时。
    pub sftp_init_timeout: Duration,
}

impl Default for SudoSftpConfig {
    fn default() -> Self {
        Self {
            probe_timeout: Duration::from_secs(15),
            sftp_init_timeout: Duration::from_secs(15),
        }
    }
}

/// 把外部传入的 sftp-server 路径变成可安全拼进远端 shell 命令的字面量。
///
/// 白名单：必须是绝对路径，字符集仅 `[A-Za-z0-9_./-]`，且分量不得为 `.` / `..`。
/// 白名单排除了单引号等所有 shell 元字符，因此用单引号包裹即可安全传参。
/// None 时使用内置常量命令（不含任何外部输入）。
fn sanitized_server_literal(path: Option<&str>) -> Result<String> {
    const DEFAULT: &str = "$(for p in /usr/lib/openssh/sftp-server /usr/lib/ssh/sftp-server /usr/libexec/sftp-server /usr/lib/sftp-server /usr/libexec/openssh/sftp-server; do [ -x \"$p\" ] && { echo \"$p\"; break; }; done)";
    match path {
        None => Ok(DEFAULT.to_string()),
        Some(p) => {
            let charset_ok = !p.is_empty()
                && p.starts_with('/')
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '-'));
            let components_ok = p.split('/').all(|c| c != "." && c != "..");
            if !charset_ok || !components_ok {
                return Err(DomainError::user(
                    "sftp-server 路径非法：仅允许绝对路径及 [A-Za-z0-9_./-] 字符",
                ));
            }
            Ok(format!("'{p}'"))
        }
    }
}

/// 提示是否已出现在收集到的 stderr（含迟到/分片片段）中。
#[cfg(test)]
fn has_prompt(bytes: &[u8]) -> bool {
    prompt_count(bytes) > 0
}

/// 统计 stderr 中 sudo 提示标记出现次数（用于区分「初次提示」与
/// 注入口令后再次出现的错误口令重试提示）。
fn prompt_count(bytes: &[u8]) -> usize {
    String::from_utf8_lossy(bytes)
        .match_indices(PROMPT_MARKER)
        .count()
}

fn has_sudo_exit(bytes: &[u8]) -> bool {
    String::from_utf8_lossy(bytes).contains(SUDO_EXIT_MARKER)
}

/// 是否已收到 sftp-server 的 SFTP 版本报文（SSH_FXP_VERSION = 2）。
/// 完整报文头：4 字节大端长度（>=5）+ 1 字节类型 2 + 4 字节版本号。
fn sftp_version_seen(stdout: &[u8]) -> bool {
    if stdout.len() < 9 {
        return false;
    }
    let len = u32::from_be_bytes([stdout[0], stdout[1], stdout[2], stdout[3]]);
    stdout[4] == 2 && (5..=64 * 1024).contains(&len)
}

/// 探测阶段累积的 stderr/stdout。所有哨兵判断都基于累积缓冲，
/// 因此标记跨 SSH 数据块分片时不会漏判。
#[derive(Debug, Default)]
struct ProbeBuffers {
    stderr: Vec<u8>,
    stdout: Vec<u8>,
}

impl ProbeBuffers {
    fn push_stderr(&mut self, data: &[u8]) {
        self.stderr.extend_from_slice(data);
    }

    fn push_stdout(&mut self, data: &[u8]) {
        self.stdout.extend_from_slice(data);
    }

    fn exited(&self) -> bool {
        has_sudo_exit(&self.stderr)
    }

    fn prompts(&self) -> usize {
        prompt_count(&self.stderr)
    }

    fn sftp_ready(&self) -> bool {
        sftp_version_seen(&self.stdout)
    }
}

/// 探测阶段可能已经读到 sftp-server 的 stdout（SFTP 报文）。把这些字节
/// 缓存在前缀里，交还通道时先读缓存再读 channel 流，避免丢包。
struct PrefixedStream<S> {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: S,
}

impl<S> PrefixedStream<S> {
    fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix: std::io::Cursor::new(prefix),
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let pos = this.prefix.position() as usize;
        if pos < this.prefix.get_ref().len() {
            return Pin::new(&mut this.prefix).poll_read(cx, buf);
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

fn stderr_diag(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 在已认证 SSH 会话上创建 sudo 提权的 SFTP 文件系统。
///
/// - `sudo_password`: sudo 口令；`None` 时假定 NOPASSWD（免密 sudo）。
/// - `sftp_server_path`: sftp-server 可执行文件；None 时自动探测常见路径。
pub async fn from_session_with_sudo(
    session: &russh::client::Handle<jsh_ssh::SshClientHandle>,
    sudo_password: Option<&str>,
    sftp_server_path: Option<&str>,
) -> Result<SftpFileSystem> {
    from_session_with_sudo_config(
        session,
        sudo_password,
        sftp_server_path,
        SudoSftpConfig::default(),
    )
    .await
}

/// 同 [`from_session_with_sudo`]，但可配置探测/初始化超时（例如更慢的
/// PAM/LDAP/2FA 环境）。
pub async fn from_session_with_sudo_config(
    session: &russh::client::Handle<jsh_ssh::SshClientHandle>,
    sudo_password: Option<&str>,
    sftp_server_path: Option<&str>,
    config: SudoSftpConfig,
) -> Result<SftpFileSystem> {
    let mut channel = session
        .channel_open_session()
        .await
        .map_err(|e| DomainError::protocol("sftp", format!("打开 channel 失败: {e}")))?;

    // sftp-server 路径：外部传入值必须过白名单并单引号转义，防止 root 命令注入。
    let server_cmd = sanitized_server_literal(sftp_server_path)?;
    let exec_cmd = format!(
        // stderr 追加退出码回显（诊断用；sftp-server 正常运行时不退出、不产生该行）
        "sudo -S -p '{PROMPT_MARKER}' {server_cmd}; echo \"SUDO_EXIT:$?\" >&2"
    );
    channel
        .exec(true, exec_cmd.as_bytes())
        .await
        .map_err(|e| DomainError::protocol("sftp", format!("启动 sudo sftp-server 失败: {e}")))?;

    let mut writer = channel.make_writer();
    let mut bufs = ProbeBuffers::default();
    let mut prompted = false;

    // 阶段 1：等到显式哨兵——sudo 口令提示、SUDO_EXIT 或 SFTP 版本报文。
    // 不能用固定短超时假定 NOPASSWD：慢 PAM/LDAP/2FA 可能十几秒后才出现提示。
    let probe_deadline = tokio::time::Instant::now() + config.probe_timeout;
    loop {
        if bufs.exited() {
            return Err(DomainError::protocol(
                "sftp",
                format!("sudo 已退出：{}", stderr_diag(&bufs.stderr)),
            ));
        }
        if bufs.prompts() > 0 {
            prompted = true;
            break;
        }
        if bufs.sftp_ready() {
            break;
        }
        if bufs.stderr.len() > MAX_PROBE_BYTES {
            return Err(DomainError::protocol(
                "sftp",
                format!(
                    "sudo 探测输出过多（超过 {MAX_PROBE_BYTES} 字节）：{}",
                    stderr_diag(&bufs.stderr[..MAX_PROBE_BYTES.min(bufs.stderr.len())])
                ),
            ));
        }
        if bufs.stdout.len() > MAX_PENDING_STDOUT {
            return Err(DomainError::protocol(
                "sftp",
                "sudo 探测阶段 stdout 数据过多且不是合法 SFTP 版本报文",
            ));
        }
        let left = probe_deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Err(DomainError::protocol(
                "sftp",
                format!(
                    "等待 sudo 提示或 sftp-server 启动超时（{} ms）—— sudo stderr: {:?}",
                    config.probe_timeout.as_millis(),
                    stderr_diag(&bufs.stderr)
                ),
            ));
        }
        match tokio::time::timeout(left, channel.wait()).await {
            Ok(Some(russh::ChannelMsg::ExtendedData { data, .. })) => {
                bufs.push_stderr(&data);
            }
            Ok(Some(russh::ChannelMsg::Data { data })) => {
                bufs.push_stdout(&data);
            }
            Ok(Some(russh::ChannelMsg::Close)) | Ok(None) => {
                return Err(DomainError::protocol(
                    "sftp",
                    format!(
                        "sudo 会话被关闭（口令错误/命令失败？）—— sudo stderr: {:?}",
                        stderr_diag(&bufs.stderr)
                    ),
                ));
            }
            Ok(Some(msg)) => {
                tracing::debug!("sudo probe: 其他消息 {:?}", msg);
            }
            Err(_) => {
                return Err(DomainError::protocol(
                    "sftp",
                    format!(
                        "等待 sudo 提示或 sftp-server 启动超时（{} ms）—— sudo stderr: {:?}",
                        config.probe_timeout.as_millis(),
                        stderr_diag(&bufs.stderr)
                    ),
                ));
            }
        }
    }

    if prompted {
        let Some(password) = sudo_password else {
            return Err(DomainError::protocol(
                "sftp",
                "sudo 要求输入口令，但未提供 sudo 密码",
            ));
        };
        let prompts_before = bufs.prompts();
        // 注入口令（sudo -S 从 stdin 读一行）。
        let mut pw = password.to_string();
        pw.push('\n');
        tokio::time::timeout(config.probe_timeout, writer.write_all(pw.as_bytes()))
            .await
            .map_err(|_| DomainError::protocol("sftp", "写入 sudo 口令超时"))?
            .map_err(|e| DomainError::protocol("sftp", format!("写入 sudo 口令失败: {e}")))?;

        // 阶段 2：注入口令后继续等到显式哨兵——SFTP 版本报文、错误口令重试提示
        // 或 SUDO_EXIT。始终检查累积缓冲，避免提示/退出标记跨 chunk 漏判。
        // 超时也不能把仍在等待的 sudo 交给 SFTP 流。
        let auth_deadline = tokio::time::Instant::now() + config.probe_timeout;
        loop {
            if bufs.exited() {
                return Err(DomainError::protocol(
                    "sftp",
                    format!("sudo 已退出：{}", stderr_diag(&bufs.stderr)),
                ));
            }
            if bufs.prompts() > prompts_before {
                return Err(DomainError::protocol(
                    "sftp",
                    "sudo 口令错误（服务器再次要求输入口令）",
                ));
            }
            if bufs.sftp_ready() {
                break;
            }
            if bufs.stderr.len() > MAX_PROBE_BYTES {
                return Err(DomainError::protocol(
                    "sftp",
                    format!(
                        "sudo 认证输出过多（超过 {MAX_PROBE_BYTES} 字节）：{}",
                        stderr_diag(&bufs.stderr[..MAX_PROBE_BYTES.min(bufs.stderr.len())])
                    ),
                ));
            }
            if bufs.stdout.len() > MAX_PENDING_STDOUT {
                return Err(DomainError::protocol(
                    "sftp",
                    "sudo 认证后 stdout 数据过多且不是合法 SFTP 版本报文",
                ));
            }
            let left = auth_deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(DomainError::protocol(
                    "sftp",
                    format!(
                        "等待 sftp-server 启动超时（{} ms，可能 PAM/2FA 较慢或口令错误）—— sudo stderr: {:?}",
                        config.probe_timeout.as_millis(),
                        stderr_diag(&bufs.stderr)
                    ),
                ));
            }
            match tokio::time::timeout(left, channel.wait()).await {
                Ok(Some(russh::ChannelMsg::ExtendedData { data, .. })) => {
                    bufs.push_stderr(&data);
                }
                Ok(Some(russh::ChannelMsg::Data { data })) => {
                    bufs.push_stdout(&data);
                }
                Ok(Some(russh::ChannelMsg::Close)) | Ok(None) => {
                    return Err(DomainError::protocol(
                        "sftp",
                        format!(
                            "sudo 通道 EOF：{}",
                            stderr_diag(&bufs.stderr)
                        ),
                    ));
                }
                Ok(Some(msg)) => {
                    tracing::debug!("sudo auth probe: 其他消息 {:?}", msg);
                }
                Err(_) => {
                    return Err(DomainError::protocol(
                        "sftp",
                        format!(
                            "等待 sftp-server 启动超时（{} ms，可能 PAM/2FA 较慢或口令错误）—— sudo stderr: {:?}",
                            config.probe_timeout.as_millis(),
                            stderr_diag(&bufs.stderr)
                        ),
                    ));
                }
            }
        }
    } else if sudo_password.is_some() {
        // 免密场景不要把口令注入 sftp 协议流。
        tracing::debug!("sudo 未提示口令（NOPASSWD/缓存），跳过口令注入");
    }

    // 已确认收到 SFTP 版本报文，提示已全部消费，交还通道给 SFTP 会话。
    // 先丢弃独立 writer，避免与 into_stream 的发送端并存。
    drop(writer);
    tracing::info!("sudo probe: 完成，交出通道给 SFTP 会话");
    let stream = PrefixedStream::new(bufs.stdout, channel.into_stream());
    let sftp = tokio::time::timeout(config.sftp_init_timeout, SftpSession::new(stream))
        .await
        .map_err(|_| DomainError::protocol("sftp", "创建 SFTP 会话超时（sudo 可能仍在等待口令）"))?
        .map_err(|e| DomainError::protocol("sftp", format!("创建 SFTP 会话失败: {e}")))?;
    // 探测一下可用性：读取根目录。
    tokio::time::timeout(config.sftp_init_timeout, sftp.read_dir("/"))
        .await
        .map_err(|_| DomainError::protocol("sftp", "sudo SFTP 初始化超时（服务器无响应）"))?
        .map_err(|e| {
            DomainError::protocol(
                "sftp",
                format!("sudo SFTP 会话初始化失败（口令错误或 sudoers 限制？）: {e}"),
            )
        })?;
    info!("SFTP 已通过 sudo 提权（root 权限）");
    Ok(SftpFileSystem::new(sftp))
}

use crate::fs::SftpFileSystem;
use tracing::info;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_path_whitelist_rejects_shell_injection() {
        assert!(sanitized_server_literal(None).is_ok());
        assert_eq!(
            sanitized_server_literal(Some("/usr/lib/openssh/sftp-server")).unwrap(),
            "'/usr/lib/openssh/sftp-server'"
        );
        for bad in [
            "/bin/sh -c 'touch /tmp/pwned'",
            "/usr/lib/sftp-server; echo pwned",
            "/usr/lib/$(whoami)/sftp-server",
            "/usr/lib/../etc/passwd",
            "./sftp-server",
            "relative/path",
            "/usr/lib/my server/sftp-server",
            "/usr/lib/sftp-server\nDELE /x",
        ] {
            assert!(
                sanitized_server_literal(Some(bad)).is_err(),
                "应拒绝危险路径: {bad}"
            );
        }
    }

    #[test]
    fn late_prompt_is_detected_after_probe_timeout() {
        // 回归：迟到提示若未被识别，会作为首字节污染 SFTP 协议流。
        let mut collected = b"noise".to_vec();
        assert!(!has_prompt(&collected));
        collected.extend_from_slice(b"[JSHELL-S");
        assert!(!has_prompt(&collected));
        collected.extend_from_slice(b"UDO] password for user: ");
        assert!(has_prompt(&collected));
    }

    #[test]
    fn split_prompt_and_exit_markers_detected_in_accumulated_buffers() {
        let mut bufs = ProbeBuffers::default();
        bufs.push_stderr(b"sudo warning\n[J SHELL");
        bufs.push_stderr(b"[JSHELL-");
        assert_eq!(bufs.prompts(), 0);
        bufs.push_stderr(b"SUDO] password for u: ");
        assert_eq!(bufs.prompts(), 1);
        assert!(bufs.exited() == false);

        let mut exit_bufs = ProbeBuffers::default();
        exit_bufs.push_stderr(b"SUDO_E");
        assert!(!exit_bufs.exited());
        exit_bufs.push_stderr(b"XIT:1\n");
        assert!(exit_bufs.exited());

        // 注入口令后再次出现的提示计数必须能区分错误口令重试。
        let before = bufs.prompts();
        bufs.push_stderr(PROMPT_MARKER.as_bytes());
        assert!(bufs.prompts() > before);
    }

    #[test]
    fn sftp_version_sentinel_handles_fragmentation_and_rejects_garbage() {
        // SFTP v3 版本报文：长度 5 + 类型 2 + 版本 3。
        let version = [0, 0, 0, 5, 2, 0, 0, 0, 3];
        let mut bufs = ProbeBuffers::default();
        bufs.push_stdout(&version[..4]);
        assert!(!bufs.sftp_ready());
        bufs.push_stdout(&version[4..6]);
        assert!(!bufs.sftp_ready());
        bufs.push_stdout(&version[6..]);
        assert!(bufs.sftp_ready());

        // 非 SFTP 的普通 stdout 文本不能被误判为版本报文。
        let mut garbage = ProbeBuffers::default();
        garbage.push_stdout(b"sftp-server: error starting");
        assert!(!garbage.sftp_ready());
    }

    #[test]
    fn default_probe_timeout_is_longer_than_old_fixed_window() {
        let cfg = SudoSftpConfig::default();
        assert!(cfg.probe_timeout >= Duration::from_secs(10));
        assert!(cfg.sftp_init_timeout >= Duration::from_secs(10));
    }
}
