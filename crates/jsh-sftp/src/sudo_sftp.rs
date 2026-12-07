//! WinSCP 式 SFTP 提权：不再用 `sftp` 子系统，而是经 exec 跑
//! `sudo -S sftp-server`，把 SFTP 服务端本身以 root 权限运行——
//! 解决「终端可 sudo、SFTP 权限不对等」的经典问题。
//!
//! 口令探测：`sudo -S` 把口令提示写到 stderr；russh channel 的 stderr
//! 以 ExtendedData 到达。这里以「收到提示」或「收到首个 SFTP 报文」
//! 作为确定状态，并在交还通道前排空在途消息，避免迟到的提示字节污染 SFTP 流。

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use russh_sftp::client::SftpSession;
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use jsh_core::{DomainError, Result};

const PROMPT_MARKER: &str = "[JSHELL-SUDO]";
/// 等待 sudo 提示的最长时间（免密时不会有输出，必须超时）。
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// 判定免密后继续排空在途消息的静默窗口，防止迟到提示污染 SFTP 协议流。
const SETTLE_TIMEOUT: Duration = Duration::from_millis(200);
const DIAG_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PROBE_BYTES: usize = 4096;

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

/// 提示是否已出现在收集到的 stderr（含迟到片段）中。
fn has_prompt(bytes: &[u8]) -> bool {
    String::from_utf8_lossy(bytes).contains(PROMPT_MARKER)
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

/// 在已认证 SSH 会话上创建 sudo 提权的 SFTP 文件系统。
///
/// - `sudo_password`: sudo 口令；`None` 时假定 NOPASSWD（免密 sudo）。
/// - `sftp_server_path`: sftp-server 可执行文件；None 时自动探测常见路径。
pub async fn from_session_with_sudo(
    session: &russh::client::Handle<jsh_ssh::SshClientHandle>,
    sudo_password: Option<&str>,
    sftp_server_path: Option<&str>,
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
    let mut collected: Vec<u8> = Vec::new();
    let mut pending_stdout: Vec<u8> = Vec::new();
    let mut prompted = false;

    // 阶段 1：等待确定状态——提示（需注入口令）或首个 SFTP 报文（已启动）。
    let probe_deadline = tokio::time::Instant::now() + PROBE_TIMEOUT;
    loop {
        let now = tokio::time::Instant::now();
        let left = probe_deadline.saturating_duration_since(now);
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, channel.wait()).await {
            Ok(Some(russh::ChannelMsg::ExtendedData { data, .. })) => {
                collected.extend_from_slice(&data);
                if has_prompt(&collected) || collected.len() > MAX_PROBE_BYTES {
                    prompted = true;
                    break;
                }
            }
            Ok(Some(russh::ChannelMsg::Data { data })) => {
                // 首个 SFTP 报文已出现：sftp-server 已在运行，无需口令。缓存字节。
                pending_stdout.extend_from_slice(&data);
                break;
            }
            Ok(Some(msg)) => {
                tracing::info!("sudo probe: 其他消息 {:?}", msg);
            }
            Ok(None) => {
                return Err(DomainError::protocol(
                    "sftp",
                    format!(
                        "sudo 会话被关闭（口令错误/命令失败？）—— sudo stderr: {:?}",
                        String::from_utf8_lossy(&collected)
                    ),
                ));
            }
            Err(_) => break, // 探测超时：暂按 NOPASSWD 处理，进入排空阶段确认
        }
    }

    // 阶段 2（仅未收到提示时）：排空在途消息。迟到提示必须被识别并注入口令，
    // 否则提示字节会留在通道里、被 SFTP 协议层当作报文解析而失败。
    if !prompted {
        let settle_deadline = tokio::time::Instant::now() + SETTLE_TIMEOUT;
        loop {
            let left = settle_deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, channel.wait()).await {
                Ok(Some(russh::ChannelMsg::ExtendedData { data, .. })) => {
                    collected.extend_from_slice(&data);
                    if has_prompt(&collected) {
                        prompted = true;
                        break;
                    }
                }
                Ok(Some(russh::ChannelMsg::Data { data })) => {
                    pending_stdout.extend_from_slice(&data);
                }
                Ok(Some(_)) => continue,
                Ok(None) => {
                    return Err(DomainError::protocol(
                        "sftp",
                        format!(
                            "sudo 会话被关闭（口令错误/命令失败？）—— sudo stderr: {:?}",
                            String::from_utf8_lossy(&collected)
                        ),
                    ));
                }
                Err(_) => break, // 静默：确认无迟到提示
            }
        }
    }

    if prompted {
        // 注入口令（sudo -S 从 stdin 读一行）。
        let mut pw = sudo_password.unwrap_or_default().to_string();
        pw.push('\n');
        writer
            .write_all(pw.as_bytes())
            .await
            .map_err(|e| DomainError::protocol("sftp", format!("写入 sudo 口令失败: {e}")))?;
        // 收集注入后的 stderr：sudo 校验失败/退出原因会到这里（可诊断）。
        let diag_deadline = tokio::time::Instant::now() + DIAG_TIMEOUT;
        loop {
            let left = diag_deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, channel.wait()).await {
                Ok(Some(russh::ChannelMsg::ExtendedData { data, .. })) => {
                    let text = String::from_utf8_lossy(&data).to_string();
                    collected.extend_from_slice(&data);
                    tracing::info!("sudo diag: {text}");
                    if text.contains("SUDO_EXIT:") {
                        return Err(DomainError::protocol(
                            "sftp",
                            format!("sudo 已退出：{}", String::from_utf8_lossy(&collected)),
                        ));
                    }
                    // 注入后再次出现口令提示 = 口令错误（sudo 会重试并等待输入）。
                    // 必须立即失败：否则下面的 SFTP 初始化会永远等不到版本报文。
                    if text.contains(PROMPT_MARKER) {
                        return Err(DomainError::protocol(
                            "sftp",
                            "sudo 口令错误（服务器再次要求输入口令）",
                        ));
                    }
                }
                Ok(Some(russh::ChannelMsg::Data { data })) => {
                    // 不丢弃早期 SFTP 报文，交给下面的前缀流回放。
                    pending_stdout.extend_from_slice(&data);
                }
                Ok(Some(_)) => continue,
                Ok(None) => {
                    return Err(DomainError::protocol(
                        "sftp",
                        format!("sudo 通道 EOF：{}", String::from_utf8_lossy(&collected)),
                    ));
                }
                Err(_) => break, // 诊断超时：认为 sftp-server 已在运行
            }
        }
    } else if sudo_password.is_some() {
        // 免密场景不要把口令注入 sftp 协议流。
        tracing::debug!("sudo 未提示口令（NOPASSWD/缓存），跳过口令注入");
    }

    // 交还通道给 SFTP 会话；sudo 提示已全部消费。
    // 先丢弃独立 writer，避免与 into_stream 的发送端并存。
    drop(writer);
    tracing::info!("sudo probe: 完成，交出通道给 SFTP 会话");
    let stream = PrefixedStream::new(pending_stdout, channel.into_stream());
    // 超时兜底：sudo 若仍在等待口令，SftpSession::new 会永远等版本报文。
    let sftp = tokio::time::timeout(Duration::from_secs(10), SftpSession::new(stream))
        .await
        .map_err(|_| DomainError::protocol("sftp", "创建 SFTP 会话超时（sudo 可能仍在等待口令）"))?
        .map_err(|e| DomainError::protocol("sftp", format!("创建 SFTP 会话失败: {e}")))?;
    // 探测一下可用性：读取根目录。
    tokio::time::timeout(Duration::from_secs(10), sftp.read_dir("/"))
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
}
