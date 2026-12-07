//! 真 wire I/O 证据：本地假 SSH 服务器 ↔ SshSession 完成连接、密码认证、
//! 打开 session channel、请求 PTY/shell，并验证双向数据流（客户端写 → 服务器回显）。
//!
//! 关键点：服务器必须在 shell_request 中调用 session.channel_success(channel)，
//! 否则客户端 `request_shell(true)`（want_reply=true）会一直等待回复而挂起。

use std::sync::Arc;

use jsh_core::{ConnectionProfile, Credential, CredentialRef, Protocol, Secret};
use jsh_ssh::SshSession;
use russh::keys::PrivateKey;
use russh::server::{Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// 固定 Ed25519 测试私钥（仅用于测试，绝不用于生产）。
const TEST_HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACDtArtxhDxb56ckTtUEPuAQeJKE8s1RnbmUdJfWZzzIxAAAAIhkeZoPZHma
DwAAAAtzc2gtZWQyNTUxOQAAACDtArtxhDxb56ckTtUEPuAQeJKE8s1RnbmUdJfWZzzIxA
AAAEC7kGSOHWA28vAs4Cqvdw9iB1aVvsWKy2ZFywIQ1lckl+0Cu3GEPFvnpyRO1QQ+4BB4
koTyzVGduZR0l9ZnPMjEAAAABHRlc3QB
-----END OPENSSH PRIVATE KEY-----";

#[derive(Clone)]
struct TestServer {
    /// 客户端写入的数据通过此通道回传，供测试断言。
    echo_tx: Arc<mpsc::UnboundedSender<Vec<u8>>>,
}

impl russh::server::Server for TestServer {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        self.clone()
    }
}

impl russh::server::Handler for TestServer {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == "test" && password == "secret" {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            })
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.echo_tx.send(data.to_vec());
        // 回显：加个标记，便于客户端确认链路。
        let mut reply = b"ECHO:".to_vec();
        reply.extend_from_slice(data);
        session.data(channel, bytes::Bytes::from(reply))?;
        Ok(())
    }
}

#[tokio::test]
async fn ssh_connect_auth_pty_and_data_roundtrip() {
    // 启动假服务器。
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (echo_tx, mut echo_rx) = mpsc::unbounded_channel();

    let host_key = PrivateKey::from_openssh(TEST_HOST_KEY).expect("测试主机密钥应可解析");
    let config = Arc::new(russh::server::Config {
        keys: vec![host_key],
        auth_rejection_time: std::time::Duration::from_millis(0),
        ..Default::default()
    });

    let server = tokio::spawn(async move {
        let mut handler = TestServer {
            echo_tx: Arc::new(echo_tx),
        };
        handler.run_on_socket(config, &listener).await.unwrap();
    });

    // 构造客户端 profile 与凭证（密码认证）。
    let mut profile = ConnectionProfile::new("wire-test", Protocol::Ssh, "127.0.0.1", port);
    profile.credential_ref = CredentialRef::new("wire-test");
    let cred = Credential {
        username: "test".into(),
        secret: Secret::Password("secret".into()),
    };

    let mut session = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        SshSession::connect(&profile, &cred, 80, 24),
    )
    .await
    .expect("connect 超时")
    .expect("SSH 连接应成功");
    let _ = session.channel_id(); // channel 已成功建立
    eprintln!("[wire] 连接建立成功");

    // 客户端写入 → 服务器回显 → 客户端 pump 收到数据。
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.write(b"hello-ssh"),
    )
    .await
    .expect("write 超时")
    .unwrap();
    let writer = session.writer();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        writer.write(b"via-writer"),
    )
    .await
    .expect("writer 超时")
    .unwrap();
    eprintln!("[wire] 两次写入完成");

    // 服务器确认收到两次写入。
    let mut got = Vec::new();
    let start = std::time::Instant::now();
    while got.len() < 2 && start.elapsed() < std::time::Duration::from_secs(3) {
        if let Ok(d) = echo_rx.try_recv() {
            got.push(d);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(got.len(), 2, "服务器应收到两次写入");
    assert!(got.iter().any(|d| d.as_slice() == b"hello-ssh"));
    assert!(got.iter().any(|d| d.as_slice() == b"via-writer"));

    // pump 应能读到回显数据（含 ECHO 标记）。
    let mut events = session.take_event_stream();
    let start = std::time::Instant::now();
    let mut saw_echo = false;
    while start.elapsed() < std::time::Duration::from_secs(3) {
        let alive = tokio::time::timeout(std::time::Duration::from_secs(2), session.pump())
            .await
            .unwrap_or(Ok(false))
            .unwrap_or(false);
        if !alive {
            eprintln!("[wire] pump 结束/超时");
            break;
        }
        if let Ok(jsh_ssh::SshEvent::Data(bytes)) = events.try_recv() {
            eprintln!("[wire] 收到数据 {} 字节", bytes.len());
            if bytes.windows(5).any(|w| w == b"ECHO:") {
                saw_echo = true;
                break;
            }
        }
    }
    eprintln!("[wire] saw_echo={saw_echo}");
    assert!(saw_echo, "客户端应收到服务器回显数据");

    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), session.close()).await;
    server.abort();
}
