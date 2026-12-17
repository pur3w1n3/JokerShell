//! 假 FTP 服务器 wire 证据：数据连接超时/限长中止后必须同步最终回复，
//! 后续控制命令（如 PWD）不能读到迟到的 226 而错位。

use std::io;
use std::sync::{Arc, Mutex};

use jsh_ftp::{FtpConfig, FtpSession};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Copy)]
enum RetrMode {
    /// 接受数据连接后不发送任何数据，等客户端关闭数据连接再回 226（触发读超时）。
    Stall,
    /// 发送 2000 字节后正常关闭数据连接并回 226（用于限长中止测试）。
    Large,
}

#[derive(Clone)]
struct State {
    mode: RetrMode,
    commands: Arc<Mutex<Vec<String>>>,
}

async fn reply<W: AsyncWrite + Unpin>(w: &mut W, text: &str) -> io::Result<()> {
    w.write_all(format!("{text}\r\n").as_bytes()).await
}

async fn serve_one(stream: TcpStream, state: State) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut listener: Option<TcpListener> = None;
    reply(&mut write, "220 abort test ftp ready").await?;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let cmd_line = line.trim_end_matches(['\r', '\n']);
        state.commands.lock().unwrap().push(cmd_line.to_string());
        let (cmd, _arg) = cmd_line.split_once(' ').unwrap_or((cmd_line, ""));
        match cmd.to_ascii_uppercase().as_str() {
            "USER" => reply(&mut write, "331 Password required").await?,
            "PASS" => reply(&mut write, "230 Logged in").await?,
            "FEAT" => {
                write
                    .write_all(b"211-Features\r\n EPSV\r\n211 END\r\n")
                    .await?
            }
            "OPTS" => reply(&mut write, "200 OPTS OK").await?,
            "TYPE" => reply(&mut write, "200 Type set to I").await?,
            "EPSV" => {
                let l = TcpListener::bind("127.0.0.1:0").await?;
                let port = l.local_addr()?.port();
                listener = Some(l);
                reply(
                    &mut write,
                    &format!("229 Entering Extended Passive Mode (|||{port}|)"),
                )
                .await?;
            }
            "PWD" => reply(&mut write, "257 \"/\" is current directory").await?,
            "RETR" => {
                let l = listener
                    .take()
                    .expect("RETR 前客户端应先发起 EPSV 建好监听");
                let (mut data, _) = l.accept().await?;
                reply(&mut write, "150 Opening data connection").await?;
                match state.mode {
                    RetrMode::Stall => {
                        // 等客户端超时/中止并关闭数据连接后再发送最终回复。
                        let mut buf = [0u8; 16];
                        loop {
                            match data.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                        drop(data);
                        reply(&mut write, "226 Transfer complete").await?;
                    }
                    RetrMode::Large => {
                        data.write_all(&vec![b'A'; 2000]).await?;
                        data.shutdown().await?;
                        drop(data);
                        reply(&mut write, "226 Transfer complete").await?;
                    }
                }
            }
            "QUIT" => {
                reply(&mut write, "221 Bye").await?;
                break;
            }
            _ => reply(&mut write, &format!("500 Unknown command: {cmd}")).await?,
        }
    }
    Ok(())
}

async fn start_server(mode: RetrMode) -> (u16, State, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = State {
        mode,
        commands: Arc::new(Mutex::new(Vec::new())),
    };
    let st = state.clone();
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = st.clone();
            tokio::spawn(async move {
                let _ = serve_one(stream, st).await;
            });
        }
    });
    (port, state, handle)
}

fn config(port: u16, timeout_secs: u64) -> FtpConfig {
    let mut cfg = FtpConfig::new("127.0.0.1", port, "test", "secret");
    cfg.timeout_secs = timeout_secs;
    cfg
}

#[tokio::test]
async fn retr_timeout_syncs_final_reply_and_keeps_session_aligned() {
    let (port, state, server) = start_server(RetrMode::Stall).await;
    let mut session = FtpSession::open(config(port, 1)).await.expect("登录应成功");

    let err = session.read_file("/stall.bin").await.unwrap_err();
    assert!(err.to_string().contains("超时"), "应返回超时错误: {err}");

    // 旧实现超时后不读掉 226，下一条 PWD 会把 226 当作自己的回复而失败/错位。
    let cwd = session
        .pwd()
        .await
        .expect("数据连接超时后必须同步最终回复，后续命令不能错位");
    assert_eq!(cwd, "/");
    let commands = state.commands.lock().unwrap().clone();
    let retr_pos = commands.iter().position(|c| c.starts_with("RETR")).unwrap();
    assert!(
        commands[retr_pos + 1..].iter().any(|c| c == "PWD"),
        "PWD 应在 RETR 之后发送: {commands:?}"
    );
    let _ = session.close().await;
    server.abort();
}

#[tokio::test]
async fn capped_retr_aborts_streaming_and_syncs_final_reply() {
    let (port, _state, server) = start_server(RetrMode::Large).await;
    let mut session = FtpSession::open(config(port, 5)).await.expect("登录应成功");

    // 上限内正常读取。
    let ok = session.read_file_capped("/seed.bin", 4096).await.unwrap();
    assert_eq!(ok.len(), 2000);

    // 超限：在接收循环中立即中止并同步 226，不把 2000 字节全量当作成功结果返回。
    let err = session
        .read_file_capped("/seed.bin", 100)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("过大") || err.to_string().contains("上限"),
        "超限应返回明确错误: {err}"
    );

    let cwd = session
        .pwd()
        .await
        .expect("限长中止后必须同步最终回复，后续命令不能错位");
    assert_eq!(cwd, "/");
    let _ = session.close().await;
    server.abort();
}
