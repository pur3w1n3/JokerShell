//! 真 wire I/O 证据：本地假 FTP 服务器 ↔ FtpSession 完成握手、被动数据连接、
//! 列表/上传/下载往返，并验证登录失败与 PASV 回退路径。

use std::io;
use std::sync::{Arc, Mutex};

use jsh_core::DomainError;
use jsh_ftp::{FtpConfig, FtpSession};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

#[derive(Clone)]
struct State {
    /// 记录收到的命令，便于断言客户端确实发了对应报文。
    commands: Arc<Mutex<Vec<String>>>,
    /// 上传内容回传，供测试断言。
    uploads: mpsc::UnboundedSender<Vec<u8>>,
    /// PASS 返回 530。
    reject_login: bool,
    /// EPSV 返回 500，迫使客户端回退 PASV。
    force_pasv: bool,
    /// FEAT 是否广告 MLSD。
    feat_mlsd: bool,
    /// LIST 数据是否使用 DOS/Windows（IIS）风格，验证解析回退。
    dos_list: bool,
    /// 即使 FEAT 广告 MLSD，MLSD 命令也返回 502，验证回退 LIST。
    reject_mlsd: bool,
}

async fn reply<W: AsyncWrite + Unpin>(w: &mut W, text: &str) -> io::Result<()> {
    w.write_all(format!("{text}\r\n").as_bytes()).await
}

async fn accept_data(listener: &mut Option<TcpListener>) -> io::Result<TcpStream> {
    listener
        .take()
        .expect("客户端应先发送 PASV/EPSV")
        .accept()
        .await
        .map(|(s, _)| s)
}

async fn serve_one(stream: TcpStream, state: State) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut data_listener: Option<TcpListener> = None;

    reply(&mut write, "220 test ftp server ready").await?;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let cmd_line = line.trim_end_matches(['\r', '\n']);
        state.commands.lock().unwrap().push(cmd_line.to_string());
        let (cmd, arg) = cmd_line.split_once(' ').unwrap_or((cmd_line, ""));
        let cmd = cmd.to_ascii_uppercase();

        match cmd.as_str() {
            "USER" => reply(&mut write, "331 Password required").await?,
            "PASS" if state.reject_login => reply(&mut write, "530 Login incorrect").await?,
            "PASS" => reply(&mut write, "230 Logged in").await?,
            "FEAT" => {
                let mut feat = String::from("211-Features\r\n UTF8\r\n");
                if state.feat_mlsd {
                    feat.push_str(" MLSD\r\n");
                }
                feat.push_str("211 END\r\n");
                write.write_all(feat.as_bytes()).await?
            }
            "OPTS" => reply(&mut write, "200 OPTS OK").await?,
            "TYPE" => reply(&mut write, "200 Type set to I").await?,
            "PWD" => reply(&mut write, "257 \"/\" is current directory").await?,
            "CWD" => reply(&mut write, "250 Directory changed").await?,
            "EPSV" if state.force_pasv => reply(&mut write, "500 EPSV not supported").await?,
            "EPSV" => {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let port = listener.local_addr()?.port();
                data_listener = Some(listener);
                reply(
                    &mut write,
                    &format!("229 Entering Extended Passive Mode (|||{port}|)"),
                )
                .await?;
            }
            "PASV" => {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let port = listener.local_addr()?.port();
                data_listener = Some(listener);
                reply(
                    &mut write,
                    &format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})",
                        port / 256,
                        port % 256
                    ),
                )
                .await?;
            }
            "LIST" => {
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                if state.dos_list {
                    data.write_all(
                        b"10-20-23  03:15PM       <DIR>          folder\r\n\
                          10-20-23  03:15PM                12345 file.txt\r\n",
                    )
                    .await?;
                } else {
                    data.write_all(
                        b"-rw-r--r-- 1 root root 1234 Jan 01 12:34 hello.txt\r\n\
                          drwxr-xr-x 2 root root 4096 Jan 01 12:35 docs\r\n",
                    )
                    .await?;
                }
                data.shutdown().await?;
                reply(&mut write, "226 Transfer complete").await?;
            }
            "MLSD" if state.reject_mlsd => reply(&mut write, "502 MLSD not supported").await?,
            "MLSD" => {
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                data.write_all(
                    b"type=file;size=123;modify=20231020131500; name.txt\r\n\
                      type=dir; docs\r\n",
                )
                .await?;
                data.shutdown().await?;
                reply(&mut write, "226 Transfer complete").await?;
            }
            "RETR" => {
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                data.write_all(b"hello world").await?;
                data.shutdown().await?;
                reply(&mut write, "226 Transfer complete").await?;
            }
            "STOR" => {
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let mut uploaded = Vec::new();
                data.read_to_end(&mut uploaded).await?;
                let _ = state.uploads.send(uploaded);
                reply(&mut write, "226 Transfer complete").await?;
            }
            "DELE" => reply(&mut write, "250 File removed").await?,
            "MKD" => reply(&mut write, "257 Directory created").await?,
            "RNFR" => reply(&mut write, "350 Ready for RNTO").await?,
            "RNTO" => reply(&mut write, "250 Renamed").await?,
            "QUIT" => {
                reply(&mut write, "221 Bye").await?;
                break;
            }
            _ => reply(&mut write, &format!("500 Unknown command: {cmd}")).await?,
        }
        let _ = arg; // 当前假服务器不校验参数内容。
    }
    Ok(())
}

async fn start_server(
    reject_login: bool,
    force_pasv: bool,
    feat_mlsd: bool,
    dos_list: bool,
    reject_mlsd: bool,
) -> (
    u16,
    State,
    mpsc::UnboundedReceiver<Vec<u8>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (uploads, rx) = mpsc::unbounded_channel();
    let state = State {
        commands: Arc::new(Mutex::new(Vec::new())),
        uploads,
        reject_login,
        force_pasv,
        feat_mlsd,
        dos_list,
        reject_mlsd,
    };
    let server_state = state.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = server_state.clone();
            tokio::spawn(async move {
                let _ = serve_one(stream, st).await;
            });
        }
    });
    (port, state, rx, server)
}

#[tokio::test]
async fn ftp_plain_handshake_list_retr_stor_and_mutations() {
    let (port, state, mut uploads, server) = start_server(false, false, false, false, false).await;

    let mut config = FtpConfig::new("127.0.0.1", port, "test", "secret");
    config.initial_dir = Some("/pub".into());
    let mut session = FtpSession::open(config).await.expect("握手与登录应成功");

    assert_eq!(session.pwd().await.unwrap(), "/");

    let entries = session.list_dir(Some("/docs")).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "hello.txt");
    assert_eq!(entries[0].size, Some(1234));
    assert_eq!(entries[1].kind, jsh_ftp::FtpEntryType::Dir);

    let content = session.read_file("/hello.txt").await.unwrap();
    assert_eq!(content, b"hello world");

    session.write_file("/upload.txt", b"payload").await.unwrap();
    let uploaded = uploads.recv().await.expect("服务器应收到上传数据");
    assert_eq!(uploaded, b"payload");

    session.remove("/old.txt").await.unwrap();
    session.mkdir("/newdir").await.unwrap();
    session.rename("/a.txt", "/b.txt").await.unwrap();
    session.close().await.unwrap();

    let commands = state.commands.lock().unwrap().clone();
    for expected in [
        "USER test",
        "PASS secret",
        "TYPE I",
        "CWD /pub",
        "PWD",
        "EPSV",
        "LIST /docs",
        "RETR /hello.txt",
        "STOR /upload.txt",
        "DELE /old.txt",
        "MKD /newdir",
        "RNFR /a.txt",
        "RNTO /b.txt",
        "QUIT",
    ] {
        assert!(
            commands.iter().any(|c| c == expected),
            "应收到命令 {expected}, 实际: {commands:?}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn ftp_login_rejection_maps_to_auth_error() {
    let (port, _state, _uploads, server) = start_server(true, false, false, false, false).await;
    let err = match FtpSession::open(FtpConfig::new("127.0.0.1", port, "test", "wrong")).await {
        Ok(_) => panic!("错误密码应登录失败"),
        Err(e) => e,
    };
    assert!(
        matches!(err, DomainError::AuthError { .. }),
        "应映射为认证错误, 实际: {err:?}"
    );
    server.abort();
}

#[tokio::test]
async fn ftp_falls_back_to_pasv_when_epsv_rejected() {
    let (port, state, _uploads, server) = start_server(false, true, false, false, false).await;
    let mut session = FtpSession::open(FtpConfig::new("127.0.0.1", port, "test", "secret"))
        .await
        .expect("握手与登录应成功");
    let content = session.read_file("/hello.txt").await.unwrap();
    assert_eq!(content, b"hello world");

    let commands = state.commands.lock().unwrap().clone();
    assert!(commands.iter().any(|c| c == "EPSV"));
    assert!(commands.iter().any(|c| c == "PASV"));
    session.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn ftp_uses_mlsd_when_feat_advertises_it() {
    let (port, state, _uploads, server) = start_server(false, false, true, false, false).await;
    let mut session = FtpSession::open(FtpConfig::new("127.0.0.1", port, "test", "secret"))
        .await
        .expect("握手与登录应成功");

    let entries = session.list_dir(Some("/docs")).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "name.txt");
    assert_eq!(entries[0].kind, jsh_ftp::FtpEntryType::File);
    assert_eq!(entries[0].size, Some(123));
    assert_eq!(entries[1].name, "docs");
    assert_eq!(entries[1].kind, jsh_ftp::FtpEntryType::Dir);

    let commands = state.commands.lock().unwrap().clone();
    assert!(
        commands.iter().any(|c| c == "MLSD /docs"),
        "应优先发送 MLSD, 实际: {commands:?}"
    );
    assert!(
        !commands.iter().any(|c| c.starts_with("LIST")),
        "支持 MLSD 时不应再发 LIST, 实际: {commands:?}"
    );
    session.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn ftp_falls_back_to_list_with_dos_entries() {
    let (port, state, _uploads, server) = start_server(false, false, false, true, false).await;
    let mut session = FtpSession::open(FtpConfig::new("127.0.0.1", port, "test", "secret"))
        .await
        .expect("握手与登录应成功");

    let entries = session.list_dir(None).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "folder");
    assert_eq!(entries[0].kind, jsh_ftp::FtpEntryType::Dir);
    assert_eq!(entries[1].name, "file.txt");
    assert_eq!(entries[1].kind, jsh_ftp::FtpEntryType::File);
    assert_eq!(entries[1].size, Some(12345));

    let commands = state.commands.lock().unwrap().clone();
    assert!(commands.iter().any(|c| c == "LIST"));
    session.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn ftp_falls_back_to_list_when_mlsd_command_rejected() {
    let (port, state, _uploads, server) = start_server(false, false, true, true, true).await;
    let mut session = FtpSession::open(FtpConfig::new("127.0.0.1", port, "test", "secret"))
        .await
        .expect("握手与登录应成功");

    let entries = session.list_dir(None).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "folder"); // DOS LIST 格式被正确解析

    let commands = state.commands.lock().unwrap().clone();
    assert!(commands.iter().any(|c| c == "MLSD"));
    assert!(commands.iter().any(|c| c == "LIST"));
    session.close().await.unwrap();
    server.abort();
}
