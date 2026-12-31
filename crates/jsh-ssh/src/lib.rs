//! SSH 后端：russh 连接、认证、session channel、请求 PTY、双向数据流。
//!
//! 认证策略（服务器 advertised methods 参与协商）：
//! 1. 主凭证（私钥 / OpenSSH 用户证书 / 密码）→ 2. 附加私钥（多密钥，按序）
//!    → 3. ssh-agent 全部身份（Windows named pipe / SSH_AUTH_SOCK，证书身份不再降级）
//!    → 4. 密码 → 5. keyboard-interactive（支持密码 + OTP 两次提示）。
//!    每次失败读取服务器返回的 `remaining_methods`，不在服务器允许列表里的方式直接跳过。
//!
//! OpenSSH 用户证书：凭证携带 `-cert.pub` 文本时先走 `authenticate_openssh_cert`，
//! 失败再回退裸公钥；agent 中的证书身份走 `authenticate_certificate_with`。
//! keyboard-interactive 第二因子取一次性环境变量 `JSH_SSH_OTP`（读入后立即清除）。
//!
//! 算法协商：默认启用现代全量（ML-KEM 后量子 / curve25519 / ECDH / DH-GEX / DH 大群组、
//! chacha20 / AES-GCM / AES-CTR、ETM HMAC、zlib 压缩）；`legacy_algorithms` 追加
//! 3DES-CBC、AES-CBC、DH-G1/G14-SHA1、HMAC-SHA1 以兼容老服务器。
//!
//! 终端透传边界（刻意不在本 crate 实现的两个协议）：
//! - DSR（`\x1b[6n`）：远端查询经 Data 直达前端 xterm.js，由前端自行应答并经
//!   `terminal_input` → WritePty 写回远端；Rust 侧不抢答（详见 jsh-pty）。
//! - X11 forwarding：russh 协议层具备 `request_x11` / `server_channel_open_x11`，
//!   但 Windows 客户端缺少本地 X server，实现后也无法使用，故保持关闭。
//! - Zmodem（rz/sz）：需要完整 Zmodem 状态机拦截终端字节流，本架构未提供；
//!   文件传输请走内置 SFTP/FTP 文件面板。

// 跳板机的凭证解析器是 `&(dyn Fn(&str) -> Option<Credential> + Sync)`，clippy 认为
// 这类借用 trait 对象签名复杂；为保持 API 清晰（避免难读的生命周期别名）局部允许。
#![allow(clippy::type_complexity)]

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

static PENDING_SSH_OTP: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn otp_slot() -> &'static Mutex<Option<String>> {
    PENDING_SSH_OTP.get_or_init(|| Mutex::new(None))
}

/// 设置进程内一次性 SSH OTP（替代修改全局环境变量，避免多线程 Unix UB 与子进程泄漏）。
pub fn set_pending_otp(otp: Option<&str>) {
    let mut guard = otp_slot().lock().unwrap_or_else(|e| e.into_inner());
    *guard = otp.filter(|s| !s.is_empty()).map(str::to_string);
}

/// 读取并消费一次性 SSH OTP；若进程内未设置则只读回退 `JSH_SSH_OTP` 环境变量（不写回 env）。
pub fn take_pending_otp() -> Option<String> {
    let mut guard = otp_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(val) = guard.take() {
        return Some(val);
    }
    drop(guard);
    std::env::var("JSH_SSH_OTP").ok().filter(|s| !s.is_empty())
}

/// 只读检查当前是否设置了待消费的 SSH OTP（供自检测试使用）。
pub fn peek_pending_otp() -> Option<String> {
    otp_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

use jsh_core::{
    AuthMethod, BackendHandle, ConnectionProfile, Credential, DomainError, HostKeyVerifier,
    InMemoryHostKeyVerifier, JumpAuth, JumpHostConfig, Protocol, ProxyConfig, Result, Secret,
};
use rand::seq::IndexedRandom;
use russh::client::AuthResult;
use russh::client::{self, ChannelOpenHandle, Config, Handle, Handler, Msg, Session};
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::agent::AgentIdentity;
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::{decode_secret_key, Certificate, HashAlg, PublicKeyOrCertificate};
use russh::keys::{Algorithm, EcdsaCurve};
use russh::Channel;
use russh::{ChannelId, ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Disconnect};
use tokio::io::{AsyncRead, AsyncWrite};

/// 统一的 SSH 底层传输流特征：trait 对象只能有一个非 auto trait，
/// 因此用这个组合 trait 把 russh `connect_stream` 要求的
/// `AsyncRead + AsyncWrite + Unpin + Send` 收拢成一个对象安全类型。
trait SshTransportIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> SshTransportIo for T {}

/// - 无跳板：`tokio::net::TcpStream`（直连 / SOCKS5 / HTTP CONNECT）；
/// - 有跳板：末跳 `direct-tcpip` channel 的 `ChannelStream`。
///
/// `Box<dyn ...>` 默认带 `'static` 约束，满足 russh `connect_stream` 的
/// `R: AsyncRead + AsyncWrite + Unpin + Send + 'static` 要求。
type SshTransport = Box<dyn SshTransportIo>;

/// 每次连接随机选取的常见 SSH 客户端标识池（纯协议标识，不含本产品名）。
/// 用于降低「同一客户端版本串贯穿所有会话」造成的指纹关联；不承诺匿名。
const CLIENT_ID_POOL: &[&str] = &[
    "SSH-2.0-OpenSSH_9.9p1",
    "SSH-2.0-OpenSSH_9.8p1",
    "SSH-2.0-OpenSSH_9.7p1",
    "SSH-2.0-OpenSSH_9.6p1",
    "SSH-2.0-OpenSSH_9.5p1",
    "SSH-2.0-OpenSSH_9.3p1",
    "SSH-2.0-OpenSSH_9.2p1 Debian-2+deb12u4",
    "SSH-2.0-OpenSSH_9.6p1 Debian-3~deb12u1",
    "SSH-2.0-OpenSSH_8.9p1 Ubuntu-3ubuntu0.10",
    "SSH-2.0-OpenSSH_8.2p1 Ubuntu-4ubuntu0.11",
    "SSH-2.0-Dropbear_2024.85",
    "SSH-2.0-Dropbear_2022.83",
    "SSH-2.0-libssh2_1.11.0",
];

/// 随机客户端标识（每次连接可能不同）。
pub fn random_client_id() -> String {
    let mut rng = rand::rng();
    CLIENT_ID_POOL
        .choose(&mut rng)
        .copied()
        .unwrap_or("SSH-2.0-OpenSSH_9.6p1")
        .to_string()
}

/// 本机 ssh-agent 中的一个身份：只含公钥派生信息，永远不包含私钥。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentIdentityInfo {
    /// SHA256 指纹（与 `ssh-add -l` / known_hosts 相同的 `SHA256:...` 形态）。
    pub fingerprint: String,
    /// agent 中的注释（通常是 `user@host` 或密钥文件名）。
    pub comment: String,
    /// 公钥算法，如 `ssh-ed25519` / `ssh-rsa`；证书身份为底层公钥算法。
    pub algorithm: String,
    /// 是否为 OpenSSH 证书身份（认证时会发送完整证书）。
    pub certificate: bool,
}

/// 隐私登录：登录成功后立即关闭常见 shell 的命令历史（POSIX 方言）。
///
/// 只影响**本次交互式 shell**（bash/zsh/sh 及常见 REPL 的历史文件）：
/// - `HISTFILE=/dev/null` + `HISTSIZE=0` + `SAVEHIST=0`：bash/zsh 不读写磁盘历史；
/// - `set +o history`：bash/zsh 关闭记录；
/// - `history -c`：清掉启动脚本已载入的内存历史；
/// - 其他 REPL 的历史文件环境变量一并指向 `/dev/null`。
///
/// 注意：sshd/PAM 的认证日志（wtmp/lastlog/auth.log）和 Windows 安全日志
/// 由服务端策略写入，客户端无法删除；本脚本只避免把命令历史落到用户目录。
/// SSH 服务端修改：目标侧登录审计面（pam_lastlog / auditd）的直接修改命令与解析。
pub mod server_mod;
pub use server_mod::{
    audit_exclude_self_command, audit_status_command, disable_lastlog_command, login_info_command,
    parse_audit_exclude, parse_audit_status, parse_disable_lastlog, parse_login_ip, parse_restore,
    restore_command, SshAuditStatus,
};

pub const PRIVACY_HARDENING_SCRIPT: &str = "export HISTFILE=/dev/null HISTSIZE=0 HISTFILESIZE=0 SAVEHIST=0 LESSHISTFILE=- MYSQL_HISTFILE=/dev/null PSQL_HISTORY=/dev/null NODE_REPL_HISTORY=/dev/null PYTHON_HISTORY=/dev/null SQLITE_HISTORY=/dev/null; set +o history 2>/dev/null; history -c 2>/dev/null";

/// fish 方言：`fish_history` 置空后 fish 不再把当前会话写入历史文件
/// （只关闭落盘，不删除用户已有历史；`HISTFILE` 仅为子进程兼容保留）。
pub const PRIVACY_HARDENING_SCRIPT_FISH: &str =
    "set -g fish_history ''; set -gx HISTFILE /dev/null";

/// csh / tcsh 方言：取消历史文件写入，并把内存历史长度设为 0。
pub const PRIVACY_HARDENING_SCRIPT_CSH: &str = "unset histfile; unset savehist; set history=0";

/// Windows PowerShell 方言：PSReadLine 不再落盘，并清掉当前会话的内存历史。
pub const PRIVACY_HARDENING_SCRIPT_POWERSHELL: &str =
    "Set-PSReadLineOption -HistorySaveStyle SaveNothing -ErrorAction SilentlyContinue; Clear-History -ErrorAction SilentlyContinue";

/// 远端登录 shell 方言：隐私登录据此选择关闭命令历史的脚本写法。
///
/// 探测方式见 [`probe_remote_shell`]：在独立 exec 通道执行一条无副作用的命令，
/// 依据 `$SHELL` / `%COMSPEC%` / `$env:COMSPEC` 的展开差异判定方言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteShell {
    /// bash / zsh / sh / dash / ksh。
    Posix,
    /// fish。
    Fish,
    /// csh / tcsh。
    Csh,
    /// Windows PowerShell / pwsh。
    PowerShell,
    /// Windows cmd.exe：没有需要关闭的命令历史文件，无需注入。
    Cmd,
}

impl RemoteShell {
    /// 由探测输出判定方言。
    ///
    /// 判定依据（探测命令 `echo $SHELL %COMSPEC% $env:COMSPEC` 的输出）：
    /// - 含 `cmd.exe`：Windows。`$SHELL` 仍为字面量 → cmd.exe；
    ///   否则（`$env:COMSPEC` 被展开）→ PowerShell；
    /// - 否则按首 token（`$SHELL`）的 basename 判定 fish / csh / pwsh，其余按 POSIX。
    ///
    /// 探测失败或输出异常时回退 [`RemoteShell::Posix`]：与加入探测前的行为完全一致。
    pub fn detect(probe: Option<&str>) -> Self {
        let Some(raw) = probe.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::Posix;
        };
        let lower = raw.to_ascii_lowercase();
        if lower.contains("cmd.exe") {
            // cmd.exe 不展开 `$SHELL`（保持字面量）；PowerShell 会把它当变量。
            return if raw.starts_with("$SHELL") || raw.contains("$SHELL ") {
                Self::Cmd
            } else {
                Self::PowerShell
            };
        }
        let first = raw.split_whitespace().next().unwrap_or(raw);
        let name = first
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(first)
            .to_ascii_lowercase();
        if name.contains("fish") {
            Self::Fish
        } else if name.contains("csh") {
            Self::Csh
        } else if name.contains("pwsh") || name.contains("powershell") {
            Self::PowerShell
        } else {
            Self::Posix
        }
    }

    /// 该方言对应的隐私加固脚本；空串表示无需注入。
    pub fn hardening_script(self) -> &'static str {
        match self {
            Self::Posix => PRIVACY_HARDENING_SCRIPT,
            Self::Fish => PRIVACY_HARDENING_SCRIPT_FISH,
            Self::Csh => PRIVACY_HARDENING_SCRIPT_CSH,
            Self::PowerShell => PRIVACY_HARDENING_SCRIPT_POWERSHELL,
            Self::Cmd => "",
        }
    }
}

/// 探测远端登录 shell 方言：在独立的 exec 通道上执行一条无副作用命令
/// （不进入交互式 shell，因此不会留下命令历史），读取其输出后立即关闭通道。
///
/// 命令同时探测三种展开方式，使 POSIX / fish / csh / cmd.exe / PowerShell 可区分：
/// - POSIX、fish、csh：展开 `$SHELL`，`%COMSPEC%` 与 `$env:COMSPEC` 保持字面量；
/// - cmd.exe：展开 `%COMSPEC%`，`$SHELL` 与 `$env:COMSPEC` 保持字面量；
/// - PowerShell：展开 `$env:COMSPEC`，`%COMSPEC%` 保持字面量。
///
/// 任何失败（服务器禁用 exec、通道打开失败、超时）都返回 `None`，
/// 由调用方回退 POSIX 脚本 —— 隐私登录不能因为探测失败而失效。
async fn probe_remote_shell(session: &Handle<SshClient>) -> Option<String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut channel = tokio::time::timeout_at(deadline, session.channel_open_session())
        .await
        .ok()?
        .ok()?;
    let probe = async {
        // 请求明确回复，禁用 exec 的服务端可以立即返回 Failure。此命令无需 stdin。
        channel
            .exec(true, "echo $SHELL %COMSPEC% $env:COMSPEC")
            .await
            .ok()?;
        channel.eof().await.ok()?;
        let mut out = Vec::new();
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                    out.extend_from_slice(&data);
                }
                // EOF 表示输出已完整。有些服务端等客户端先发 CLOSE。
                Some(ChannelMsg::Eof | ChannelMsg::Close) | None => break,
                Some(ChannelMsg::Failure | ChannelMsg::ExitSignal { .. }) => return None,
                Some(ChannelMsg::ExitStatus { .. }) if !out.is_empty() => break,
                _ => {}
            }
        }
        Some(out)
    };
    let result = tokio::time::timeout_at(deadline, probe).await;
    // 拒绝或超时也尝试发送 CLOSE。发送队列满时不额外延长探测预算。
    let _ = tokio::time::timeout_at(deadline, channel.close()).await;
    let out = result.ok()??;
    let text = String::from_utf8_lossy(&out).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// 自定义 banner 含本产品名（含旧拼写）或默认库名时视为无效，改用随机标识。
/// 自定义 banner 处理：补全 `SSH-2.0-` 前缀、剔除 CR/LF；含产品名拼写时回退默认。
fn client_id_from(custom: Option<&String>) -> String {
    match custom {
        Some(s) => {
            // 标识行必须形如 `SSH-2.0-xxx`（RFC 4253 §4.2）。用户通常只填后缀，
            // 直接下发 "JSH-SELFTEST" 会让对端把它当版本行解析失败（Bad packet size）。
            let s = s.trim().replace(['\r', '\n'], "");
            let lower = s.to_ascii_lowercase();
            if s.is_empty()
                || lower.contains("jokershell")
                || lower.contains("jockershell")
                || lower.contains("russh")
            {
                return random_client_id();
            }
            if lower.starts_with("ssh-2.0-") || lower.starts_with("ssh-1.99-") {
                s
            } else {
                format!("SSH-2.0-{s}")
            }
        }
        None => random_client_id(),
    }
}

/// 连接实际使用的客户端标识：隐私模式强制随机，忽略自定义 banner。
fn effective_client_id(profile: &ConnectionProfile) -> String {
    client_id_from(if profile.options.privacy_mode {
        None
    } else {
        profile.options.client_banner.as_ref()
    })
}

/// SSH 底层 TCP 建连超时（秒）：弱网或目标离线时快速失败，便于上层触发退避重连。
const SSH_DIAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// SSH 传输层握手超时（秒）。
const SSH_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// SSH 应用层保活间隔：15s 主动发送探测，防止防火墙/NAT 超时回收空闲映射。
const SSH_KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
/// 连续 4 次保活无响应（约 60s）才判定断线，兼顾快速检测与弱网短时抖动容忍。
const SSH_KEEPALIVE_MAX: usize = 4;

/// 为 SSH 底层 TCP 流开启 `TCP_NODELAY` 与 OS 级 `SO_KEEPALIVE`（15s 空闲后每 5s 探测一次），
/// 防止 NAT/防火墙静默回收连接，并加速弱网半开连接检测。
fn configure_ssh_tcp(stream: &tokio::net::TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock = socket2::SockRef::from(stream);
    let ka = socket2::TcpKeepalive::new()
        .with_time(std::time::Duration::from_secs(15))
        .with_interval(std::time::Duration::from_secs(5));
    let _ = sock.set_tcp_keepalive(&ka);
}

/// 按 host/port/代理建立到目标的底层 TCP 流（直连 / SOCKS5 / HTTP CONNECT）。
/// 抽成通用函数供「目标直连」与「第一跳」共用。
async fn dial_underlying(
    host: &str,
    port: u16,
    proxy: Option<&ProxyConfig>,
) -> std::result::Result<tokio::net::TcpStream, DomainError> {
    let Some(proxy) = proxy else {
        let stream = tokio::time::timeout(
            SSH_DIAL_TIMEOUT,
            tokio::net::TcpStream::connect((host, port)),
        )
        .await
        .map_err(|_| {
            DomainError::network(
                "ssh",
                format!(
                    "连接 {host}:{port} 超时（{} 秒）",
                    SSH_DIAL_TIMEOUT.as_secs()
                ),
                true,
            )
        })?
        .map_err(|e| DomainError::network("ssh", format!("连接失败: {e}"), true))?;
        configure_ssh_tcp(&stream);
        return Ok(stream);
    };
    let target = (host, port);
    match proxy.kind {
        jsh_core::ProxyKind::Socks5 => {
            // 无认证与用户名/密码认证是两种不同的 SOCKS5 协商；传空用户名会被
            // tokio-socks 直接判为非法（Invalid auth values），因此按配置分流。
            let socks = tokio::time::timeout(SSH_DIAL_TIMEOUT, async {
                match proxy
                    .username
                    .as_deref()
                    .filter(|u| !u.is_empty())
                    .zip(proxy.password.as_deref())
                {
                    Some((user, pass)) => {
                        tokio_socks::tcp::Socks5Stream::connect_with_password(
                            (proxy.host.as_str(), proxy.port),
                            target,
                            user,
                            pass,
                        )
                        .await
                    }
                    None => {
                        tokio_socks::tcp::Socks5Stream::connect(
                            (proxy.host.as_str(), proxy.port),
                            target,
                        )
                        .await
                    }
                }
            })
            .await
            .map_err(|_| {
                DomainError::network(
                    "ssh",
                    format!("SOCKS5 代理连接超时（{} 秒）", SSH_DIAL_TIMEOUT.as_secs()),
                    true,
                )
            })?
            .map_err(|e| DomainError::network("ssh", format!("SOCKS5 代理连接失败: {e}"), true))?;
            let stream = socks.into_inner();
            configure_ssh_tcp(&stream);
            Ok(stream)
        }
        jsh_core::ProxyKind::Http => {
            let mut stream = tokio::time::timeout(
                SSH_DIAL_TIMEOUT,
                tokio::net::TcpStream::connect((proxy.host.as_str(), proxy.port)),
            )
            .await
            .map_err(|_| {
                DomainError::network(
                    "ssh",
                    format!("HTTP 代理连接超时（{} 秒）", SSH_DIAL_TIMEOUT.as_secs()),
                    true,
                )
            })?
            .map_err(|e| DomainError::network("ssh", format!("连接 HTTP 代理失败: {e}"), true))?;
            configure_ssh_tcp(&stream);
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut req = format!(
                "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n",
                host = host,
                port = port
            );
            if let (Some(u), Some(p)) = (&proxy.username, &proxy.password) {
                use base64::Engine as _;
                let cred = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
                req.push_str(&format!("Proxy-Authorization: Basic {cred}\r\n"));
            }
            req.push_str("\r\n");
            stream.write_all(req.as_bytes()).await.map_err(|e| {
                DomainError::network("ssh", format!("发送 CONNECT 失败: {e}"), true)
            })?;
            // 必须逐字节读响应头：若一次 read 把「200 响应 + SSH banner」一起读走，
            // 多读的 banner 会被丢弃，russh 随后读不到 `SSH-2.0-...`（随机表现为
            // invalid SSH version string）。逐字节读到 \r\n\r\n 即可把 banner 留在内核缓冲区。
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1];
            loop {
                let n = stream.read(&mut chunk).await.map_err(|e| {
                    DomainError::network("ssh", format!("读取代理响应失败: {e}"), true)
                })?;
                if n == 0 {
                    return Err(DomainError::network("ssh", "代理连接被关闭", true));
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                if buf.len() > 8192 {
                    return Err(DomainError::network("ssh", "代理响应异常", true));
                }
            }
            let head = String::from_utf8_lossy(&buf);
            let ok = head
                .lines()
                .next()
                .map(|l| l.contains(" 200"))
                .unwrap_or(false);
            if !ok {
                return Err(DomainError::network(
                    "ssh",
                    format!(
                        "HTTP 代理 CONNECT 被拒绝: {}",
                        head.lines().next().unwrap_or("")
                    ),
                    true,
                ));
            }
            Ok(stream)
        }
    }
}

/// 无跳板路径：直连 / 代理到目标 profile 的底层流（保持原行为）。
async fn dial_stream(
    profile: &ConnectionProfile,
) -> std::result::Result<tokio::net::TcpStream, DomainError> {
    dial_underlying(&profile.host, profile.port, profile.options.proxy.as_ref()).await
}

/// 跳板机任一级失败时的统一错误：包含序号与主机名，便于定位到底哪一跳出问题。
fn jump_error(index: usize, jump: &JumpHostConfig, detail: impl std::fmt::Display) -> DomainError {
    DomainError::network(
        "ssh",
        format!("跳板机 #{} ({}) 失败: {detail}", index + 1, jump.host),
        true,
    )
}

/// 把某一跳的 `JumpAuth` 解析成 `Credential`。
/// `Ref` 需要 app 层 resolver；拿不到时给出明确错误（不静默跳过）。
fn jump_credential(
    jump: &JumpHostConfig,
    index: usize,
    resolver: Option<&(dyn Fn(&str) -> Option<Credential> + Sync)>,
) -> Result<Credential> {
    let username = jump.username.clone();
    match &jump.auth {
        JumpAuth::Agent => Ok(Credential {
            username,
            secret: Secret::Agent,
        }),
        JumpAuth::Password(p) => Ok(Credential {
            username,
            secret: Secret::Password(p.clone()),
        }),
        JumpAuth::PrivateKey {
            content,
            passphrase,
        } => Ok(Credential {
            username,
            secret: Secret::PrivateKey {
                key: content.clone(),
                passphrase: passphrase.clone(),
            },
        }),
        JumpAuth::Ref(key) => resolver.and_then(|r| r(key)).ok_or_else(|| {
            DomainError::user(format!(
                "跳板机 #{} ({}) 凭证引用需 app 层解析: {key}",
                index + 1,
                jump.host
            ))
        }),
    }
}

/// 由目标 profile 派生某一跳使用的"伪 profile"：
/// 仅复用客户端标识 / 隐私模式 / 算法偏好等连接层选项，
/// 清空 `auth_preference` 让 `build_auth_plan` 自动匹配该跳凭证的类型，
/// 清空 `jump_hosts` 避免任何递归解释。
fn jump_profile(target: &ConnectionProfile, jump: &JumpHostConfig) -> ConnectionProfile {
    let mut p = target.clone();
    p.host = jump.host.clone();
    p.port = jump.port;
    p.options.auth_preference.clear();
    p.options.jump_hosts.clear();
    p.options.proxy = jump.proxy.clone();
    p
}

/// 连接一级跳板，并在其上打开到下一跳地址的 direct-tcpip 通道。
/// 返回 (该跳会话句柄, 下一级 transport)。
/// 句柄必须由调用方保活：russh `Handle` drop 会关闭其 sender，
/// 使该跳 SSH 会话退出、通道随之失效。
#[allow(clippy::too_many_arguments)]
async fn connect_jump(
    jump: &JumpHostConfig,
    index: usize,
    next_host: &str,
    next_port: u16,
    transport: SshTransport,
    verifier: Arc<dyn HostKeyVerifier>,
    resolver: Option<&(dyn Fn(&str) -> Option<Credential> + Sync)>,
    target: &ConnectionProfile,
) -> Result<(Handle<SshClient>, SshTransport)> {
    let jp = jump_profile(target, jump);
    let config = Arc::new(Config {
        inactivity_timeout: None,
        keepalive_interval: Some(SSH_KEEPALIVE_INTERVAL),
        keepalive_max: SSH_KEEPALIVE_MAX,
        nodelay: true,
        preferred: build_preferred(target.options.legacy_algorithms),
        // 隐私模式沿用目标的随机 banner 策略；否则沿用目标自定义 banner。
        client_id: russh::SshId::Standard(effective_client_id(&jp).into()),
        ..<_>::default()
    });
    // 每一跳复用同一个 verifier，但以该跳的 host/port 作为校验上下文。
    let handler = SshClient::new(jump.host.clone(), jump.port, verifier);
    let mut session = tokio::time::timeout(
        SSH_HANDSHAKE_TIMEOUT,
        client::connect_stream(config, transport, handler),
    )
    .await
    .map_err(|_| {
        jump_error(
            index,
            jump,
            format!("SSH 握手超时（{} 秒）", SSH_HANDSHAKE_TIMEOUT.as_secs()),
        )
    })?
    .map_err(|e| {
        jump_error(
            index,
            jump,
            handshake_error_detail(target.options.legacy_algorithms, &e),
        )
    })?;
    let cred = jump_credential(jump, index, resolver)?;
    let _auth_report = authenticate(&mut session, &jp, std::slice::from_ref(&cred))
        .await
        .map_err(|e| jump_error(index, jump, format!("认证失败: {e}")))?;
    let channel = session
        .channel_open_direct_tcpip(next_host, next_port as u32, "127.0.0.1", 0u32)
        .await
        .map_err(|e| jump_error(index, jump, format!("打开 direct-tcpip 通道失败: {e}")))?;
    let stream: SshTransport = Box::new(channel.into_stream());
    Ok((session, stream))
}

/// 建立到目标 SSH 的底层 transport。
/// - `jump_hosts` 为空：沿用 `dial_stream`（直连 / SOCKS / HTTP）；
/// - 有跳板：client → jump[0] → … → jump[n-1] → target，逐跳认证并开 direct-tcpip。
///
/// 返回 (最终 transport, 所有跳的会话句柄)，句柄必须由调用方保活。
async fn dial_transport(
    profile: &ConnectionProfile,
    verifier: Arc<dyn HostKeyVerifier>,
    resolver: Option<&(dyn Fn(&str) -> Option<Credential> + Sync)>,
) -> Result<(SshTransport, Vec<Handle<SshClient>>)> {
    let jumps = &profile.options.jump_hosts;
    if jumps.is_empty() {
        return Ok((Box::new(dial_stream(profile).await?), Vec::new()));
    }

    // 第一跳：用其自身的 host/port/proxy 建立底层 TCP 连接。
    let first = &jumps[0];
    let mut transport: SshTransport = Box::new(
        dial_underlying(&first.host, first.port, first.proxy.as_ref())
            .await
            .map_err(|e| jump_error(0, first, e))?,
    );
    let mut handles = Vec::with_capacity(jumps.len());

    for (i, jump) in jumps.iter().enumerate() {
        // 下一跳地址：末跳直连目标，否则指向下一台跳板机。
        let (next_host, next_port) = match jumps.get(i + 1) {
            Some(next) => (next.host.clone(), next.port),
            None => (profile.host.clone(), profile.port),
        };
        let (handle, next_transport) = connect_jump(
            jump,
            i,
            &next_host,
            next_port,
            transport,
            verifier.clone(),
            resolver,
            profile,
        )
        .await?;
        handles.push(handle);
        transport = next_transport;
    }
    Ok((transport, handles))
}
use tokio::sync::mpsc;
use tracing::{info, warn};

/// WINDOWS_OPENSSH_AGENT_PIPE：OpenSSH for Windows 的默认 agent 管道。
#[cfg(windows)]
const AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

/// 本地 agent 的原始字节流。转发通道里流动的就是标准 agent 协议帧
/// （SSH_AGENTC_REQUEST_IDENTITIES / SSH_AGENTC_SIGN_REQUEST 等），
/// 因此直接把通道与本地 agent 套接字双向转发即可，无需在 Rust 侧解析/重签。
type LocalAgentStream = Box<dyn AgentStream + Send + Unpin>;

/// 认证结果报告（不含任何敏感信息，可安全展示/记录）。
#[derive(Debug, Clone)]
pub struct AuthReport {
    /// "publickey" / "agent" / "password" / "keyboard-interactive" / "none"
    pub method: &'static str,
    /// 身份描述：密钥指纹 / agent 身份名 / 用户名。
    pub detail: String,
}

/// SSH 客户端事件处理器（公开以便 SFTP 等子系统复用已建立的会话）。
/// 持有主机密钥校验器：首次信任、变更告警（见 docs 02 §7）。
pub struct SshClient {
    host: String,
    port: u16,
    verifier: Arc<dyn HostKeyVerifier>,
    /// 远程转发映射：远端监听端口 → 本地目标 host:port（供入站 forwarded-tcpip 通道查询）。
    pub remote_forwards: Arc<std::sync::RwLock<HashMap<u32, String>>>,
    /// 是否允许 SSH agent forwarding（默认 false，需显式开启）。
    /// 开启后：在 session channel 上发送 `auth-agent-req@openssh.com`，
    /// 并在 `server_channel_open_agent_forward` 里把远端通道接到本机 agent。
    agent_forwarding: bool,
}

/// 对外别名，语义更清晰。
pub type SshClientHandle = SshClient;

impl SshClient {
    pub fn new(host: impl Into<String>, port: u16, verifier: Arc<dyn HostKeyVerifier>) -> Self {
        Self {
            host: host.into(),
            port,
            verifier,
            remote_forwards: Arc::new(std::sync::RwLock::new(HashMap::new())),
            agent_forwarding: false,
        }
    }

    /// 显式开启/关闭 agent forwarding（默认关闭；开启需本机存在 ssh-agent）。
    pub fn with_agent_forwarding(mut self, enabled: bool) -> Self {
        self.agent_forwarding = enabled;
        self
    }
}

/// 连接本机 ssh-agent，取回原始字节流供转发使用。
#[cfg(unix)]
async fn open_agent_stream() -> Result<LocalAgentStream> {
    let client = AgentClient::connect_env()
        .await
        .map_err(|e| DomainError::auth(format!("连接 ssh-agent 失败: {e}")))?;
    Ok(client.into_inner())
}

#[cfg(windows)]
async fn open_agent_stream() -> Result<LocalAgentStream> {
    let client = AgentClient::connect_named_pipe(AGENT_PIPE)
        .await
        .map_err(|e| DomainError::auth(format!("连接 ssh-agent 失败: {e}")))?;
    Ok(client.into_inner())
}

#[cfg(not(any(unix, windows)))]
async fn open_agent_stream() -> Result<LocalAgentStream> {
    Err(DomainError::auth("当前平台不支持 SSH agent forwarding"))
}

/// 接受远端的 agent 转发通道，并与本机 agent 双向转发原始协议字节。
/// 这就是 OpenSSH `ForwardAgent yes` 的数据面：Rust 不解析也不重签，只做字节泵。
async fn relay_agent_channel(channel: Channel<Msg>, reply: ChannelOpenHandle) {
    // 先接受通道，否则远端不会开始发送 agent 请求。
    reply.accept().await;
    let mut local = match open_agent_stream().await {
        Ok(s) => s,
        Err(e) => {
            // 本机没有 agent：通道已接受但立即关闭，远端的 git/sudo 等会收到 EOF。
            warn!("agent forwarding: {e}；通道将关闭");
            let _ = channel.close().await;
            return;
        }
    };
    let mut remote = channel.into_stream();
    if let Err(e) = tokio::io::copy_bidirectional(&mut remote, &mut local).await {
        tracing::debug!("agent forwarding 通道结束: {e}");
    }
}

impl Handler for SshClient {
    type Error = russh::Error;

    /// 远程转发入站通道：服务器 accept 后连本地目标并双向转发。
    #[allow(clippy::too_many_arguments)]
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> std::result::Result<(), Self::Error> {
        reply.accept().await;
        let target = self
            .remote_forwards
            .read()
            .unwrap()
            .get(&connected_port)
            .cloned();
        let Some(target) = target else {
            warn!("收到远端转发入站请求但端口 {connected_port} 未注册目标");
            return Ok(());
        };
        // 关键：russh 在连接读循环里 await 本回调。若在此 await 整段
        // copy_bidirectional，转发连接存续期间整条 SSH 连接都会被堵住，
        // 终端输出/exec/SFTP 全部停摆（实测：R 转发期间远端 nc 的 exec 永不返回）。
        // 因此只接受 channel，数据面放到后台任务里跑。
        tokio::spawn(async move {
            match tokio::net::TcpStream::connect(&target).await {
                Ok(mut local) => {
                    let mut remote = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
                }
                Err(e) => warn!("远程转发连接本地目标 {target} 失败: {e}"),
            }
        });
        Ok(())
    }

    /// 远端请求打开 agent 转发通道（`auth-agent@openssh.com`）。
    /// 仅在显式开启 forwarding 时接受并接到本机 agent；否则 drop reply 自动拒绝。
    async fn server_channel_open_agent_forward(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> std::result::Result<(), Self::Error> {
        if !self.agent_forwarding {
            warn!("收到 agent 转发通道请求，但未开启 agent forwarding，已拒绝");
            return Ok(());
        }
        // channel/reply 均为 owned，可安全地交给后台任务做长连接字节转发。
        tokio::spawn(async move {
            relay_agent_channel(channel, reply).await;
        });
        Ok(())
    }

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let fingerprint = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        match self.verifier.verify(&self.host, self.port, &fingerprint) {
            Ok(true) => {
                info!(
                    "主机密钥校验通过 {}:{} {}",
                    self.host, self.port, fingerprint
                );
                Ok(true)
            }
            Ok(false) => {
                // 指纹与已知记录不一致：疑似中间人，明确拒绝（不静默放行）。
                warn!(
                    "主机密钥变更，拒绝连接 {}:{} {}（可能是中间人攻击）",
                    self.host, self.port, fingerprint
                );
                Err(russh::Error::KeyChanged { line: 0 })
            }
            Err(e) => {
                warn!("主机密钥校验器错误 {}:{}: {e}", self.host, self.port);
                Err(russh::Error::UnknownKey)
            }
        }
    }
}

/// 已建立的 SSH 会话，持有一个 session channel 与 PTY。
/// channel 被拆为读半边（pump 用）与写半边（可克隆句柄），使读写可并发无锁进行。
pub struct SshSession {
    handle: Arc<Handle<SshClient>>,
    read: ChannelReadHalf,
    write: Arc<ChannelWriteHalf<client::Msg>>,
    channel_id: ChannelId,
    backend: BackendHandle,
    event_tx: Option<mpsc::Sender<SshEvent>>,
    /// 认证结果报告（方式 + 身份描述，可安全展示）。
    pub auth_report: AuthReport,
    /// 远程转发映射（远端端口 → 本地目标），供 Forwarder 注册入站转发。
    pub remote_forwards: Arc<std::sync::RwLock<HashMap<u32, String>>>,
    /// 跳板机会话句柄：必须持有以维持各跳 SSH 连接。
    /// russh `Handle` drop 会关闭其消息 sender，使对应跳的会话退出、
    /// direct-tcpip 通道随之断开，因此随本会话一起保活。
    _jump_handles: Vec<Handle<SshClient>>,
}

/// 可克隆的写入句柄：供 UI/命令层在 pump 任务持有读半边时无锁写入。
#[derive(Clone)]
pub struct SshWriteHandle {
    write: Arc<ChannelWriteHalf<client::Msg>>,
    channel_id: ChannelId,
}

impl SshWriteHandle {
    pub async fn write(&self, data: &[u8]) -> Result<()> {
        self.write
            .data_bytes(data.to_vec())
            .await
            .map_err(|e| DomainError::network("ssh", format!("写入失败: {e}"), true))
    }

    pub async fn resize(&self, cols: u32, rows: u32) -> Result<()> {
        self.write
            .window_change(cols, rows, 0, 0)
            .await
            .map_err(|e| DomainError::network("ssh", format!("调整窗口失败: {e}"), false))
    }

    pub async fn close(&self) -> Result<()> {
        self.write
            .close()
            .await
            .map_err(|e| DomainError::network("ssh", format!("关闭 channel 失败: {e}"), false))
    }

    pub fn channel_id(&self) -> ChannelId {
        self.channel_id
    }
}

impl SshSession {
    /// 建立连接并完成认证（使用进程内 TOFU 主机密钥校验器）。
    pub async fn connect(
        profile: &ConnectionProfile,
        cred: &Credential,
        cols: u32,
        rows: u32,
    ) -> Result<Self> {
        let verifier: Arc<dyn HostKeyVerifier> = Arc::new(InMemoryHostKeyVerifier::default());
        Self::connect_multi(profile, std::slice::from_ref(cred), cols, rows, verifier).await
    }

    /// 建立连接并完成认证，使用调用方注入的主机密钥校验器（生产应由 store 层注入持久化实现）。
    pub async fn connect_with_verifier(
        profile: &ConnectionProfile,
        cred: &Credential,
        cols: u32,
        rows: u32,
        verifier: Arc<dyn HostKeyVerifier>,
    ) -> Result<Self> {
        Self::connect_multi(profile, std::slice::from_ref(cred), cols, rows, verifier).await
    }

    /// 多凭证连接：按认证计划依次尝试（主凭证 → 附加私钥 → agent → 密码 → keyboard-interactive），
    /// 每次失败后依据服务器 advertised methods（`remaining_methods`）协商下一方式。
    /// 默认不开启 agent forwarding（与 OpenSSH 默认行为一致）。
    pub async fn connect_multi(
        profile: &ConnectionProfile,
        creds: &[Credential],
        cols: u32,
        rows: u32,
        verifier: Arc<dyn HostKeyVerifier>,
    ) -> Result<Self> {
        Self::connect_multi_opts(profile, creds, cols, rows, verifier, false).await
    }

    /// 显式指定是否开启 agent forwarding 的连接入口（供 UI 设置开启后调用）。
    pub async fn connect_multi_with_agent_forwarding(
        profile: &ConnectionProfile,
        creds: &[Credential],
        cols: u32,
        rows: u32,
        verifier: Arc<dyn HostKeyVerifier>,
        agent_forwarding: bool,
    ) -> Result<Self> {
        Self::connect_multi_opts(profile, creds, cols, rows, verifier, agent_forwarding).await
    }

    /// 带跳板凭证解析器的连接入口（在 `connect_multi_with_agent_forwarding` 基础上扩展）。
    ///
    /// 当 `profile.options.jump_hosts` 中某跳使用 `JumpAuth::Ref(key)` 时，
    /// 通过 `jump_cred_resolver(key) -> Option<Credential>` 从 app 层（通常是 keyring/store）
    /// 解析出该跳凭证；返回 None 或未提供 resolver 时给出明确错误，绝不静默跳过。
    /// 现有 `connect` / `connect_multi` / `connect_multi_with_agent_forwarding` 签名保持不变，
    /// 内部以 `None` 调用本函数（即：含 `Ref` 的跳板必须走本入口）。
    pub async fn connect_multi_with_jump_resolver(
        profile: &ConnectionProfile,
        creds: &[Credential],
        cols: u32,
        rows: u32,
        verifier: Arc<dyn HostKeyVerifier>,
        agent_forwarding: bool,
        jump_cred_resolver: &(dyn Fn(&str) -> Option<Credential> + Sync),
    ) -> Result<Self> {
        Self::connect_multi_opts_inner(
            profile,
            creds,
            cols,
            rows,
            verifier,
            agent_forwarding,
            Some(jump_cred_resolver),
        )
        .await
    }

    async fn connect_multi_opts(
        profile: &ConnectionProfile,
        creds: &[Credential],
        cols: u32,
        rows: u32,
        verifier: Arc<dyn HostKeyVerifier>,
        agent_forwarding: bool,
    ) -> Result<Self> {
        Self::connect_multi_opts_inner(profile, creds, cols, rows, verifier, agent_forwarding, None)
            .await
    }

    async fn connect_multi_opts_inner(
        profile: &ConnectionProfile,
        creds: &[Credential],
        cols: u32,
        rows: u32,
        verifier: Arc<dyn HostKeyVerifier>,
        agent_forwarding: bool,
        resolver: Option<&(dyn Fn(&str) -> Option<Credential> + Sync)>,
    ) -> Result<Self> {
        if profile.protocol != Protocol::Ssh {
            return Err(DomainError::protocol("ssh", "连接配置协议不是 SSH"));
        }
        if creds.is_empty() {
            return Err(DomainError::auth("没有可用的凭证"));
        }

        // 客户端标识：自定义或每次随机选取，绝不携带本产品名/底层库名。
        // 隐私登录忽略用户自定义标识，强制使用随机常见客户端指纹。
        let client_id = russh::SshId::Standard(effective_client_id(profile).into());
        let config = Arc::new(Config {
            // 禁用不活动超时：SSH 长连接（终端/转发）不应因空闲被断开。
            inactivity_timeout: None,
            // 后台保活：15s 无流量发探测，连续 4 次无响应（约 60s）判定断线并交由自动重连接管。
            keepalive_interval: Some(SSH_KEEPALIVE_INTERVAL),
            keepalive_max: SSH_KEEPALIVE_MAX,
            nodelay: true,
            preferred: build_preferred(profile.options.legacy_algorithms),
            client_id,
            ..<_>::default()
        });
        let handler = SshClient::new(profile.host.clone(), profile.port, verifier.clone())
            .with_agent_forwarding(agent_forwarding);
        let remote_forwards = handler.remote_forwards.clone();
        // 经跳板链 / 代理（SOCKS5 / HTTP CONNECT）或直连建立底层流，再交给 russh 握手。
        let (stream, jump_handles) = dial_transport(profile, verifier, resolver).await?;
        let mut session = tokio::time::timeout(
            SSH_HANDSHAKE_TIMEOUT,
            client::connect_stream(config, stream, handler),
        )
        .await
        .map_err(|_| {
            DomainError::network(
                "ssh",
                format!("SSH 握手超时（{} 秒）", SSH_HANDSHAKE_TIMEOUT.as_secs()),
                true,
            )
        })?
        .map_err(|e| {
            DomainError::network(
                "ssh",
                handshake_error_detail(profile.options.legacy_algorithms, &e),
                true,
            )
        })?;

        let auth_report = authenticate(&mut session, profile, creds).await?;

        // 隐私登录：先探测登录 shell 方言（走独立 exec 通道，不进入交互式 shell，
        // 因此不会产生命令历史），拿到结果后再在 shell 建立后注入对应方言的加固脚本。
        // 探测失败回退 POSIX，保证受限服务器上的行为与加入探测前完全一致。
        let hardening_script = if profile.options.privacy_mode {
            RemoteShell::detect(probe_remote_shell(&session).await.as_deref()).hardening_script()
        } else {
            ""
        };

        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| DomainError::protocol("ssh", format!("打开 channel 失败: {e}")))?;
        channel
            .request_pty(false, "xterm-256color", cols, rows, 0, 0, &[])
            .await
            .map_err(|e| DomainError::protocol("ssh", format!("请求 PTY 失败: {e}")))?;
        // Agent forwarding：向服务端声明我们接受 agent 通道；真正的字节转发在
        // SshClient::server_channel_open_agent_forward 里完成。请求失败不阻断终端。
        if agent_forwarding {
            match channel.agent_forward(true).await {
                Ok(()) => info!("已请求 SSH agent forwarding"),
                Err(e) => warn!("请求 SSH agent forwarding 失败（终端仍可用）: {e}"),
            }
        }
        // X11 forwarding：russh 协议层支持（channel.request_x11 + server_channel_open_x11），
        // 但 Windows 客户端通常没有 X server 可连接，故不实现（假实现只会误导用户）。
        channel
            .request_shell(true)
            .await
            .map_err(|e| DomainError::protocol("ssh", format!("请求 shell 失败: {e}")))?;

        // 隐私登录：必须在任何用户命令（含初始化命令）之前关闭 shell 历史，
        // 否则第一条命令就会写进 ~/.bash_history / ~/.zsh_history。
        // 脚本方言由前面探测到的登录 shell 决定（fish / csh / PowerShell 各有写法，
        // cmd.exe 没有历史文件、脚本为空串，此时无需注入）。
        if !hardening_script.is_empty() {
            channel
                .data_bytes(format!("{hardening_script}\n").into_bytes())
                .await
                .map_err(|e| DomainError::protocol("ssh", format!("隐私登录初始化失败: {e}")))?;
        }

        // 登录脚本（初始化命令）：逐行顺序执行。
        // 支持 `@sleep:<毫秒>` 等待（例如等 sudo/OTP 提示），以及
        // `${HOST}` / `${PORT}` / `${USER}` 变量替换；`#` 开头为注释。
        let script_user = creds
            .first()
            .map(|c| c.username.clone())
            .unwrap_or_default();
        for cmd in &profile.options.init_commands {
            let line = cmd.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(ms) = line
                .strip_prefix("@sleep:")
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                continue;
            }
            let line = line
                .replace("${HOST}", &profile.host)
                .replace("${PORT}", &profile.port.to_string())
                .replace("${USER}", &script_user);
            channel
                .data_bytes(format!("{line}\n").into_bytes())
                .await
                .map_err(|e| DomainError::protocol("ssh", format!("初始化命令发送失败: {e}")))?;
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }

        let channel_id = channel.id();
        let (read, write_half) = channel.split();
        Ok(Self {
            handle: Arc::new(session),
            read,
            write: Arc::new(write_half),
            channel_id,
            backend: BackendHandle(next_handle()),
            event_tx: None,
            auth_report,
            remote_forwards,
            _jump_handles: jump_handles,
        })
    }

    pub fn handle(&self) -> BackendHandle {
        self.backend
    }

    /// 返回可克隆的写入句柄（写操作在独立半边上，不与 pump 争用锁）。
    pub fn writer(&self) -> SshWriteHandle {
        SshWriteHandle {
            write: self.write.clone(),
            channel_id: self.channel_id,
        }
    }

    /// 返回底层 russh client 句柄的 Arc，供 SFTP/转发等子系统在独立 channel 上复用会话。
    pub fn client_handle(&self) -> Arc<Handle<SshClient>> {
        self.handle.clone()
    }

    /// 在 SSH 会话上执行一条远端命令并等待退出（用于 tar 压缩/解压等辅助操作）。
    ///
    /// 默认最多保留 [`DEFAULT_EXEC_OUTPUT_LIMIT`] 字节输出；超过上限不会硬失败，
    /// 而是截断并在输出末尾附加明确提示（需要精确截断状态请使用
    /// [`Self::exec_and_wait_with_limit`]）。输出按原始字节收齐后再一次性做
    /// UTF-8 解码，跨 SSH 数据块拆分的多字节字符不会被错误替换。
    pub async fn exec_and_wait(&self, command: &str) -> Result<(i32, String)> {
        let out = self
            .exec_and_wait_with_limit(command, DEFAULT_EXEC_OUTPUT_LIMIT)
            .await?;
        let mut text = out.output;
        if out.truncated {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!(
                "[jsh-ssh: 远端输出已截断，仅保留前 {} 字节，实际共 {} 字节]",
                out.captured_bytes, out.total_bytes
            ));
        }
        Ok((out.exit_code, text))
    }

    /// 同 [`Self::exec_and_wait`]，但可配置输出捕获上限并返回结构化的截断状态。
    /// 超过上限后继续排空通道直到退出码/关闭，保证命令能正常结束且不泄露通道。
    pub async fn exec_and_wait_with_limit(
        &self,
        command: &str,
        max_output_bytes: usize,
    ) -> Result<ExecOutput> {
        let handle = self.client_handle();
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| DomainError::network("ssh", format!("打开 exec 通道失败: {e}"), true))?;
        channel
            .exec(true, command.as_bytes())
            .await
            .map_err(|e| DomainError::protocol("ssh", format!("发起 exec 失败: {e}")))?;
        let mut raw: Vec<u8> = Vec::new();
        let mut total_bytes = 0usize;
        let mut truncated = false;
        // 区分「命令返回 0」与「根本没收到退出码」：连接断开时旧实现默认 0，
        // 调用方会把失败当成功。
        let mut code: Option<i32> = None;
        loop {
            let chunk = match channel.wait().await {
                Some(ChannelMsg::Data { data }) => data,
                Some(ChannelMsg::ExtendedData { data, .. }) => data,
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    code = Some(exit_status as i32);
                    continue;
                }
                Some(ChannelMsg::Close) => break,
                None => {
                    return Err(DomainError::network(
                        "ssh",
                        format!(
                            "exec 通道在返回退出码前关闭（连接可能已断开），已收到 {} 字节输出",
                            total_bytes
                        ),
                        true,
                    ));
                }
                _ => continue,
            };
            total_bytes = total_bytes.saturating_add(chunk.len());
            if !truncated && !chunk.is_empty() {
                let available = max_output_bytes.saturating_sub(raw.len());
                if chunk.len() <= available {
                    raw.extend_from_slice(&chunk);
                } else {
                    raw.extend_from_slice(&chunk[..available]);
                    truncated = true;
                }
            }
        }
        let code = code.ok_or_else(|| {
            DomainError::network("ssh", "exec 通道关闭但服务器未返回退出码", true)
        })?;
        let captured_bytes = raw.len();
        let output = decode_exec_output(raw, truncated);
        Ok(ExecOutput {
            exit_code: code,
            output,
            truncated,
            total_bytes,
            captured_bytes,
        })
    }

    /// 返回输出事件流接收端。
    pub fn take_event_stream(&mut self) -> mpsc::Receiver<SshEvent> {
        let (tx, rx) = mpsc::channel(256);
        self.event_tx = Some(tx);
        rx
    }

    /// 驱动 channel 事件循环：把 Data 推到事件流，处理退出状态/关闭。
    /// 由 tokio 任务持续调用；返回 false 表示 channel 已关闭。
    pub async fn pump(&mut self) -> Result<bool> {
        let msg = self
            .read
            .wait()
            .await
            .ok_or_else(|| DomainError::network("ssh", "channel 事件流关闭", false))?;
        match msg {
            ChannelMsg::Data { data } => {
                // 这里只做透传。远端的 DSR 查询（`\x1b[6n`）随 Data 到达前端 xterm.js，
                // 前端自动把 `\x1b[row;colR` 写回终端输入，再经 terminal_input →
                // WritePty → 本 channel 回到远端。Rust 侧不抢答，避免双重应答。
                if let Some(tx) = &self.event_tx {
                    let _ = tx.send(SshEvent::Data(data.to_vec())).await;
                }
            }
            ChannelMsg::ExtendedData { data, .. } => {
                if let Some(tx) = &self.event_tx {
                    let _ = tx.send(SshEvent::Data(data.to_vec())).await;
                }
            }
            ChannelMsg::ExitStatus { exit_status } => {
                if let Some(tx) = &self.event_tx {
                    let _ = tx.send(SshEvent::ExitStatus(exit_status)).await;
                }
            }
            ChannelMsg::Close => {
                if let Some(tx) = &self.event_tx {
                    let _ = tx.send(SshEvent::Closed).await;
                }
                return Ok(false);
            }
            _ => {}
        }
        Ok(true)
    }

    pub async fn write(&self, data: &[u8]) -> Result<()> {
        self.writer().write(data).await
    }

    pub async fn resize(&self, cols: u32, rows: u32) -> Result<()> {
        self.writer().resize(cols, rows).await
    }

    pub async fn close(&self) -> Result<()> {
        let _ = self.writer().close().await;
        self.handle
            .disconnect(Disconnect::ByApplication, "bye", "")
            .await
            .map_err(|e| DomainError::network("ssh", format!("断开失败: {e}"), false))
    }

    pub fn channel_id(&self) -> ChannelId {
        self.channel_id
    }
}

/// `exec_and_wait` 默认输出捕获上限（64 MiB）：足够容纳 dmesg/编译日志等
/// 较大输出，同时保留 OOM 防护；超出时截断并明确报告而非直接失败。
pub const DEFAULT_EXEC_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;

/// [`SshSession::exec_and_wait_with_limit`] 的结构化结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit_code: i32,
    /// 捕获到的输出（截断时最多 `captured_bytes` 字节；按 UTF-8 一次性解码）。
    pub output: String,
    /// 是否因超过上限而截断。
    pub truncated: bool,
    /// 远端实际输出的总字节数（含被丢弃的截断部分）。
    pub total_bytes: usize,
    /// 实际捕获的原始字节数。
    pub captured_bytes: usize,
}

/// 原始字节收齐后只解码一次；若截断恰好切在多字节 UTF-8 字符中间，
/// 丢弃末尾不完整的前缀，避免产生伪 `�`。
fn decode_exec_output(mut bytes: Vec<u8>, truncated: bool) -> String {
    if truncated && !bytes.is_empty() {
        if let Err(err) = std::str::from_utf8(&bytes) {
            if err.error_len().is_none() {
                let valid = err.valid_up_to();
                bytes.truncate(valid);
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// 将 SSH 握手/算法协商错误转成可操作提示：老服务器（仅支持 ssh-rsa/SHA-1 等）
/// 没有共同算法时明确引导用户开启 legacyAlgorithms。
fn handshake_error_detail(legacy: bool, err: &russh::Error) -> String {
    match err {
        russh::Error::NoCommonAlgo { kind, theirs, .. } => {
            let hint = if legacy {
                "已启用 legacyAlgorithms（包含 ssh-rsa 等遗留算法），但服务器仍与客户端没有共同算法；请检查服务器允许的算法或中间设备配置"
            } else {
                "服务器可能仅支持旧算法（如 ssh-rsa、SHA-1、CBC）；请在连接配置中开启 legacyAlgorithms（兼容旧算法）开关后重试，该选项会追加 ssh-rsa 等遗留算法"
            };
            format!("SSH 算法协商失败（{kind:?}，服务器提供: {theirs:?}）: {err}。{hint}")
        }
        _ => format!("连接失败: {err}"),
    }
}

#[derive(Debug, Clone)]
pub enum SshEvent {
    Data(Vec<u8>),
    ExitStatus(u32),
    Error(String),
    Closed,
}

fn next_handle() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

// ─── 认证编排 ───────────────────────────────────────────────────────────

/// 组装算法偏好列表：现代全量在前（ML-KEM 后量子 / curve25519 / ECDH / DH 大群组、
/// chacha20 / AES-GCM / AES-CTR、ETM HMAC、zlib 压缩），`legacy` 时追加老算法兜底。
/// 服务器按序协商，最终使用的算法由双方共同支持的最优项决定。
fn build_preferred(legacy: bool) -> russh::Preferred {
    use russh::cipher;
    use russh::compression;
    use russh::kex;
    use russh::mac;

    let mut kex_list: Vec<kex::Name> = vec![
        kex::MLKEM768X25519_SHA256,
        kex::CURVE25519,
        kex::CURVE25519_PRE_RFC_8731,
        kex::ECDH_SHA2_NISTP256,
        kex::ECDH_SHA2_NISTP384,
        kex::ECDH_SHA2_NISTP521,
        kex::DH_GEX_SHA256,
        kex::DH_G18_SHA512,
        kex::DH_G17_SHA512,
        kex::DH_G16_SHA512,
        kex::DH_G15_SHA512,
        kex::DH_G14_SHA256,
        kex::EXTENSION_SUPPORT_AS_CLIENT,
        kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
    ];
    let mut cipher_list: Vec<cipher::Name> = vec![
        cipher::CHACHA20_POLY1305,
        cipher::AES_256_GCM,
        cipher::AES_128_GCM,
        cipher::AES_256_CTR,
        cipher::AES_192_CTR,
        cipher::AES_128_CTR,
    ];
    let mut mac_list: Vec<mac::Name> = vec![
        mac::HMAC_SHA512_ETM,
        mac::HMAC_SHA256_ETM,
        mac::HMAC_SHA512,
        mac::HMAC_SHA256,
    ];
    let mut key_list = vec![
        Algorithm::Ed25519,
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP256,
        },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP384,
        },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP521,
        },
        Algorithm::Rsa {
            hash: Some(HashAlg::Sha512),
        },
        Algorithm::Rsa {
            hash: Some(HashAlg::Sha256),
        },
    ];
    if legacy {
        kex_list.extend([kex::DH_G14_SHA1, kex::DH_GEX_SHA1, kex::DH_G1_SHA1]);
        cipher_list.extend([
            cipher::AES_256_CBC,
            cipher::AES_192_CBC,
            cipher::AES_128_CBC,
            cipher::TRIPLE_DES_CBC,
        ]);
        mac_list.extend([mac::HMAC_SHA1_ETM, mac::HMAC_SHA1]);
        // ssh-rsa（SHA-1 签名）已不安全：仅 legacy 模式才宣告。
        key_list.push(Algorithm::Rsa { hash: None });
    }
    russh::Preferred {
        kex: Cow::Owned(kex_list),
        key: Cow::Owned(key_list),
        host_key_certificates: Cow::Borrowed(&[]),
        cipher: Cow::Owned(cipher_list),
        mac: Cow::Owned(mac_list),
        compression: Cow::Owned(vec![
            compression::NONE,
            compression::ZLIB,
            compression::ZLIB_LEGACY,
        ]),
    }
}

/// 单个认证尝试。每个变体携带所用凭证的下标：附加凭证可能属于不同用户，
/// 不能一律用 creds[0] 的用户名去尝试（否则多用户多密钥场景必然失败）。
#[derive(Debug, Clone, Copy, PartialEq)]
enum AuthAttempt {
    /// 无凭证探测（guest 服务器）。
    None(usize),
    /// 第 i 个凭证中的 OpenSSH 用户证书（私钥 + `-cert.pub`）。
    Cert(usize),
    /// 第 i 个凭证中的私钥（裸公钥认证；证书凭证也可回退到该方式）。
    Key(usize),
    /// ssh-agent 全部身份（以第 i 个凭证的用户名尝试）。
    Agent(usize),
    /// 第 i 个凭证中的密码。
    Password(usize),
    /// keyboard-interactive（用第 i 个凭证的密码应答提示）。
    KeyboardInteractive(usize),
}

impl AuthAttempt {
    fn method_kind(&self) -> russh::MethodKind {
        match self {
            Self::None(_) => russh::MethodKind::None,
            Self::Cert(_) | Self::Key(_) | Self::Agent(_) => russh::MethodKind::PublicKey,
            Self::Password(_) => russh::MethodKind::Password,
            Self::KeyboardInteractive(_) => russh::MethodKind::KeyboardInteractive,
        }
    }

    /// 该尝试应使用的凭证下标（用户名/口令均由此凭证提供）。
    fn credential_index(&self) -> usize {
        match self {
            Self::None(i)
            | Self::Cert(i)
            | Self::Key(i)
            | Self::Agent(i)
            | Self::Password(i)
            | Self::KeyboardInteractive(i) => *i,
        }
    }
}

/// 从私钥类凭证中提取 (私钥文本, passphrase)。
/// `PrivateKey` 与 `OpenSshCertificate` 共用同一私钥解析逻辑。
fn key_and_passphrase(secret: &Secret) -> Option<(&str, Option<&str>)> {
    match secret {
        Secret::PrivateKey { key, passphrase } => Some((key, passphrase.as_deref())),
        Secret::OpenSshCertificate {
            key, passphrase, ..
        } => Some((key, passphrase.as_deref())),
        _ => None,
    }
}

/// 依据凭证与用户偏好构造认证计划（顺序即尝试顺序）。
fn build_auth_plan(profile: &ConnectionProfile, creds: &[Credential]) -> Vec<AuthAttempt> {
    let mut methods: Vec<AuthMethod> = profile.options.auth_preference.clone();
    let auto = methods.is_empty();
    if auto {
        // 自动模式：公钥优先，agent 随后，密码兜底，keyboard-interactive 补位。
        methods = vec![
            AuthMethod::PublicKey,
            AuthMethod::Agent,
            AuthMethod::Password,
            AuthMethod::KeyboardInteractive,
        ];
    }
    let has_agent_cred = creds.iter().any(|c| matches!(c.secret, Secret::Agent));
    let has_password_cred = creds
        .iter()
        .any(|c| matches!(c.secret, Secret::Password(_)));
    let mut plan: Vec<AuthAttempt> = Vec::new();
    for m in methods {
        match m {
            AuthMethod::PublicKey => {
                for (i, c) in creds.iter().enumerate() {
                    if key_and_passphrase(&c.secret).is_none() {
                        continue;
                    }
                    // 带证书的凭证先尝试证书认证（服务端可能只接受证书），
                    // 再回退到裸公钥认证（服务端可能同时接受两者）。
                    if matches!(c.secret, Secret::OpenSshCertificate { .. })
                        && !plan.contains(&AuthAttempt::Cert(i))
                    {
                        plan.push(AuthAttempt::Cert(i));
                    }
                    if !plan.contains(&AuthAttempt::Key(i)) {
                        plan.push(AuthAttempt::Key(i));
                    }
                }
            }
            AuthMethod::Agent => {
                // 纯密码凭证的自动模式不应先连接本机 ssh-agent 并逐个尝试身份：
                // 既无必要，又会在 agent 运行着多把无关密钥时给每次连接增加多轮 RTT。
                let allow_agent = !auto || has_agent_cred || !has_password_cred;
                if allow_agent && !plan.contains(&AuthAttempt::Agent(0)) {
                    plan.push(AuthAttempt::Agent(0));
                }
            }
            AuthMethod::Password => {
                if let Some(i) = creds
                    .iter()
                    .position(|c| matches!(c.secret, Secret::Password(_)))
                {
                    if !plan.contains(&AuthAttempt::Password(i)) {
                        plan.push(AuthAttempt::Password(i));
                    }
                }
            }
            AuthMethod::KeyboardInteractive => {
                if let Some(i) = creds
                    .iter()
                    .position(|c| matches!(c.secret, Secret::Password(_)))
                {
                    if !plan.contains(&AuthAttempt::KeyboardInteractive(i)) {
                        plan.push(AuthAttempt::KeyboardInteractive(i));
                    }
                }
            }
        }
    }
    // 没有任何可用凭证时兜底尝试 none（guest 匿名服务器）。
    if plan.is_empty() {
        plan.push(AuthAttempt::None(0));
    }
    plan
}

/// 连接 ssh-agent（unix: SSH_AUTH_SOCK；windows: OpenSSH named pipe）。
#[cfg(unix)]
async fn open_agent() -> Result<AgentClient<tokio::net::UnixStream>> {
    AgentClient::connect_env().await.map_err(|e| {
        DomainError::auth(format!(
            "连接 ssh-agent 失败: {e}（请确认本机 ssh-agent 已启动）"
        ))
    })
}

#[cfg(windows)]
async fn open_agent_pipe(
    pipe: &str,
) -> Result<AgentClient<tokio::net::windows::named_pipe::NamedPipeClient>> {
    AgentClient::connect_named_pipe(pipe).await.map_err(|e| {
        DomainError::auth(format!(
            "连接 ssh-agent 失败: {e}（请确认本机 ssh-agent 已启动）"
        ))
    })
}

#[cfg(windows)]
async fn open_agent() -> Result<AgentClient<tokio::net::windows::named_pipe::NamedPipeClient>> {
    open_agent_pipe(AGENT_PIPE).await
}

/// 身份公钥的 SHA256 指纹（证书身份取底层公钥，与 UI 列表保持一致）。
fn identity_fingerprint(identity: &AgentIdentity) -> String {
    identity
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string()
}

/// 统一指纹文本：大小写不敏感的 `sha256:` 前缀 + 去掉 base64 填充，
/// 与 known_hosts / ssh-add 的展示格式对齐。
fn normalize_agent_fingerprint(fp: &str) -> String {
    let fp = fp.trim();
    match fp.split_once(':') {
        Some((alg, rest)) if alg.eq_ignore_ascii_case("sha256") => {
            format!("SHA256:{}", rest.trim_end_matches('='))
        }
        _ => fp.to_string(),
    }
}

fn identity_info(identity: &AgentIdentity) -> AgentIdentityInfo {
    let key = identity.public_key();
    AgentIdentityInfo {
        fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
        comment: identity.comment().to_string(),
        algorithm: key.algorithm().as_str().to_string(),
        certificate: matches!(identity, AgentIdentity::Certificate { .. }),
    }
}

/// 按允许指纹筛选 agent 身份。
///
/// - `allowed` 为空：全部保留（旧配置 / 默认“全部”）；
/// - 有指纹命中：只保留命中的身份；
/// - 一个都不命中（配置过期 / agent 换过身份）：回退全部，保持旧行为，
///   避免用户因为一条过期配置而完全无法登录。
fn filter_agent_identities(
    identities: Vec<AgentIdentity>,
    allowed: &[String],
) -> Vec<AgentIdentity> {
    if allowed.is_empty() {
        return identities;
    }
    let allowed: Vec<String> = allowed
        .iter()
        .map(|f| normalize_agent_fingerprint(f))
        .collect();
    let is_allowed = |id: &AgentIdentity| {
        allowed.contains(&normalize_agent_fingerprint(&identity_fingerprint(id)))
    };
    if !identities.iter().any(is_allowed) {
        return identities;
    }
    identities.into_iter().filter(is_allowed).collect()
}

/// 列出本机 ssh-agent 的身份（fingerprint / comment / algorithm），不返回私钥。
/// agent 不可用时返回明确错误（供 UI 提示），而不是空列表。
pub async fn list_agent_identities() -> Result<Vec<AgentIdentityInfo>> {
    let mut agent = open_agent().await?;
    let identities = agent
        .request_identities()
        .await
        .map_err(|e| DomainError::auth(format!("读取 agent 身份失败: {e}")))?;
    Ok(identities.iter().map(identity_info).collect())
}

/// 构造 keyboard-interactive 每一轮的应答序列。
///
/// 以「跨轮累计的 prompt 序号」决定填入哪个因子：
/// - 第 0 个 prompt → 密码（常见 "Password:"）；
/// - 第 1 个 prompt → 一次性 OTP（若提供，来自 `JSH_SSH_OTP`）；
/// - 其余 → 空串。
///
/// 服务器可能在一轮里给出多个 prompt，也可能分多轮各给一个（密码 + OTP）；
/// 用累计序号可同时覆盖两种情形。`answered` 是进入本轮前已应答的 prompt 总数，
/// 返回 `(应答列表, 更新后的累计序号)`，便于纯函数单测。
fn keyboard_interactive_responses(
    prompts: &[russh::client::Prompt],
    password: &str,
    otp: Option<&str>,
    answered: usize,
) -> (Vec<String>, usize) {
    // 保持既有行为：无提示时仍回一个密码（部分服务端依赖此填充）。
    if prompts.is_empty() {
        return (vec![password.to_string()], answered);
    }
    let mut next = answered;
    let responses = prompts
        .iter()
        .map(|_| {
            let idx = next;
            next += 1;
            match idx {
                0 => password.to_string(),
                1 => otp.unwrap_or_default().to_string(),
                _ => String::new(),
            }
        })
        .collect();
    (responses, next)
}

/// 认证主循环：按计划依次尝试；每次失败读取服务器 advertised methods，
/// 不在允许列表中的方式直接跳过（与服务器协商，而非盲试）。
async fn authenticate(
    session: &mut Handle<SshClient>,
    profile: &ConnectionProfile,
    creds: &[Credential],
) -> Result<AuthReport> {
    let plan = build_auth_plan(profile, creds);
    let mut remaining: Option<russh::MethodSet> = None;
    let mut last_err = String::from("没有可用的认证方式");

    for attempt in plan {
        // 每次尝试都用自己凭证的用户名，而不是固定的 creds[0]。
        let user = match creds.get(attempt.credential_index()) {
            Some(c) => c.username.clone(),
            None => continue,
        };
        let kind = attempt.method_kind();
        if let Some(set) = &remaining {
            if !set.contains(&kind) {
                info!("跳过认证方式 {kind:?}：服务器不再允许");
                continue;
            }
        }
        match attempt {
            AuthAttempt::None(_) => {
                let res = session
                    .authenticate_none(&user)
                    .await
                    .map_err(|e| DomainError::auth(format!("none 认证失败: {e}")))?;
                if res.success() {
                    return Ok(AuthReport {
                        method: "none",
                        detail: user.clone(),
                    });
                }
                if let AuthResult::Failure {
                    remaining_methods, ..
                } = res
                {
                    remaining = Some(remaining_methods);
                }
                last_err = "服务器不接受匿名登录".into();
            }
            AuthAttempt::Cert(i) => {
                let Secret::OpenSshCertificate {
                    key,
                    passphrase,
                    certificate,
                } = &creds[i].secret
                else {
                    continue;
                };
                // 解析随附的 OpenSSH 用户证书（`-cert.pub` 全文）。
                // 解析失败不中止整个认证计划，仍可继续尝试裸公钥 / agent / 密码。
                let cert = match Certificate::from_openssh(certificate) {
                    Ok(c) => c,
                    Err(e) => {
                        last_err = format!("证书 #{i} 解析失败: {e}");
                        continue;
                    }
                };
                let key_pair = match decode_secret_key(key, passphrase.as_deref()) {
                    Ok(k) => k,
                    Err(e) => {
                        last_err = format!("加载证书私钥 #{i} 失败: {e}");
                        continue;
                    }
                };
                let fingerprint = key_pair.fingerprint(HashAlg::Sha256).to_string();
                let res = session
                    .authenticate_openssh_cert(&user, Arc::new(key_pair), cert)
                    .await
                    .map_err(|e| DomainError::auth(format!("证书认证失败: {e}")))?;
                if res.success() {
                    return Ok(AuthReport {
                        method: "openssh-cert",
                        detail: fingerprint,
                    });
                }
                if let AuthResult::Failure {
                    remaining_methods, ..
                } = res
                {
                    remaining = Some(remaining_methods);
                }
                last_err = format!("证书 {fingerprint} 被服务器拒绝");
            }
            AuthAttempt::Key(i) => {
                let Some((key, passphrase)) =
                    creds.get(i).and_then(|c| key_and_passphrase(&c.secret))
                else {
                    continue;
                };
                // 私钥仅在内存中解析，绝不写入临时文件（docs/00 §4.4 禁止明文落盘）。
                // 解析失败（坏密钥 / 口令错误）只跳过这一个身份：后续的其它私钥、
                // agent 或密码仍应被尝试，不能中止整个认证计划。
                let key_pair = match decode_secret_key(key, passphrase) {
                    Ok(k) => k,
                    Err(e) => {
                        last_err = format!("加载私钥 #{i} 失败: {e}");
                        continue;
                    }
                };
                let fingerprint = key_pair.fingerprint(HashAlg::Sha256).to_string();
                let hash = session
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                let res = session
                    .authenticate_publickey(
                        &user,
                        PrivateKeyWithHashAlg::new(Arc::new(key_pair), hash),
                    )
                    .await
                    .map_err(|e| DomainError::auth(format!("公钥认证失败: {e}")))?;
                if res.success() {
                    return Ok(AuthReport {
                        method: "publickey",
                        detail: fingerprint,
                    });
                }
                if let AuthResult::Failure {
                    remaining_methods, ..
                } = res
                {
                    remaining = Some(remaining_methods);
                }
                last_err = format!("私钥 {fingerprint} 被服务器拒绝");
            }
            AuthAttempt::Agent(_) => {
                let mut agent = match open_agent().await {
                    Ok(a) => a,
                    Err(e) => {
                        last_err = e.to_string();
                        continue;
                    }
                };
                let identities = match agent.request_identities().await {
                    Ok(v) => v,
                    Err(e) => {
                        last_err = format!("读取 agent 身份失败: {e}");
                        continue;
                    }
                };
                if identities.is_empty() {
                    last_err = "ssh-agent 中没有身份".into();
                    continue;
                }
                // 连接级身份筛选（ProtocolOptions.extra["agent_allowed_fingerprints"]）：
                // 缺失或全部不命中时保持旧行为（尝试全部身份）。
                let identities = filter_agent_identities(
                    identities,
                    &jsh_core::agent_allowed_fingerprints(profile),
                );
                if identities.is_empty() {
                    last_err = "ssh-agent 中没有可用身份".into();
                    continue;
                }
                let mut success_report: Option<AuthReport> = None;
                for identity in &identities {
                    let hash = session
                        .best_supported_rsa_hash()
                        .await
                        .ok()
                        .flatten()
                        .flatten();
                    let detail = if identity.comment().is_empty() {
                        identity.public_key().to_string()
                    } else {
                        identity.comment().to_string()
                    };
                    // agent 中的证书身份不再降级为裸公钥：用 agent 作为 signer
                    // 发送完整证书，兼容「只接受证书」的服务器。
                    let res = match identity {
                        AgentIdentity::Certificate { certificate, .. } => {
                            let method = "agent-cert";
                            let r = session
                                .authenticate_certificate_with(
                                    &user,
                                    certificate.clone(),
                                    hash,
                                    &mut agent,
                                )
                                .await;
                            (r, method)
                        }
                        _ => {
                            let r = session
                                .authenticate_publickey_with(
                                    &user,
                                    identity.public_key().into_owned(),
                                    hash,
                                    &mut agent,
                                )
                                .await;
                            (r, "agent")
                        }
                    };
                    let (res, method) = res;
                    match res {
                        Ok(r) if r.success() => {
                            success_report = Some(AuthReport { method, detail });
                            break;
                        }
                        Ok(r) => {
                            if let AuthResult::Failure {
                                remaining_methods, ..
                            } = r
                            {
                                remaining = Some(remaining_methods);
                            }
                        }
                        Err(e) => {
                            last_err = format!("agent 身份签名失败: {e}");
                            break;
                        }
                    }
                }
                if let Some(report) = success_report {
                    return Ok(report);
                }
            }
            AuthAttempt::Password(i) => {
                let Secret::Password(pw) = &creds[i].secret else {
                    continue;
                };
                let res = session
                    .authenticate_password(&user, pw)
                    .await
                    .map_err(|e| DomainError::auth(format!("密码认证失败: {e}")))?;
                if res.success() {
                    return Ok(AuthReport {
                        method: "password",
                        detail: user.clone(),
                    });
                }
                if let AuthResult::Failure {
                    remaining_methods, ..
                } = res
                {
                    remaining = Some(remaining_methods);
                }
                last_err = "密码被服务器拒绝".into();
            }
            AuthAttempt::KeyboardInteractive(i) => {
                // 用该尝试自身的凭证口令，与上面选用的用户名保持一致。
                let Some(Secret::Password(pw)) = creds.get(i).map(|c| &c.secret) else {
                    continue;
                };
                let pw = pw.clone();
                // 一次性第二因子（OTP）：从进程内内存槽读入后立即消费清除，
                // 避免修改全局环境变量（Unix 多线程 UB / 泄露到子进程）与跨连接复用。
                let otp = take_pending_otp();
                let mut resp = session
                    .authenticate_keyboard_interactive_start(&user, None)
                    .await
                    .map_err(|e| DomainError::auth(format!("keyboard-interactive 失败: {e}")))?;
                let mut rounds = 0u8;
                // 跨轮累计已应答的 prompt 数，用于判断当前因子是密码还是 OTP。
                let mut answered = 0usize;
                loop {
                    match resp {
                        russh::client::KeyboardInteractiveAuthResponse::Success => {
                            return Ok(AuthReport {
                                method: "keyboard-interactive",
                                detail: user.clone(),
                            });
                        }
                        russh::client::KeyboardInteractiveAuthResponse::Failure {
                            remaining_methods,
                            ..
                        } => {
                            remaining = Some(remaining_methods);
                            last_err = "keyboard-interactive 被服务器拒绝".into();
                            break;
                        }
                        russh::client::KeyboardInteractiveAuthResponse::InfoRequest {
                            prompts,
                            ..
                        } => {
                            rounds += 1;
                            if rounds > 3 {
                                last_err = "keyboard-interactive 提示轮数过多，已中止".into();
                                break;
                            }
                            // 首个 prompt 填密码，第二个填一次性 OTP；跨轮累计序号，
                            // 因此「一轮两个 prompt」与「两轮各一个 prompt」都能正确应答。
                            let (responses, next) = keyboard_interactive_responses(
                                &prompts,
                                &pw,
                                otp.as_deref(),
                                answered,
                            );
                            answered = next;
                            resp = session
                                .authenticate_keyboard_interactive_respond(responses)
                                .await
                                .map_err(|e| {
                                    DomainError::auth(format!("keyboard-interactive 应答失败: {e}"))
                                })?;
                        }
                    }
                }
            }
        }
    }

    Err(DomainError::auth(format!("认证失败: {last_err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_ref_never_logged() {
        // 确保 DomainError 不携带明文秘密（凭证只存 keyring）。
        let err = DomainError::auth("认证被服务器拒绝");
        let msg = err.to_string();
        assert!(!msg.contains("password"));
    }

    #[test]
    fn non_ssh_profile_rejected() {
        // 构造一个 RDP profile 传入 connect 应即时返回错误（无需真实网络）。
        let p = ConnectionProfile::new("x", Protocol::Rdp, "127.0.0.1", 3389);
        let cred = Credential {
            username: "u".into(),
            secret: Secret::Password("p".into()),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let result = rt.block_on(SshSession::connect(&p, &cred, 80, 24));
        assert!(result.is_err());
    }

    #[test]
    fn sha1_rsa_only_in_legacy_preferred() {
        let modern = build_preferred(false);
        assert!(
            !modern
                .key
                .iter()
                .any(|k| matches!(k, Algorithm::Rsa { hash: None })),
            "默认算法列表不得宣告 ssh-rsa (SHA-1)"
        );
        let legacy = build_preferred(true);
        assert!(
            legacy
                .key
                .iter()
                .any(|k| matches!(k, Algorithm::Rsa { hash: None })),
            "legacy 模式才允许兜底 ssh-rsa (SHA-1)"
        );
    }

    #[test]
    fn client_ids_never_expose_product_name() {
        for _ in 0..200 {
            let id = random_client_id();
            assert!(id.starts_with("SSH-2.0-"));
            assert!(!id.to_ascii_lowercase().contains("jokershell"));
            assert!(!id.to_ascii_lowercase().contains("jockershell"));
            assert!(!id.to_ascii_lowercase().contains("russh"));
        }
        // 连续多次取样应能取到不止一种标识（池生效）。
        let samples: std::collections::BTreeSet<_> = (0..100).map(|_| random_client_id()).collect();
        assert!(samples.len() > 1);
    }

    #[test]
    fn product_named_custom_banner_is_replaced() {
        let bad = "SSH-2.0-JokerShell".to_string();
        let id = client_id_from(Some(&bad));
        assert!(!id.to_ascii_lowercase().contains("jokershell"));
        assert!(id.starts_with("SSH-2.0-"));

        let good = "SSH-2.0-OpenSSH_9.6p1".to_string();
        assert_eq!(client_id_from(Some(&good)), good);
        assert!(client_id_from(None).starts_with("SSH-2.0-"));
    }

    #[test]
    fn custom_banner_without_protocol_prefix_is_normalized() {
        // 只填后缀：必须补成合法标识行，否则 sshd 解析失败。
        let suffix = "JSH-SELFTEST".to_string();
        assert_eq!(client_id_from(Some(&suffix)), "SSH-2.0-JSH-SELFTEST");
        // CR/LF 注入被剔除，避免污染版本行。
        let injected = "SSH-2.0-Ok\r\nSSH-2.0-Evil".to_string();
        let id = client_id_from(Some(&injected));
        assert!(!id.contains('\r') && !id.contains('\n'));
        assert!(id.starts_with("SSH-2.0-Ok"));
    }

    #[test]
    fn privacy_mode_ignores_custom_banner() {
        let mut p = ConnectionProfile::new("x", Protocol::Ssh, "127.0.0.1", 22);
        p.options.client_banner = Some("SSH-2.0-CorpJumpHost".to_string());
        // 非隐私：尊重用户自定义标识。
        assert_eq!(effective_client_id(&p), "SSH-2.0-CorpJumpHost");
        // 隐私：即使自定义也要回退随机池，避免固定指纹。
        p.options.privacy_mode = true;
        let id = effective_client_id(&p);
        assert!(id.starts_with("SSH-2.0-"));
        assert!(!id.contains("CorpJumpHost"));
    }

    #[test]
    fn auth_plan_keeps_each_credentials_identity() {
        // 回归：附加凭证可能属于另一个用户，不能用 creds[0] 的用户名尝试其密钥。
        let mut p = ConnectionProfile::new("x", Protocol::Ssh, "127.0.0.1", 22);
        p.options.auth_preference = vec![
            AuthMethod::PublicKey,
            AuthMethod::Agent,
            AuthMethod::Password,
            AuthMethod::KeyboardInteractive,
        ];
        let creds = [
            Credential {
                username: "alice".into(),
                secret: Secret::Password("pw".into()),
            },
            Credential {
                username: "bob".into(),
                secret: Secret::PrivateKey {
                    key: "dummy".into(),
                    passphrase: None,
                },
            },
        ];
        let plan = build_auth_plan(&p, &creds);
        let key = plan
            .iter()
            .find(|a| matches!(a, AuthAttempt::Key(_)))
            .expect("应有私钥尝试");
        assert_eq!(key.credential_index(), 1, "私钥应使用第二个凭证的用户名");
        let pass = plan
            .iter()
            .find(|a| matches!(a, AuthAttempt::Password(_)))
            .expect("应有密码尝试");
        assert_eq!(pass.credential_index(), 0);
        let ki = plan
            .iter()
            .find(|a| matches!(a, AuthAttempt::KeyboardInteractive(_)))
            .expect("应有 keyboard-interactive 尝试");
        assert_eq!(ki.credential_index(), 0);
    }

    #[test]
    fn auto_auth_plan_skips_agent_for_password_only_credentials() {
        let p = ConnectionProfile::new("auto-password", Protocol::Ssh, "127.0.0.1", 22);
        let password_creds = [Credential {
            username: "alice".into(),
            secret: Secret::Password("pw".into()),
        }];
        let plan = build_auth_plan(&p, &password_creds);
        assert!(
            !plan.iter().any(|a| matches!(a, AuthAttempt::Agent(_))),
            "纯密码凭证自动模式不应尝试本机 agent: {plan:?}"
        );
        assert!(plan.iter().any(|a| matches!(a, AuthAttempt::Password(0))));

        let agent_creds = [Credential {
            username: "alice".into(),
            secret: Secret::Agent,
        }];
        let agent_plan = build_auth_plan(&p, &agent_creds);
        assert!(agent_plan
            .iter()
            .any(|a| matches!(a, AuthAttempt::Agent(0))));

        // 显式偏好 Agent 时仍尊重用户配置。
        let mut explicit = p.clone();
        explicit.options.auth_preference = vec![AuthMethod::Agent];
        assert!(build_auth_plan(&explicit, &password_creds)
            .iter()
            .any(|a| matches!(a, AuthAttempt::Agent(0))));
    }

    #[test]
    fn auth_plan_includes_certificate_attempts() {
        // 带证书的凭证应纳入公钥尝试：先证书（服务端可能只收证书），再回退裸公钥。
        let mut p = ConnectionProfile::new("x", Protocol::Ssh, "127.0.0.1", 22);
        p.options.auth_preference = vec![AuthMethod::PublicKey];
        let creds = [
            Credential {
                username: "plain".into(),
                secret: Secret::PrivateKey {
                    key: "k".into(),
                    passphrase: None,
                },
            },
            Credential {
                username: "with-cert".into(),
                secret: Secret::OpenSshCertificate {
                    key: "k2".into(),
                    passphrase: None,
                    certificate: "cert".into(),
                },
            },
        ];
        let plan = build_auth_plan(&p, &creds);
        assert!(
            plan.contains(&AuthAttempt::Cert(1)),
            "证书凭证应生成证书尝试"
        );
        assert!(
            plan.contains(&AuthAttempt::Key(1)),
            "证书凭证也应有裸公钥回退"
        );
        assert!(plan.contains(&AuthAttempt::Key(0)));
        assert!(
            !plan.contains(&AuthAttempt::Cert(0)),
            "无证书凭证不应生成证书尝试"
        );
        let cert_pos = plan
            .iter()
            .position(|a| *a == AuthAttempt::Cert(1))
            .expect("证书尝试位置");
        let key_pos = plan
            .iter()
            .position(|a| *a == AuthAttempt::Key(1))
            .expect("公钥尝试位置");
        assert!(cert_pos < key_pos, "证书尝试应优先于裸公钥回退");
        // 每个证书凭证只生成一次证书尝试，避免重复。
        assert_eq!(
            plan.iter().filter(|a| **a == AuthAttempt::Cert(1)).count(),
            1
        );
    }

    #[test]
    fn keyboard_interactive_fills_password_and_otp() {
        let prompt = |s: &str| russh::client::Prompt {
            prompt: s.into(),
            echo: false,
        };

        // 一轮两个 prompt（Password + OTP）：分别填密码与 OTP。
        let (r, next) = keyboard_interactive_responses(
            &[prompt("Password: "), prompt("OTP: ")],
            "pw",
            Some("123456"),
            0,
        );
        assert_eq!(r, vec!["pw", "123456"]);
        assert_eq!(next, 2);

        // 两轮各一个 prompt：跨轮累计序号使第二轮填 OTP 而不是再次填密码。
        let (r1, n1) =
            keyboard_interactive_responses(&[prompt("Password: ")], "pw", Some("654321"), 0);
        assert_eq!(r1, vec!["pw"]);
        let (r2, n2) = keyboard_interactive_responses(&[prompt("OTP: ")], "pw", Some("654321"), n1);
        assert_eq!(r2, vec!["654321"]);
        assert_eq!(n2, 2);

        // 未提供 OTP：保持旧行为（第二个及以后留空）。
        let (r3, _) =
            keyboard_interactive_responses(&[prompt("a"), prompt("b"), prompt("c")], "pw", None, 0);
        assert_eq!(r3, vec!["pw", "", ""]);

        // OTP 仅用于第二个 prompt，不会重复出现在后续 prompt。
        let (r4, _) = keyboard_interactive_responses(
            &[prompt("a"), prompt("b"), prompt("c"), prompt("d")],
            "pw",
            Some("otp"),
            0,
        );
        assert_eq!(r4, vec!["pw", "otp", "", ""]);

        // 空 prompts：保留既有行为（回一个密码），且不推进累计序号。
        let (r5, n5) = keyboard_interactive_responses(&[], "pw", Some("otp"), 0);
        assert_eq!(r5, vec!["pw"]);
        assert_eq!(n5, 0);
    }

    #[test]
    fn privacy_script_disables_shell_history() {
        // 覆盖 bash/zsh 及常见 REPL；缺任何一项都会导致命令历史落盘。
        for needle in [
            "HISTFILE=/dev/null",
            "HISTSIZE=0",
            "HISTFILESIZE=0",
            "SAVEHIST=0",
            "set +o history",
            "history -c",
            "MYSQL_HISTFILE=/dev/null",
        ] {
            assert!(
                PRIVACY_HARDENING_SCRIPT.contains(needle),
                "隐私脚本缺少 {needle}"
            );
        }
    }

    #[test]
    fn privacy_shell_detection_matrix() {
        // 探测命令输出 → 方言。失败/空输出必须回退 POSIX（行为与加探测前一致）。
        let cases: &[(Option<&str>, RemoteShell)] = &[
            (None, RemoteShell::Posix),
            (Some(""), RemoteShell::Posix),
            (Some("%COMSPEC% $env:COMSPEC"), RemoteShell::Posix),
            (Some("/bin/bash %COMSPEC% $env:COMSPEC"), RemoteShell::Posix),
            (
                Some("/usr/bin/zsh %COMSPEC% $env:COMSPEC"),
                RemoteShell::Posix,
            ),
            (
                Some("/usr/bin/fish %COMSPEC% $env:COMSPEC"),
                RemoteShell::Fish,
            ),
            (Some("/bin/tcsh %COMSPEC% $env:COMSPEC"), RemoteShell::Csh),
            (Some("/bin/csh %COMSPEC% $env:COMSPEC"), RemoteShell::Csh),
            // cmd.exe：`$SHELL` 保持字面量，`%COMSPEC%` 展开。
            (Some("$SHELL cmd.exe $env:COMSPEC"), RemoteShell::Cmd),
            // PowerShell：`$env:COMSPEC` 展开，`%COMSPEC%` 保持字面量。
            (Some(" %COMSPEC% cmd.exe"), RemoteShell::PowerShell),
            // 环境里残留 POSIX 的 SHELL 时，仍按 Windows 判定。
            (Some("/bin/bash %COMSPEC% cmd.exe"), RemoteShell::PowerShell),
        ];
        for (probe, want) in cases {
            assert_eq!(
                RemoteShell::detect(*probe),
                *want,
                "探测输出 {probe:?} 应判定为 {want:?}"
            );
        }
    }

    #[test]
    fn privacy_shell_scripts_disable_persistence() {
        // 每种方言都必须关闭"写历史文件"的能力；cmd.exe 没有历史文件，脚本为空。
        assert!(
            PRIVACY_HARDENING_SCRIPT_FISH.contains("fish_history"),
            "fish 脚本缺少 fish_history"
        );
        for needle in ["unset histfile", "set history=0"] {
            assert!(
                PRIVACY_HARDENING_SCRIPT_CSH.contains(needle),
                "csh 脚本缺少 {needle}"
            );
        }
        for needle in ["SaveNothing", "Clear-History"] {
            assert!(
                PRIVACY_HARDENING_SCRIPT_POWERSHELL.contains(needle),
                "PowerShell 脚本缺少 {needle}"
            );
        }
        assert_eq!(RemoteShell::Cmd.hardening_script(), "");
        // 非 POSIX 方言不能误用 POSIX 语法（fish/csh 里 `export`/`set +o` 会报错）。
        for shell in [RemoteShell::Fish, RemoteShell::Csh] {
            assert!(
                !shell.hardening_script().contains("export HISTFILE"),
                "{shell:?} 不应使用 POSIX export 语法"
            );
        }
        assert_eq!(
            RemoteShell::Posix.hardening_script(),
            PRIVACY_HARDENING_SCRIPT
        );
    }

    #[test]
    fn jump_credential_resolution_and_ref_error() {
        let mk = |auth| JumpHostConfig {
            host: "j".into(),
            port: 22,
            username: "u".into(),
            auth,
            proxy: None,
        };
        // Agent / Password / PrivateKey 直接构造凭证，且保留该跳自身用户名。
        let c = jump_credential(&mk(JumpAuth::Agent), 0, None).unwrap();
        assert_eq!(c.username, "u");
        assert!(matches!(c.secret, Secret::Agent));
        let c = jump_credential(&mk(JumpAuth::Password("pw".into())), 0, None).unwrap();
        assert!(matches!(c.secret, Secret::Password(ref p) if p == "pw"));
        let c = jump_credential(
            &mk(JumpAuth::PrivateKey {
                content: "K".into(),
                passphrase: Some("P".into()),
            }),
            0,
            None,
        )
        .unwrap();
        assert!(matches!(
            c.secret,
            Secret::PrivateKey {
                ref key,
                passphrase: Some(ref p)
            } if key == "K" && p == "P"
        ));

        // Ref：无 resolver → 明确错误（含序号、host、key）；有 resolver → 解析出凭证。
        let ref_jump = mk(JumpAuth::Ref("key-1".into()));
        let err = jump_credential(&ref_jump, 1, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("跳板机 #2"), "{msg}");
        assert!(msg.contains("凭证引用需 app 层解析"), "{msg}");
        assert!(msg.contains("key-1"), "{msg}");

        let resolved = Credential {
            username: "resolved".into(),
            secret: Secret::Password("p".into()),
        };
        let c = jump_credential(
            &ref_jump,
            1,
            Some(&|k: &str| {
                if k == "key-1" {
                    Some(resolved.clone())
                } else {
                    None
                }
            }),
        )
        .unwrap();
        assert_eq!(c.username, "resolved");
    }

    #[test]
    fn jump_profile_inherits_privacy_and_clears_recursion() {
        let mut target = ConnectionProfile::new("t", Protocol::Ssh, "target", 22);
        target.options.privacy_mode = true;
        target.options.client_banner = Some("SSH-2.0-Corp".into());
        target.options.auth_preference = vec![AuthMethod::PublicKey];
        target.options.jump_hosts.push(JumpHostConfig::default());
        let jump = JumpHostConfig {
            host: "j1".into(),
            port: 2222,
            username: "u".into(),
            auth: JumpAuth::Agent,
            proxy: None,
        };
        let jp = jump_profile(&target, &jump);
        assert_eq!(jp.host, "j1");
        assert_eq!(jp.port, 2222);
        assert!(jp.options.privacy_mode, "隐私模式应传导到跳板");
        assert!(jp.options.auth_preference.is_empty(), "跳板走自动认证计划");
        assert!(jp.options.jump_hosts.is_empty(), "不得递归解释跳板链");
        let id = effective_client_id(&jp);
        assert!(id.starts_with("SSH-2.0-"));
        assert!(!id.contains("Corp"), "隐私模式忽略自定义 banner");
    }

    // ─── 端到端 wire 证据：经一台跳板 SSH 连到目标 SSH ──────────────────
    // 跳板服务器上开 direct-tcpip 通道并双向转发到目标 TCP；
    // 客户端用 jump_hosts 串起两跳，验证目标能收到客户端写入的数据。

    use russh::keys::PrivateKey;
    use russh::server::{
        Auth as SrvAuth, ChannelOpenHandle as SrvChannelOpenHandle, Handler as SrvHandler,
        Server as SrvServer, Session as SrvSession,
    };
    use tokio::net::TcpListener;

    const TEST_HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACDtArtxhDxb56ckTtUEPuAQeJKE8s1RnbmUdJfWZzzIxAAAAIhkeZoPZHma
DwAAAAtzc2gtZWQyNTUxOQAAACDtArtxhDxb56ckTtUEPuAQeJKE8s1RnbmUdJfWZzzIxA
AAAEC7kGSOHWA28vAs4Cqvdw9iB1aVvsWKy2ZFywIQ1lckl+0Cu3GEPFvnpyRO1QQ+4BB4
koTyzVGduZR0l9ZnPMjEAAAABHRlc3QB
-----END OPENSSH PRIVATE KEY-----";

    #[derive(Clone)]
    struct TargetSrv {
        echo_tx: Arc<mpsc::UnboundedSender<Vec<u8>>>,
        exec_count: usize,
    }
    impl SrvServer for TargetSrv {
        type Handler = Self;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }
    impl SrvHandler for TargetSrv {
        type Error = russh::Error;
        async fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> std::result::Result<SrvAuth, Self::Error> {
            if user == "test" && password == "secret" {
                Ok(SrvAuth::Accept)
            } else {
                Ok(SrvAuth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }
        async fn channel_open_session(
            &mut self,
            _channel: Channel<russh::server::Msg>,
            reply: SrvChannelOpenHandle,
            _session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }
        async fn pty_request(
            &mut self,
            channel: ChannelId,
            _term: &str,
            _col: u32,
            _row: u32,
            _px_w: u32,
            _px_h: u32,
            _modes: &[(russh::Pty, u32)],
            session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            session.channel_success(channel)?;
            Ok(())
        }
        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            session.channel_success(channel)?;
            Ok(())
        }
        async fn exec_request(
            &mut self,
            channel: ChannelId,
            _data: &[u8],
            session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            // 依次模拟仅发送 EOF、仅发送退出状态、拒绝 exec，均不主动发 CLOSE。
            self.exec_count += 1;
            if self.exec_count > 2 {
                return session.channel_failure(channel);
            }
            session.channel_success(channel)?;
            session.data(channel, bytes::Bytes::from_static(b"/bin/"))?;
            session.data(channel, bytes::Bytes::from_static(b"sh"))?;
            if self.exec_count == 1 {
                session.eof(channel)
            } else {
                session.exit_status_request(channel, 0)
            }
        }
        async fn data(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            let _ = self.echo_tx.send(data.to_vec());
            let mut reply = b"ECHO:".to_vec();
            reply.extend_from_slice(data);
            session.data(channel, bytes::Bytes::from(reply))?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn shell_probe_finishes_without_server_close() {
        let cfg = Arc::new(russh::server::Config {
            keys: vec![PrivateKey::from_openssh(TEST_HOST_KEY).unwrap()],
            auth_rejection_time: std::time::Duration::ZERO,
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut server = TargetSrv {
            echo_tx: Arc::new(tx),
            exec_count: 0,
        };
        let task = tokio::spawn(async move { server.run_on_socket(cfg, &listener).await.unwrap() });
        let profile = ConnectionProfile::new("probe", Protocol::Ssh, "127.0.0.1", port);
        let cred = Credential {
            username: "test".into(),
            secret: Secret::Password("secret".into()),
        };
        let session = SshSession::connect(&profile, &cred, 80, 24).await.unwrap();
        let handle = session.client_handle();
        let deadline = std::time::Duration::from_secs(1);
        for event in ["EOF", "ExitStatus"] {
            let result = tokio::time::timeout(deadline, probe_remote_shell(&handle))
                .await
                .unwrap_or_else(|_| panic!("收到 {event} 后仍在等待 CLOSE"));
            assert_eq!(result.as_deref(), Some("/bin/sh"));
        }
        let rejected = tokio::time::timeout(deadline, probe_remote_shell(&handle))
            .await
            .expect("服务端拒绝 exec 后仍在等待 CLOSE");
        assert!(rejected.is_none());
        let _ = session.close().await;
        task.abort();
    }

    #[derive(Clone)]
    struct JumpSrv {
        target_addr: Arc<String>,
    }
    impl SrvServer for JumpSrv {
        type Handler = Self;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }
    impl SrvHandler for JumpSrv {
        type Error = russh::Error;
        async fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> std::result::Result<SrvAuth, Self::Error> {
            if user == "jump" && password == "jumppass" {
                Ok(SrvAuth::Accept)
            } else {
                Ok(SrvAuth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }
        async fn channel_open_direct_tcpip(
            &mut self,
            channel: Channel<russh::server::Msg>,
            _host: &str,
            _port: u32,
            _orig: &str,
            _orig_port: u32,
            reply: SrvChannelOpenHandle,
            _session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            reply.accept().await;
            let addr = self.target_addr.clone();
            tokio::spawn(async move {
                let mut remote = channel.into_stream();
                match tokio::net::TcpStream::connect(&*addr).await {
                    Ok(mut local) => {
                        let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
                    }
                    Err(e) => eprintln!("[jump-wire] 连接目标失败: {e}"),
                }
            });
            Ok(())
        }
    }

    // ─── SSH agent 身份筛选 ─────────────────────────────────────────────

    /// 用同一把合法 ed25519 公钥派生不同密钥（只改最后一个字节）。
    fn agent_identity(last_byte: u8, comment: &str) -> AgentIdentity {
        use base64::Engine;
        use russh::keys::PublicKey;
        let b64 = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
        let mut blob = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        *blob.last_mut().unwrap() = last_byte;
        let b64 = base64::engine::general_purpose::STANDARD.encode(blob);
        let key = PublicKey::from_openssh(&format!("ssh-ed25519 {b64} {comment}")).unwrap();
        AgentIdentity::PublicKey {
            key,
            comment: comment.to_string(),
        }
    }

    #[test]
    fn agent_identity_filter_matches_and_falls_back_to_all() {
        let a = agent_identity(1, "first");
        let b = agent_identity(2, "second");
        let fp_a = identity_fingerprint(&a);
        assert_ne!(fp_a, identity_fingerprint(&b));

        // 命中：只保留允许的身份。
        let filtered = filter_agent_identities(vec![a, b], std::slice::from_ref(&fp_a));
        assert_eq!(filtered.len(), 1);
        assert_eq!(identity_fingerprint(&filtered[0]), fp_a);

        // 不命中（配置过期）：回退全部，保持旧行为。
        let all = filter_agent_identities(
            vec![agent_identity(1, "first"), agent_identity(2, "second")],
            &["SHA256:not-present".into()],
        );
        assert_eq!(all.len(), 2);

        // 空列表 = 全部。
        let all = filter_agent_identities(
            vec![agent_identity(1, "first"), agent_identity(2, "second")],
            &[],
        );
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn agent_allowed_fingerprints_legacy_config_and_normalization() {
        let mut profile = ConnectionProfile::new("h", Protocol::Ssh, "example.com", 22);
        // 旧配置：extra 里没有该键 → 空列表（全部身份）。
        assert!(jsh_core::agent_allowed_fingerprints(&profile).is_empty());
        profile.options.extra.insert(
            jsh_core::AGENT_ALLOWED_FINGERPRINTS_EXTRA.into(),
            " SHA256:abc= , ,sha256:def ".into(),
        );
        assert_eq!(
            jsh_core::agent_allowed_fingerprints(&profile),
            vec!["SHA256:abc=".to_string(), "sha256:def".to_string()]
        );
        assert_eq!(normalize_agent_fingerprint("sha256:abc="), "SHA256:abc");
        assert_eq!(normalize_agent_fingerprint("SHA256:def"), "SHA256:def");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn agent_unavailable_reports_explicit_error() {
        // 不存在的 named pipe：必须返回带 ssh-agent 说明的错误，而不是 panic/空列表。
        match open_agent_pipe(r"\\.\pipe\jsh-test-no-such-agent").await {
            Ok(_) => panic!("不应连接到不存在的 agent 管道"),
            Err(e) => {
                let msg = e.to_string();
                assert!(msg.contains("ssh-agent"), "{msg}");
            }
        }
    }

    #[tokio::test]
    async fn jump_host_tunnels_to_target() {
        let host_key = PrivateKey::from_openssh(TEST_HOST_KEY).expect("测试主机密钥应可解析");
        let srv_cfg = Arc::new(russh::server::Config {
            keys: vec![host_key],
            auth_rejection_time: std::time::Duration::from_millis(0),
            ..Default::default()
        });

        // 目标 SSH 服务器。
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = target_listener.local_addr().unwrap().port();
        let (echo_tx, mut echo_rx) = mpsc::unbounded_channel();
        let target_srv = tokio::spawn({
            let cfg = srv_cfg.clone();
            let mut h = TargetSrv {
                echo_tx: Arc::new(echo_tx),
                exec_count: 0,
            };
            async move {
                h.run_on_socket(cfg, &target_listener).await.unwrap();
            }
        });

        // 跳板 SSH 服务器：direct-tcpip 通道接到目标 TCP。
        let jump_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jump_port = jump_listener.local_addr().unwrap().port();
        let jump_srv = tokio::spawn({
            let cfg = srv_cfg.clone();
            let mut h = JumpSrv {
                target_addr: Arc::new(format!("127.0.0.1:{target_port}")),
            };
            async move {
                h.run_on_socket(cfg, &jump_listener).await.unwrap();
            }
        });

        // 目标 profile 挂一级跳板，目标凭证与跳板凭证相互独立。
        let mut profile =
            ConnectionProfile::new("jump-wire", Protocol::Ssh, "127.0.0.1", target_port);
        profile.options.jump_hosts.push(JumpHostConfig {
            host: "127.0.0.1".into(),
            port: jump_port,
            username: "jump".into(),
            auth: JumpAuth::Password("jumppass".into()),
            proxy: None,
        });
        let target_cred = Credential {
            username: "test".into(),
            secret: Secret::Password("secret".into()),
        };

        let session = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            SshSession::connect(&profile, &target_cred, 80, 24),
        )
        .await
        .expect("经跳板连接超时")
        .expect("经跳板连接应成功");
        assert_eq!(session._jump_handles.len(), 1, "应保活一级跳板会话");

        session.write(b"via-jump").await.unwrap();
        let mut got = false;
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(3) {
            if let Ok(d) = echo_rx.try_recv() {
                if d.as_slice() == b"via-jump" {
                    got = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(got, "目标服务器应收到经跳板 direct-tcpip 转发的数据");

        let _ = session.close().await;
        target_srv.abort();
        jump_srv.abort();
    }

    #[tokio::test]
    async fn two_jump_hosts_chain_in_order() {
        let host_key = PrivateKey::from_openssh(TEST_HOST_KEY).expect("测试主机密钥应可解析");
        let srv_cfg = Arc::new(russh::server::Config {
            keys: vec![host_key],
            auth_rejection_time: std::time::Duration::from_millis(0),
            ..Default::default()
        });

        // 目标 SSH 服务器。
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = target_listener.local_addr().unwrap().port();
        let (echo_tx, mut echo_rx) = mpsc::unbounded_channel();
        let target_srv = tokio::spawn({
            let cfg = srv_cfg.clone();
            let mut h = TargetSrv {
                echo_tx: Arc::new(echo_tx),
                exec_count: 0,
            };
            async move {
                h.run_on_socket(cfg, &target_listener).await.unwrap();
            }
        });

        // 第二跳：direct-tcpip → 目标。
        let jump2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jump2_port = jump2_listener.local_addr().unwrap().port();
        let jump2_srv = tokio::spawn({
            let cfg = srv_cfg.clone();
            let mut h = JumpSrv {
                target_addr: Arc::new(format!("127.0.0.1:{target_port}")),
            };
            async move {
                h.run_on_socket(cfg, &jump2_listener).await.unwrap();
            }
        });

        // 第一跳：direct-tcpip → 第二跳的 SSH 端口。
        let jump1_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jump1_port = jump1_listener.local_addr().unwrap().port();
        let jump1_srv = tokio::spawn({
            let cfg = srv_cfg.clone();
            let mut h = JumpSrv {
                target_addr: Arc::new(format!("127.0.0.1:{jump2_port}")),
            };
            async move {
                h.run_on_socket(cfg, &jump1_listener).await.unwrap();
            }
        });

        let mut profile =
            ConnectionProfile::new("jump-wire-2", Protocol::Ssh, "127.0.0.1", target_port);
        for p in [jump1_port, jump2_port] {
            profile.options.jump_hosts.push(JumpHostConfig {
                host: "127.0.0.1".into(),
                port: p,
                username: "jump".into(),
                auth: JumpAuth::Password("jumppass".into()),
                proxy: None,
            });
        }
        let target_cred = Credential {
            username: "test".into(),
            secret: Secret::Password("secret".into()),
        };

        let session = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            SshSession::connect(&profile, &target_cred, 80, 24),
        )
        .await
        .expect("两级跳板连接超时")
        .expect("两级跳板连接应成功");
        assert_eq!(session._jump_handles.len(), 2, "应保活两级跳板会话");

        session.write(b"via-two-jumps").await.unwrap();
        let mut got = false;
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(3) {
            if let Ok(d) = echo_rx.try_recv() {
                if d.as_slice() == b"via-two-jumps" {
                    got = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(got, "目标服务器应收到经两级跳板转发的数据");

        let _ = session.close().await;
        target_srv.abort();
        jump2_srv.abort();
        jump1_srv.abort();
    }

    #[test]
    fn decode_exec_output_keeps_split_multibyte_and_trims_truncated_tail() {
        let bytes = "你好!".as_bytes().to_vec();
        assert_eq!(decode_exec_output(bytes.clone(), false), "你好!");
        // 截断发生在「你」的 3 字节序列中间：丢弃不完整尾部而不是生成伪替换符。
        assert_eq!(decode_exec_output(bytes[..2].to_vec(), true), "");
        assert_eq!(decode_exec_output(bytes[..4].to_vec(), true), "你");
        // 非截断场景的真实非法字节仍按 lossy 替换，不丢后续内容。
        assert_eq!(decode_exec_output(vec![0xff, b'a'], false), "\u{fffd}a");
    }

    #[test]
    fn handshake_no_common_algo_mentions_legacy_toggle_and_ssh_rsa() {
        let err = russh::Error::NoCommonAlgo {
            kind: russh::AlgorithmKind::Key,
            ours: vec!["ssh-ed25519".into()],
            theirs: vec!["ssh-rsa".into()],
        };
        let modern = handshake_error_detail(false, &err);
        assert!(modern.contains("legacyAlgorithms"), "{modern}");
        assert!(modern.contains("ssh-rsa"), "{modern}");
        let legacy = handshake_error_detail(true, &err);
        assert!(legacy.contains("legacyAlgorithms"), "{legacy}");
        assert!(legacy.contains("ssh-rsa"), "{legacy}");
    }

    #[derive(Clone)]
    struct ExecTestSrv {
        /// 0 = 分片 UTF-8，1 = 大量输出
        mode: u8,
    }
    impl SrvServer for ExecTestSrv {
        type Handler = Self;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }
    impl SrvHandler for ExecTestSrv {
        type Error = russh::Error;
        async fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> std::result::Result<SrvAuth, Self::Error> {
            if user == "test" && password == "secret" {
                Ok(SrvAuth::Accept)
            } else {
                Ok(SrvAuth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }
        async fn channel_open_session(
            &mut self,
            _channel: Channel<russh::server::Msg>,
            reply: SrvChannelOpenHandle,
            _session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }
        async fn pty_request(
            &mut self,
            channel: ChannelId,
            _term: &str,
            _col: u32,
            _row: u32,
            _px_w: u32,
            _px_h: u32,
            _modes: &[(russh::Pty, u32)],
            session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            session.channel_success(channel)?;
            Ok(())
        }
        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            session.channel_success(channel)?;
            Ok(())
        }
        async fn exec_request(
            &mut self,
            channel: ChannelId,
            _data: &[u8],
            session: &mut SrvSession,
        ) -> std::result::Result<(), Self::Error> {
            session.channel_success(channel)?;
            if self.mode == 0 {
                // "你!" 的 UTF-8 字节故意拆成两个 SSH Data 包。
                session.data(channel, bytes::Bytes::from_static(&[0xE4, 0xBD]))?;
                session.data(channel, bytes::Bytes::from_static(&[0xA0, b'!']))?;
                session.exit_status_request(channel, 7)?;
                session.eof(channel)?;
                session.close(channel)?;
            } else {
                let chunk = vec![b'A'; 512];
                for _ in 0..4 {
                    session.data(channel, bytes::Bytes::from(chunk.clone()))?;
                }
                session.exit_status_request(channel, 3)?;
                session.eof(channel)?;
                session.close(channel)?;
            }
            Ok(())
        }
    }

    async fn start_exec_test_server(mode: u8) -> (u16, tokio::task::JoinHandle<()>) {
        let cfg = Arc::new(russh::server::Config {
            keys: vec![PrivateKey::from_openssh(TEST_HOST_KEY).unwrap()],
            auth_rejection_time: std::time::Duration::ZERO,
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let mut server = ExecTestSrv { mode };
            let _ = server.run_on_socket(cfg, &listener).await;
        });
        (port, handle)
    }

    async fn connect_exec_test(port: u16) -> SshSession {
        let profile = ConnectionProfile::new("exec-test", Protocol::Ssh, "127.0.0.1", port);
        let cred = Credential {
            username: "test".into(),
            secret: Secret::Password("secret".into()),
        };
        SshSession::connect(&profile, &cred, 80, 24)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn exec_and_wait_preserves_utf8_split_across_data_chunks() {
        let (port, server) = start_exec_test_server(0).await;
        let session = connect_exec_test(port).await;
        let (code, out) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            session.exec_and_wait("echo utf8"),
        )
        .await
        .expect("exec 超时")
        .unwrap();
        assert_eq!(code, 7);
        assert_eq!(out, "你!", "跨数据块拆分的 UTF-8 不能被破坏: {out:?}");
        let _ = session.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn exec_and_wait_truncates_instead_of_erroring() {
        let (port, server) = start_exec_test_server(1).await;
        let session = connect_exec_test(port).await;
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            session.exec_and_wait_with_limit("large output", 100),
        )
        .await
        .expect("exec 超时")
        .unwrap();
        assert_eq!(out.exit_code, 3);
        assert!(out.truncated);
        assert_eq!(out.total_bytes, 2048);
        assert_eq!(out.captured_bytes, 100);
        assert_eq!(out.output.len(), 100);
        assert!(out.output.bytes().all(|b| b == b'A'));

        // 旧接口也应成功返回并带明确截断标记，而不是硬错误。
        let (code, text) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            session.exec_and_wait("large output via legacy api"),
        )
        .await
        .expect("exec 超时")
        .unwrap();
        assert_eq!(code, 3);
        // 2048 小于默认 64MiB 上限，因此完整返回且无截断标记。
        assert_eq!(text.len(), 2048);
        let _ = session.close().await;
        server.abort();
    }
}
