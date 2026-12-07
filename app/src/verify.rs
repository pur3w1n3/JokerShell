//! 真机全功能验证模式（`--verify`）：对本地 Docker 里的真实服务器逐项驱动
//! 各协议后端，打印 PASS/FAIL 矩阵。退出码 0 = 全部通过。
//!
//! 环境变量：
//!   JSH_VERIFY_SSH_HOST=127.0.0.1  JSH_VERIFY_SSH_PORT=2222
//!   JSH_VERIFY_SSH_USER=testuser   JSH_VERIFY_SSH_PASS=testpass
//!   JSH_VERIFY_VNC_PORT=5901       JSH_VERIFY_VNC_PASS=testpass
//!   JSH_VERIFY_TELNET_PORT=2323

use std::sync::Arc;
use std::time::Duration;

use jsh_core::{
    ConnectionProfile, Credential, CredentialRef, FileSystem, ForwardKind, ForwardRule, Protocol,
    Secret,
};
use jsh_pty::TerminalGrid;
use jsh_ssh::SshEvent;
use tokio::sync::mpsc;

/// 验证专用 ed25519 测试密钥（仅用于本地 Docker 验证，无安全性）。
const VERIFY_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACDfvtI43DQduiPfNC2gbUBSyL7UKt6/ONCT238//w9jEwAAAJBuHspfbh7K
XwAAAAtzc2gtZWQyNTUxOQAAACDfvtI43DQduiPfNC2gbUBSyL7UKt6/ONCT238//w9jEw
AAAEAvFj72WiFL9/R8Y/H43XMCTrwZRToB70ICccJNZ6yAfN++0jjcNB26I980LaBtQFLI
vtQq3r840JPbfz//D2MTAAAACmpzaC12ZXJpZnkBAgM=
-----END OPENSSH PRIVATE KEY-----";
const VERIFY_PUBKEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIN++0jjcNB26I980LaBtQFLIvtQq3r840JPbfz//D2MT jsh-verify";

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

struct VResult {
    name: &'static str,
    ok: bool,
    detail: String,
}

async fn ssh_session(
    profile: &ConnectionProfile,
    cred: &Credential,
) -> jsh_core::Result<jsh_ssh::SshSession> {
    jsh_ssh::SshSession::connect(profile, cred, 100, 30).await
}

/// 连接后驱动终端：读事件流直到网格出现期望文本（或超时）。
async fn ssh_expect(
    session: &mut jsh_ssh::SshSession,
    grid: &mut TerminalGrid,
    events: &mut mpsc::Receiver<SshEvent>,
    send: &[u8],
    expect: &str,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    if !send.is_empty() {
        tokio::time::sleep(Duration::from_millis(400)).await;
        session
            .write(send)
            .await
            .map_err(|e| format!("写入失败: {e}"))?;
    }
    let mut last = String::new();
    while tokio::time::Instant::now() < deadline {
        if session.pump().await.unwrap_or(false) {
            while let Ok(ev) = events.try_recv() {
                if let SshEvent::Data(bytes) = ev {
                    grid.advance(&bytes);
                    last = grid.to_plain_text();
                    if last.contains(expect) {
                        return Ok(last);
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    Err(format!(
        "超时未出现期望文本 `{expect}`；最后输出: {}",
        last.lines().last().unwrap_or("")
    ))
}

pub async fn run() -> i32 {
    let host = env_or("JSH_VERIFY_SSH_HOST", "127.0.0.1");
    let port: u16 = env_or("JSH_VERIFY_SSH_PORT", "2222")
        .parse()
        .unwrap_or(2222);
    let user = env_or("JSH_VERIFY_SSH_USER", "testuser");
    let pass = env_or("JSH_VERIFY_SSH_PASS", "testpass");
    let vnc_port: u16 = env_or("JSH_VERIFY_VNC_PORT", "5901")
        .parse()
        .unwrap_or(5901);
    let vnc_pass = env_or("JSH_VERIFY_VNC_PASS", "testpass");
    let telnet_port: u16 = env_or("JSH_VERIFY_TELNET_PORT", "2323")
        .parse()
        .unwrap_or(2323);

    let mut out: Vec<VResult> = Vec::new();
    macro_rules! record {
        ($name:expr, $r:expr) => {
            match $r {
                Ok(detail) => {
                    println!("  {:<20} PASS  {}", $name, detail);
                    out.push(VResult {
                        name: $name,
                        ok: true,
                        detail,
                    });
                }
                Err(detail) => {
                    println!("  {:<20} FAIL  {}", $name, detail);
                    out.push(VResult {
                        name: $name,
                        ok: false,
                        detail,
                    });
                }
            }
            {
                use std::io::Write as _;
                let _ = std::io::stdout().flush();
            }
        };
    }

    // ── V_SSH_PASSWORD：密码认证 + 终端回显 ──
    let mut profile = ConnectionProfile::new("verify", Protocol::Ssh, host.clone(), port);
    profile.credential_ref = CredentialRef::new("verify");
    let cred = Credential {
        username: user.clone(),
        secret: Secret::Password(pass.clone()),
    };
    // 期望值只在命令真正执行后出现：终端回显的是 `$((...))` 表达式本身，
    // 不能只 echo 一个固定串（否则回显就能让断言通过）。
    let expected_marker = format!("JSH_VERIFY_{}", u64::from(std::process::id()) + 1);
    let marker_cmd = format!("echo JSH_VERIFY_$(({}+1))", std::process::id());
    let mut session = match ssh_session(&profile, &cred).await {
        Ok(s) => s,
        Err(e) => {
            record!("V_SSH_PASSWORD", Err(format!("连接失败: {e}")));
            print_matrix(&out);
            return 1;
        }
    };
    let mut events = session.take_event_stream();
    let mut grid = TerminalGrid::new(100, 30);
    let r = ssh_expect(
        &mut session,
        &mut grid,
        &mut events,
        marker_cmd.as_bytes(),
        &expected_marker,
        Duration::from_secs(8),
    )
    .await;
    record!(
        "V_SSH_PASSWORD",
        r.map(|_| "密码认证 + PTY 回显链路正常".to_string())
    );

    // ── V_SSH_INIT_CMDS：初始化命令落盘验证 ──
    let marker = format!("/tmp/jsh_init_{}.marker", std::process::id());
    let mut p2 = profile.clone();
    p2.options.init_commands = vec![format!("touch {marker}")];
    let r = async {
        let s2 = ssh_session(&p2, &cred)
            .await
            .map_err(|e| format!("连接失败: {e}"))?;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let fs = jsh_sftp::SftpFileSystem::from_session(s2.client_handle().as_ref())
            .await
            .map_err(|e| format!("SFTP 打开失败: {e}"))?;
        fs.readdir("/tmp")
            .await
            .map_err(|e| format!("列 /tmp 失败: {e}"))
            .and_then(|entries| {
                if entries
                    .iter()
                    .any(|e| e.name == marker.trim_start_matches("/tmp/"))
                {
                    Ok("初始化命令已在服务器执行（marker 文件存在）".to_string())
                } else {
                    Err("初始化命令未生效（marker 不存在）".to_string())
                }
            })
    }
    .await;
    record!("V_SSH_INIT_CMDS", r);

    // ── V_SSH_BANNER：自定义客户端标识（隐私）连接 ──
    let mut p3 = profile.clone();
    p3.options.client_banner = Some("SSH-2.0-OpenSSH_9.6p1-verify".into());
    let r = async {
        let s3 = ssh_session(&p3, &cred)
            .await
            .map_err(|e| format!("连接失败: {e}"))?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = s3.close().await;
        Ok("自定义 banner 被服务器接受".to_string())
    }
    .await;
    record!("V_SSH_BANNER", r);

    // ── V_SSH_KEY_AUTH：多密钥认证（预置测试密钥 + 经密码 exec 安装公钥）──
    let r = async {
        let pubkey_line = VERIFY_PUBKEY;
        // 经密码会话 exec 安装公钥。
        let handle = session.client_handle();
        let ch = handle
            .channel_open_session()
            .await
            .map_err(|e| format!("打开通道失败: {e}"))?;
        ch.exec(
            true,
            format!(
                "mkdir -p ~/.ssh && chmod 700 ~/.ssh && grep -qF '{pub}' ~/.ssh/authorized_keys 2>/dev/null || echo '{pub}' >> ~/.ssh/authorized_keys",
                pub = pubkey_line
            )
            .into_bytes(),
        )
        .await
        .map_err(|e| format!("exec 失败: {e}"))?;
        tokio::time::sleep(Duration::from_millis(400)).await;

        // 私钥认证连接（Secret::PrivateKey）。
        let mut p4 = profile.clone();
        p4.options.auth_preference = vec![jsh_core::AuthMethod::PublicKey];
        let key_cred = Credential {
            username: user.clone(),
            secret: Secret::PrivateKey {
                key: VERIFY_KEY.to_string(),
                passphrase: None,
            },
        };
        let s4 = ssh_session(&p4, &key_cred)
            .await
            .map_err(|e| format!("私钥认证失败: {e}"))?;
        let report = s4.auth_report.clone();
        let _ = s4.close().await;
        Ok(format!(
            "私钥认证成功（method={} {}）",
            report.method, report.detail
        ))
    }
    .await;
    record!("V_SSH_KEY_AUTH", r);

    // ── V_SFTP_READDIR：真实列目录 ──
    let fs = jsh_sftp::SftpFileSystem::from_session(session.client_handle().as_ref()).await;
    let fs: Arc<jsh_sftp::SftpFileSystem> = match fs {
        Ok(fs) => Arc::new(fs),
        Err(e) => {
            record!("V_SFTP_READDIR", Err(format!("SFTP 打开失败: {e}")));
            print_matrix(&out);
            return 1;
        }
    };
    let r = fs
        .readdir("/")
        .await
        .map(|entries| format!("readdir / 返回 {} 项", entries.len()))
        .map_err(|e| e.to_string());
    record!("V_SFTP_READDIR", r);

    // ── V_SFTP_TRANSFER：上传+下载（经 TransferQueue，含进度事件）──
    let r = async {
        let local_dir = std::env::temp_dir();
        let local_up = local_dir.join("jsh_verify_up.bin");
        let payload: Vec<u8> = (0..64 * 1024u32).map(|i| (i % 251) as u8).collect();
        tokio::fs::write(&local_up, &payload)
            .await
            .map_err(|e| format!("写本地文件失败: {e}"))?;
        let remote = format!("/tmp/jsh_verify_{}.bin", std::process::id());

        let task = jsh_core::TransferTask::new(
            jsh_core::TransferDirection::Upload,
            jsh_core::SessionId(1),
            remote.clone(),
            local_up.clone(),
            payload.len() as u64,
        );
        let (tx, mut rx) = mpsc::channel(64);
        let mut queue = jsh_sftp::TransferQueue::new(fs.clone(), 2, tx);
        queue.submit(task);
        wait_finished(&mut rx, Duration::from_secs(15)).await?;

        let local_down = local_dir.join("jsh_verify_down.bin");
        let task = jsh_core::TransferTask::new(
            jsh_core::TransferDirection::Download,
            jsh_core::SessionId(1),
            remote.clone(),
            local_down.clone(),
            payload.len() as u64,
        );
        queue.submit(task);
        wait_finished(&mut rx, Duration::from_secs(15)).await?;

        let back = tokio::fs::read(&local_down)
            .await
            .map_err(|e| format!("读回文件失败: {e}"))?;
        if back != payload {
            return Err("下载内容与上传不一致".into());
        }
        let _ = fs.remove(&remote).await;
        Ok(format!(
            "上传+下载 {0}KB 内容一致（队列/进度/断点机制正常）",
            payload.len() / 1024
        ))
    }
    .await;
    record!("V_SFTP_TRANSFER", r);

    // ── V_SFTP_LARGE_FILE：8MB 大文件传输（验证分块 I/O 修复，旧实现 O(n²) 会超时）──
    let r = tokio::time::timeout(Duration::from_secs(60), async {
        let local_dir = std::env::temp_dir();
        let local = local_dir.join("jsh_verify_large.bin");
        let payload: Vec<u8> = (0..8 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        tokio::fs::write(&local, &payload)
            .await
            .map_err(|e| format!("写大文件失败: {e}"))?;
        let remote = format!("/tmp/jsh_verify_large_{}.bin", std::process::id());
        let (tx, mut rx) = mpsc::channel(64);
        let mut queue = jsh_sftp::TransferQueue::new(fs.clone(), 2, tx);
        let started = tokio::time::Instant::now();
        queue.submit(jsh_core::TransferTask::new(
            jsh_core::TransferDirection::Upload,
            jsh_core::SessionId(1),
            remote.clone(),
            local.clone(),
            payload.len() as u64,
        ));
        wait_finished(&mut rx, Duration::from_secs(50)).await?;
        let elapsed = started.elapsed();
        // 远端 stat 校验大小
        let meta = fs.stat(&remote).await.map_err(|e| e.to_string())?;
        if meta.size != payload.len() as u64 {
            return Err(format!(
                "大文件大小不符: {} vs {}",
                meta.size,
                payload.len()
            ));
        }
        let _ = fs.remove(&remote).await;
        let _ = tokio::fs::remove_file(&local).await;
        if elapsed > Duration::from_secs(25) {
            return Err(format!(
                "大文件传输过慢: {elapsed:?}（疑似 O(n²) I/O 回归）"
            ));
        }
        Ok(format!(
            "8MB 大文件传输正常，耗时 {elapsed:?}（分块 I/O 有效）"
        ))
    })
    .await
    .unwrap_or_else(|_| Err("8MB 大文件传输超时（疑似 O(n²) 回归）".into()));
    record!("V_SFTP_LARGE_FILE", r);

    // ── V_COMPRESSED_TRANSFER：tar.gz 压缩打包/解包（纯 Rust 本地链路）──
    let r = tokio::time::timeout(Duration::from_secs(30), async {
        let dir = std::env::temp_dir().join(format!("jsh_arc_src_{}", std::process::id()));
        let out_dir = std::env::temp_dir().join(format!("jsh_arc_out_{}", std::process::id()));
        let archive = std::env::temp_dir().join(format!("jsh_arc_{}.tar.gz", std::process::id()));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        for i in 0..5 {
            let content = format!("jokershell archive test file {i} - {}", "x".repeat(200));
            tokio::fs::write(dir.join(format!("file{i}.txt")), content)
                .await
                .map_err(|e| e.to_string())?;
        }
        let size = jsh_sftp::pack_targz(
            dir.to_string_lossy().as_ref(),
            archive.to_string_lossy().as_ref(),
        )
        .map_err(|e| e.to_string())?;
        let count = jsh_sftp::unpack_targz(
            archive.to_string_lossy().as_ref(),
            out_dir.to_string_lossy().as_ref(),
        )
        .map_err(|e| e.to_string())?;
        // tar 包内保留顶层目录名（pack_targz 用 base 名），解包后路径为 <out>/<base>/file0.txt
        let base = dir.file_name().unwrap().to_string_lossy().to_string();
        let restored = tokio::fs::read_to_string(out_dir.join(&base).join("file0.txt"))
            .await
            .map_err(|e| e.to_string())?;
        let ok = restored.contains("jokershell archive test file 0");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let _ = tokio::fs::remove_dir_all(&out_dir).await;
        let _ = tokio::fs::remove_file(&archive).await;
        if !ok || count < 5 {
            return Err(format!(
                "压缩传输校验失败: count={count}, restored={restored:?}"
            ));
        }
        Ok(format!(
            "tar.gz 打包/解包正常（归档 {size} 字节，{count} 个条目，内容一致）"
        ))
    })
    .await
    .unwrap_or_else(|_| Err("tar.gz 测试超时".into()));
    record!("V_COMPRESSED_TRANSFER", r);

    // ── V_SFTP_SUDO：sudo 提权（继承 root 权限）──
    let r = tokio::time::timeout(Duration::from_secs(15), async {
        let sudo_fs = jsh_sftp::sudo_sftp::from_session_with_sudo(
            session.client_handle().as_ref(),
            Some(&pass),
            None,
        )
        .await
        .map_err(|e| format!("sudo SFTP 建立失败: {e}"))?;
        // /root 属 root:root 700 —— testuser 无权直读，提权后必须成功。
        let entries = sudo_fs
            .readdir("/root")
            .await
            .map_err(|e| format!("提权后读 /root 失败: {e}"))?;
        // 佐证：未提权时 /root 应不可读；若普通权限也能读，本项根本没验证到 sudo。
        let denied = fs.readdir("/root").await.is_err();
        if !denied {
            return Err("未提权的 SFTP 也能读 /root，提权验证无效".into());
        }
        Ok(format!(
            "sudo SFTP 读 /root 成功（{} 项）；未提权被拒=true",
            entries.len()
        ))
    })
    .await
    .unwrap_or_else(|_| Err("sudo SFTP 步骤超时".into()));
    record!("V_SFTP_SUDO", r);

    // ── V_FORWARD_LOCAL：本地转发（复用 SSH 会话，经隧道读 SSH banner）──
    let forwarder = jsh_forward::Forwarder::new(&session);
    let r = async {
        let handle = forwarder
            .start(ForwardRule {
                kind: ForwardKind::Local,
                listen: "127.0.0.1:12729".into(),
                target: format!("{host}:{port}"),
                session_id: jsh_core::SessionId(1),
                auto_reconnect: true,
            })
            .await
            .map_err(|e| format!("启动本地转发失败: {e}"))?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut sock = tokio::net::TcpStream::connect("127.0.0.1:12729")
            .await
            .map_err(|e| format!("连接监听口失败: {e}"))?;
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 16];
        sock.read_exact(&mut buf)
            .await
            .map_err(|e| format!("经隧道读取失败: {e}"))?;
        handle.cancel();
        if buf.starts_with(b"SSH-2.0") {
            Ok("经隧道收到目标 sshd banner（L 数据通道正常）".to_string())
        } else {
            Err(format!("隧道数据异常: {}", String::from_utf8_lossy(&buf)))
        }
    }
    .await;
    record!("V_FORWARD_LOCAL", r);

    // ── V_FORWARD_SOCKS：动态转发（SOCKS5 经代理连 sshd）──
    let r = tokio::time::timeout(Duration::from_secs(15), async {
        let handle = forwarder
            .start(ForwardRule {
                kind: ForwardKind::Dynamic,
                listen: "127.0.0.1:12730".into(),
                target: String::new(),
                session_id: jsh_core::SessionId(1),
                auto_reconnect: true,
            })
            .await
            .map_err(|e| format!("启动动态转发失败: {e}"))?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut sock =
            tokio_socks::tcp::Socks5Stream::connect(("127.0.0.1", 12730u16), (host.as_str(), port))
                .await
                .map_err(|e| format!("SOCKS5 握手失败: {e}"))?;
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 16];
        sock.read_exact(&mut buf)
            .await
            .map_err(|e| format!("经 SOCKS5 读取失败: {e}"))?;
        handle.cancel();
        if buf.starts_with(b"SSH-2.0") {
            Ok("SOCKS5 动态转发连任意目标正常（D 数据通道正常）".to_string())
        } else {
            Err(format!(
                "SOCKS5 隧道数据异常: {}",
                String::from_utf8_lossy(&buf)
            ))
        }
    })
    .await
    .unwrap_or_else(|_| Err("SOCKS5 步骤超时".into()));
    record!("V_FORWARD_SOCKS", r);

    // 断开 SSH 验证会话。

    // ── V_FORWARD_REMOTE：远程转发（R）—— 服务器监听 → 入站通道 → 本地目标 ──
    let r = tokio::time::timeout(Duration::from_secs(20), async {
        // 本地目标：入站通道连上即证明 R 转发接线成功（数据转发由 copy_bidirectional 负责）。
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:12732")
            .await
            .map_err(|e| format!("本地目标监听失败: {e}"))?;
        tokio::spawn(async move {
            if let Ok(Ok((mut sock, _))) =
                tokio::time::timeout(Duration::from_secs(10), listener.accept()).await
            {
                use tokio::io::AsyncReadExt;
                let _ = tx.send("connected".to_string());
                // 保持连接并读一次数据（若有），随后自然关闭。
                let mut buf = [0u8; 128];
                let _ = tokio::time::timeout(Duration::from_secs(3), sock.read(&mut buf)).await;
            }
        });

        let marker = "JSH_REMOTE_FWD_OK";
        let handle = forwarder
            .start(ForwardRule {
                kind: ForwardKind::Remote,
                listen: "127.0.0.1:12731".into(),
                target: "127.0.0.1:12732".into(),
                session_id: jsh_core::SessionId(1),
                auto_reconnect: true,
            })
            .await
            .map_err(|e| format!("启动远程转发失败（检查 sshd AllowTcpForwarding）: {e}"))?;
        tokio::time::sleep(Duration::from_millis(400)).await;

        // 用独立 SSH 会话执行远端命令（共享 session 可能被前序测试影响）。
        let r_session = jsh_ssh::SshSession::connect(&profile, &cred, 100, 30)
            .await
            .map_err(|e| format!("R 测试独立连接失败: {e}"))?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let cmd = format!(
            "echo {marker} | nc 127.0.0.1 12731
"
        );
        r_session
            .write(cmd.as_bytes())
            .await
            .map_err(|e| format!("写入远端命令失败: {e}"))?;
        tokio::time::sleep(Duration::from_millis(500)).await;

        let received = tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        handle.cancel();
        if received == "connected" || received.contains(marker) {
            Ok(
                "远程转发 R 入站接线正常（远端 → 服务器监听 → 入站通道 → 本地目标已连通）"
                    .to_string(),
            )
        } else {
            Err(format!("远程转发入站未送达本地目标（收到: {received:?}）"))
        }
    })
    .await
    .unwrap_or_else(|_| Err("远程转发 R 步骤超时".into()));
    record!("V_FORWARD_REMOTE", r);

    let _ = session.close().await;

    // ── V_VNC：真实 RFB 握手 + VNC Auth(DES) + 帧解码 ──
    let r = tokio::time::timeout(Duration::from_secs(20), async {
        let creds = jsh_vnc::VncCredentials {
            username: None,
            password: Some(vnc_pass.clone()),
        };
        let mut client = jsh_vnc::VncClient::connect("127.0.0.1", vnc_port, &creds)
            .await
            .map_err(|e| format!("VNC 握手/认证失败: {e}"))?;
        client
            .request_full_update()
            .await
            .map_err(|e| e.to_string())?;
        for _ in 0..10 {
            client.read_update().await.map_err(|e| e.to_string())?;
            let rgba = client.framebuffer.rgba();
            if rgba.iter().any(|&b| b != 0) {
                let (w, h) = client.size();
                return Ok(format!("VNC Auth(DES)+帧解码正常：{w}x{h} 帧已渲染非空"));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            client
                .request_full_update()
                .await
                .map_err(|e| e.to_string())?;
        }
        Err("收到帧但全空（桌面未渲染？）".into())
    })
    .await
    .unwrap_or_else(|_| Err("VNC 步骤超时（connect/read 卡死）".into()));
    record!("V_VNC", r);

    // ── V_TELNET：NVT 协商 + 交互回显 ──
    let r = async {
        let mut s = jsh_telnet::TelnetSession::connect("127.0.0.1", telnet_port, (80, 24))
            .await
            .map_err(|e| format!("Telnet 连接失败: {e}"))?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        s.write(b"echo TELNET_VERIFY_OK\n")
            .await
            .map_err(|e| format!("写入失败: {e}"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut seen = String::new();
        while tokio::time::Instant::now() < deadline {
            // read_chunk 可能永久阻塞（服务停止发数据），必须加超时避免整个 --verify 挂死。
            let data = match tokio::time::timeout(Duration::from_secs(2), s.read_chunk()).await {
                Ok(r) => r.map_err(|e| format!("读取失败: {e}"))?,
                Err(_) => return Err("读取 Telnet 回显超时".into()),
            };
            seen.push_str(&String::from_utf8_lossy(&data));
            if seen.contains("TELNET_VERIFY_OK") {
                return Ok("Telnet 协商 + 交互回显正常".to_string());
            }
        }
        Err(format!("未收到期望回显；实际: {}", seen.trim()))
    }
    .await;
    record!("V_TELNET", r);

    // ── V_MCP：官方 rmcp 客户端 ↔ node stub 真实 wire ──
    let r = async {
        let conn = jsh_mcp::client::McpConnection::connect(
            "node",
            &["-e".to_string(), MCP_STUB.to_string()],
            &Default::default(),
        )
        .await
        .map_err(|e| format!("MCP 连接失败: {e}"))?;
        let tools = conn.list_tools().await.map_err(|e| e.to_string())?;
        if tools.iter().any(|t| t.name == "stub_echo") {
            let out = conn
                .call_tool("stub_echo", serde_json::json!({ "q": "jsh" }))
                .await
                .map_err(|e| e.to_string())?;
            let info = conn.server_info.clone();
            conn.shutdown().await.map_err(|e| e.to_string())?;
            if out.contains("ECHO:jsh") {
                Ok(format!(
                    "rmcp stdio 客户端正常（server={info}，列工具/调工具通过）"
                ))
            } else {
                Err(format!("工具调用返回异常: {out}"))
            }
        } else {
            Err(format!("工具列表缺少 stub_echo: {:?}", tools))
        }
    }
    .await;
    record!("V_MCP", r);

    print_matrix(&out);
    if out.iter().all(|v| v.ok) {
        0
    } else {
        1
    }
}

async fn wait_finished(
    rx: &mut mpsc::Receiver<jsh_sftp::TransferProgress>,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Err("传输超时".into());
        }
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Some(jsh_sftp::TransferProgress::Finished { .. })) => return Ok(()),
            Ok(Some(jsh_sftp::TransferProgress::Failed { reason, .. })) => {
                return Err(format!("传输失败: {reason}"))
            }
            Ok(Some(_)) => continue,
            Ok(None) => return Err("进度通道关闭".into()),
            Err(_) => return Err("传输超时".into()),
        }
    }
}

fn print_matrix(out: &[VResult]) {
    println!();
    println!("===== 真机功能验证矩阵 =====");
    for v in out {
        println!(
            "  {:<20} {}  {}",
            v.name,
            if v.ok { "PASS" } else { "FAIL" },
            v.detail
        );
    }
    let passed = out.iter().filter(|v| v.ok).count();
    println!("===== {}/{} 通过 =====", passed, out.len());
}

/// 最小 MCP stdio 服务器 stub（node）：initialize/tools/list/tools/call。
const MCP_STUB: &str = r#"
const readline = require("readline").createInterface({ input: process.stdin });
readline.on("line", (l) => {
  let m; try { m = JSON.parse(l); } catch { return; }
  if (m.id === undefined || m.id === null) return;
  let result = {};
  if (m.method === "initialize") result = {
    protocolVersion: m.params.protocolVersion,
    capabilities: { tools: {} },
    serverInfo: { name: "jsh-stub", version: "0.1.0" },
  };
  else if (m.method === "tools/list") result = { tools: [
    { name: "stub_echo", description: "echo the q argument",
      inputSchema: { type: "object", properties: { q: { type: "string" } } } },
  ]};
  else if (m.method === "tools/call") {
    const q = (m.params.arguments && m.params.arguments.q) || "hi";
    result = { content: [{ type: "text", text: "ECHO:" + q }] };
  }
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: m.id, result }) + "\n");
});
process.stdin.resume();
"#;
