//! 二轮审计回归：续传完整性（mtime 验证）、控制流错误后失效、
//! 可配置限长与 MLSD 错误处理、NoData RETR 本地落盘语义。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsh_ftp::{FtpConfig, FtpSession, UploadResumeMode};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Default)]
struct StoredFile {
    data: Vec<u8>,
    /// 远端 mtime（UNIX 秒）；None 表示服务器不知道。
    mtime: Option<u64>,
}

#[derive(Clone, Default)]
struct State {
    files: Arc<Mutex<HashMap<String, StoredFile>>>,
    commands: Arc<Mutex<Vec<String>>>,
    mdtm: bool,
    mlsd: bool,
    mlsd_rejected: bool,
    /// MLSD 返回的数据量（字节），用于触发列表限长。
    oversized_mlsd: Option<usize>,
    rest: bool,
    appe: bool,
    nodata_retr: bool,
    huge_pwd_reply: bool,
    stall_pwd: bool,
    store_updates_mtime: bool,
}

impl State {
    fn new() -> Self {
        Self {
            rest: true,
            appe: true,
            store_updates_mtime: true,
            ..Self::default()
        }
    }

    fn add_file(&self, path: &str, data: &[u8], mtime: Option<u64>) {
        self.files.lock().unwrap().insert(
            path.to_string(),
            StoredFile {
                data: data.to_vec(),
                mtime,
            },
        );
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn format_mdtm(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}{:02}{:02}{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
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
    let mut pending_rest: Option<u64> = None;

    reply(&mut write, "220 audit test ftp ready").await?;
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
            "PASS" => reply(&mut write, "230 Logged in").await?,
            "FEAT" => {
                let mut feat = String::from("211-Features\r\n UTF8\r\n");
                if state.mlsd {
                    feat.push_str(" MLSD\r\n");
                }
                if state.rest {
                    feat.push_str(" REST STREAM\r\n");
                }
                feat.push_str("211 END\r\n");
                write.write_all(feat.as_bytes()).await?;
            }
            "OPTS" => reply(&mut write, "200 OPTS OK").await?,
            "TYPE" => reply(&mut write, "200 Type set to I").await?,
            "PWD" => {
                if state.huge_pwd_reply {
                    let huge = "A".repeat(1_100_000);
                    let _ = write.write_all(huge.as_bytes()).await;
                    let _ = write.write_all(b"\r\n").await;
                } else if state.stall_pwd {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    let _ = reply(&mut write, "257 \"/\" is current directory").await;
                } else {
                    reply(&mut write, "257 \"/\" is current directory").await?;
                }
            }
            "SIZE" => {
                let size = state
                    .files
                    .lock()
                    .unwrap()
                    .get(arg.trim_end_matches('/'))
                    .map(|f| f.data.len());
                match size {
                    Some(n) => reply(&mut write, &format!("213 {n}")).await?,
                    None => reply(&mut write, "550 No such file").await?,
                }
            }
            "MDTM" => {
                if !state.mdtm {
                    reply(&mut write, "502 MDTM not supported").await?;
                } else {
                    let mtime = state
                        .files
                        .lock()
                        .unwrap()
                        .get(arg.trim_end_matches('/'))
                        .and_then(|f| f.mtime);
                    match mtime {
                        Some(secs) => {
                            reply(&mut write, &format!("213 {}", format_mdtm(secs))).await?
                        }
                        None => reply(&mut write, "550 No mtime").await?,
                    }
                }
            }
            "EPSV" => {
                let l = TcpListener::bind("127.0.0.1:0").await?;
                let port = l.local_addr()?.port();
                data_listener = Some(l);
                reply(
                    &mut write,
                    &format!("229 Entering Extended Passive Mode (|||{port}|)"),
                )
                .await?;
            }
            "PASV" => {
                let l = TcpListener::bind("127.0.0.1:0").await?;
                let port = l.local_addr()?.port();
                data_listener = Some(l);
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
            "REST" => {
                if state.rest {
                    pending_rest = arg.trim().parse::<u64>().ok();
                    reply(&mut write, "350 Restarting at offset").await?;
                } else {
                    reply(&mut write, "502 REST not supported").await?;
                }
            }
            "MLSD" => {
                if state.mlsd_rejected {
                    data_listener.take();
                    reply(&mut write, "502 MLSD not supported").await?;
                    continue;
                }
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let payload = if let Some(n) = state.oversized_mlsd {
                    vec![b'x'; n]
                } else {
                    b"type=file;size=5;modify=20200101000000; a.bin\r\n".to_vec()
                };
                let _ = data.write_all(&payload).await;
                let _ = data.shutdown().await;
                let _ = reply(&mut write, "226 Transfer complete").await;
            }
            "LIST" => {
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let _ = data
                    .write_all(b"-rw-r--r-- 1 root root 5 Jan 01 00:00 a.bin\r\n")
                    .await;
                let _ = data.shutdown().await;
                let _ = reply(&mut write, "226 Transfer complete").await;
            }
            "RETR" => {
                if state.nodata_retr {
                    data_listener.take();
                    let _ = reply(&mut write, "226 Transfer complete").await;
                    continue;
                }
                let content = state
                    .files
                    .lock()
                    .unwrap()
                    .get(arg.trim_end_matches('/'))
                    .map(|f| f.data.clone());
                let Some(content) = content else {
                    data_listener.take();
                    reply(&mut write, "550 No such file").await?;
                    continue;
                };
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let offset = pending_rest.take().unwrap_or(0) as usize;
                let slice = content.get(offset..).unwrap_or(&[]);
                let _ = data.write_all(slice).await;
                let _ = data.shutdown().await;
                let _ = reply(&mut write, "226 Transfer complete").await;
            }
            "STOR" => {
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let mut uploaded = Vec::new();
                data.read_to_end(&mut uploaded).await?;
                {
                    let mut files = state.files.lock().unwrap();
                    if let Some(offset) = pending_rest.take() {
                        let entry = files.entry(arg.to_string()).or_default();
                        let offset = offset as usize;
                        if offset <= entry.data.len() {
                            entry.data.truncate(offset);
                        } else {
                            entry.data.resize(offset, 0);
                        }
                        entry.data.extend_from_slice(&uploaded);
                    } else {
                        let mtime = if state.store_updates_mtime {
                            Some(now_secs())
                        } else {
                            files.get(arg).and_then(|f| f.mtime)
                        };
                        files.insert(                            arg.to_string(),
                            StoredFile {
                                data: uploaded,
                                mtime,
                            },
                        );
                    }
                    if state.store_updates_mtime {
                        files.get_mut(arg).unwrap().mtime = Some(now_secs());
                    }
                }
                let _ = reply(&mut write, "226 Transfer complete").await;
            }
            "APPE" => {
                if !state.appe {
                    data_listener.take();
                    reply(&mut write, "502 APPE not supported").await?;
                    continue;
                }
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let mut uploaded = Vec::new();
                data.read_to_end(&mut uploaded).await?;
                {
                    let mut files = state.files.lock().unwrap();
                    let entry = files.entry(arg.to_string()).or_default();
                    entry.data.extend_from_slice(&uploaded);
                    if state.store_updates_mtime {
                        entry.mtime = Some(now_secs());
                    }
                }
                let _ = reply(&mut write, "226 Transfer complete").await;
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

struct Server {
    port: u16,
    state: State,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_server(state: State) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let st = state.clone();
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let s = st.clone();
            tokio::spawn(async move {
                let _ = serve_one(stream, s).await;
            });
        }
    });
    Server {
        port,
        state,
        handle,
    }
}

async fn connect(port: u16) -> FtpSession {
    FtpSession::open(FtpConfig::new("127.0.0.1", port, "test", "secret"))
        .await
        .expect("握手与登录应成功")
}

async fn connect_with(cfg: FtpConfig) -> FtpSession {
    FtpSession::open(cfg)
        .await
        .expect("握手与登录应成功")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "jsh-ftp-audit-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file_mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn same_size_upload_is_rewritten_when_mtime_differs_or_unavailable() {
    let dir = TempDir::new("upload-same-size");
    let local = dir.path().join("same.bin");
    std::fs::write(&local, b"NEW!").unwrap();
    let local_secs = file_mtime_secs(&local);

    // 远端同长度但 mtime 很旧：必须全量覆盖而不是 AlreadyComplete。
    let mut state = State::new();
    state.mdtm = true;
    state.add_file("/same.bin", b"OLD!", Some(946684800));
    let server = start_server(state.clone()).await;
    let mut session = connect(server.port).await;
    let out = session
        .upload_file_streaming(&local, "/same.bin", true, &mut |_, _| {})
        .await
        .unwrap();
    assert_eq!(out.mode, UploadResumeMode::Full);
    assert_eq!(out.bytes, 4);
    assert_eq!(
        server.state.files.lock().unwrap()["/same.bin"].data,
        b"NEW!"
    );

    // 服务器在 STOR 后记录 mtime = 本地写入时间：再次续传应跳过。
    let out = session
        .upload_file_streaming(&local, "/same.bin", true, &mut |_, _| {})
        .await
        .unwrap();
    assert_eq!(out.mode, UploadResumeMode::AlreadyComplete);
    assert_eq!(out.bytes, 0);
    assert!(server.state.files.lock().unwrap()["/same.bin"].mtime.is_some());
    let _ = local_secs;

    // 服务器不支持 MDTM：即使长度相同也无法验证，必须全量重传。
    let mut state = State::new();
    state.mdtm = false;
    state.add_file("/same.bin", b"OLD!", Some(946684800));
    let server = start_server(state).await;
    let mut session = connect(server.port).await;
    let out = session
        .upload_file_streaming(&local, "/same.bin", true, &mut |_, _| {})
        .await
        .unwrap();
    assert_eq!(out.mode, UploadResumeMode::Full);
    assert_eq!(out.bytes, 4);
    assert_eq!(
        server.state.files.lock().unwrap()["/same.bin"].data,
        b"NEW!"
    );
}

#[tokio::test]
async fn same_size_download_is_refetched_when_mtime_differs_or_unavailable() {
    let dir = TempDir::new("download-same-size");
    let local = dir.path().join("copy.bin");
    std::fs::write(&local, b"STALE").unwrap();
    let local_secs = file_mtime_secs(&local);

    // 远端同长度、mtime 比本地更新（远端刚被改动）：必须全量重下覆盖旧本地文件。
    let mut state = State::new();
    state.mdtm = true;
    state.add_file("/remote.bin", b"FRESH", Some(local_secs.saturating_add(3600)));
    let server = start_server(state).await;
    let mut session = connect(server.port).await;
    let out = session
        .download_file_streaming("/remote.bin", &local, true, &mut |_, _| {})
        .await
        .unwrap();
    assert_eq!(out.resumed_from, 0);
    assert_eq!(out.bytes, 5);
    assert_eq!(std::fs::read(&local).unwrap(), b"FRESH");

    // 本地 mtime 不早于远端（下载完成后本地更新）：跳过下载。
    let mut state = State::new();
    state.mdtm = true;
    state.add_file(
        "/remote.bin",
        b"FRESH",
        Some(file_mtime_secs(&local).saturating_sub(1)),
    );
    let server = start_server(state).await;
    let mut session = connect(server.port).await;
    let out = session
        .download_file_streaming("/remote.bin", &local, true, &mut |_, _| {})
        .await
        .unwrap();
    assert_eq!(out.resumed_from, 5);
    assert_eq!(out.bytes, 0);
    assert_eq!(std::fs::read(&local).unwrap(), b"FRESH");

    // 服务器不支持 MDTM：无法验证，必须全量重下覆盖旧内容。
    std::fs::write(&local, b"STALE").unwrap();
    let mut state = State::new();
    state.mdtm = false;
    state.add_file("/remote.bin", b"FRESH", Some(local_secs));
    let server = start_server(state).await;
    let mut session = connect(server.port).await;
    let out = session
        .download_file_streaming("/remote.bin", &local, true, &mut |_, _| {})
        .await
        .unwrap();
    assert_eq!(out.bytes, 5);
    assert_eq!(std::fs::read(&local).unwrap(), b"FRESH");
}

#[tokio::test]
async fn in_memory_write_resume_never_skips_same_size_data() {
    let mut state = State::new();
    state.mdtm = true;
    state.add_file("/mem.bin", b"OLD!", Some(now_secs()));
    let server = start_server(state).await;
    let mut session = connect(server.port).await;
    let out = session
        .write_file_resume("/mem.bin", b"NEW!", &mut |_, _| {})
        .await
        .unwrap();
    assert_eq!(out.mode, UploadResumeMode::Full);
    assert_eq!(out.bytes, 4);
    assert_eq!(
        server.state.files.lock().unwrap()["/mem.bin"].data,
        b"NEW!"
    );
}

#[tokio::test]
async fn oversized_mlsd_listing_returns_actionable_error_without_list_fallback() {
    let mut state = State::new();
    state.mlsd = true;
    state.oversized_mlsd = Some(4096);
    let server = start_server(state.clone()).await;
    let mut cfg = FtpConfig::new("127.0.0.1", server.port, "test", "secret");
    cfg.max_listing_bytes = 128;
    let mut session = connect_with(cfg).await;
    let err = session.list_dir(Some("/")).await.unwrap_err().to_string();
    assert!(
        err.contains("max_listing_bytes") || err.contains("上限"),
        "应返回可操作的限长错误: {err}"
    );
    let commands = state.commands.lock().unwrap().clone();
    assert!(commands.iter().any(|c| c == "MLSD /"));
    assert!(
        !commands.iter().any(|c| c.starts_with("LIST")),
        "限长错误不应误导性回退 LIST: {commands:?}"
    );

    // 只有服务器明确拒绝 MLSD 才回退 LIST。
    let mut state = State::new();
    state.mlsd = true;
    state.mlsd_rejected = true;
    let server = start_server(state.clone()).await;
    let mut session = connect(server.port).await;
    let entries = session.list_dir(Some("/")).await.unwrap();
    assert!(!entries.is_empty(), "回退 LIST 应正常解析");
    let commands = state.commands.lock().unwrap().clone();
    assert!(commands.iter().any(|c| c == "MLSD /"));
    assert!(commands.iter().any(|c| c == "LIST /"));
}

#[tokio::test]
async fn inmemory_limit_is_configurable_and_streaming_download_not_capped() {
    let payload = vec![7u8; 1024];
    let state = State::new();
    state.add_file("/big.bin", &payload, Some(now_secs()));
    let server = start_server(state).await;

    // 小上限：read_file 明确报错，但会话仍保持对齐可用。
    let mut cfg = FtpConfig::new("127.0.0.1", server.port, "test", "secret");
    cfg.max_inmemory_transfer_bytes = 256;
    let mut session = connect_with(cfg.clone()).await;
    let err = session.read_file("/big.bin").await.unwrap_err().to_string();
    assert!(
        err.contains("max_inmemory_transfer_bytes") || err.contains("上限"),
        "内存下载超限应返回可操作错误: {err}"
    );
    assert_eq!(session.pwd().await.unwrap(), "/");

    // 流式落盘不受内存上限影响。
    let dir = TempDir::new("stream-limit");
    let target = dir.path().join("big.bin");
    let out = session
        .download_file_streaming("/big.bin", &target, false, &mut |_, _| {})
        .await
        .unwrap();
    assert_eq!(out.bytes, payload.len() as u64);
    assert_eq!(std::fs::read(&target).unwrap(), payload);

    // 提高上限后 read_file 成功读取。
    cfg.max_inmemory_transfer_bytes = 4096;
    let mut session = connect_with(cfg).await;
    assert_eq!(session.read_file("/big.bin").await.unwrap(), payload);
}

#[tokio::test]
async fn nodata_retr_truncates_stale_local_destination() {
    let dir = TempDir::new("nodata-retr");
    let target = dir.path().join("copy.bin");
    std::fs::write(&target, b"STALE OLD CONTENT").unwrap();

    let mut state = State::new();
    state.nodata_retr = true;
    state.add_file("/empty.bin", b"", Some(now_secs()));
    let server = start_server(state).await;
    let mut session = connect(server.port).await;
    let out = session
        .download_file_streaming("/empty.bin", &target, false, &mut |_, _| {})
        .await
        .unwrap();
    assert_eq!(out.bytes, 0);
    assert_eq!(
        std::fs::metadata(&target).unwrap().len(),
        0,
        "NoData RETR 必须创建/截断本地目标文件，不能留下陈旧内容"
    );
}

#[tokio::test]
async fn oversized_control_reply_invalidates_session_without_desync() {
    let mut state = State::new();
    state.mlsd = true;
    state.huge_pwd_reply = true;
    let server = start_server(state.clone()).await;
    let mut session = connect(server.port).await;

    let err = session.pwd().await.unwrap_err().to_string();
    assert!(err.contains("上限"), "应报超限错误: {err}");
    let pwd_count = state
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.as_str() == "PWD")
        .count();
    assert_eq!(pwd_count, 1);

    // 控制连接已失效：后续命令必须干净失败，绝不继续读取残留字节。
    let err2 = session.pwd().await.unwrap_err().to_string();
    assert!(
        err2.contains("失效") || err2.contains("关闭"),
        "后续命令应明确报告会话失效: {err2}"
    );
    let pwd_count2 = state
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.as_str() == "PWD")
        .count();
    assert_eq!(pwd_count2, 1, "失效后不应再向控制连接发送命令");
}

#[tokio::test]
async fn response_timeout_invalidates_session_without_desync() {
    let mut state = State::new();
    state.stall_pwd = true;
    let server = start_server(state.clone()).await;
    let mut cfg = FtpConfig::new("127.0.0.1", server.port, "test", "secret");
    cfg.timeout_secs = 1;
    let mut session = connect_with(cfg).await;

    let err = session.pwd().await.unwrap_err().to_string();
    assert!(err.contains("超时"), "应返回超时错误: {err}");
    let err2 = session.pwd().await.unwrap_err().to_string();
    assert!(
        err2.contains("失效") || err2.contains("关闭"),
        "超时后会话应失效: {err2}"
    );
    let pwd_count = state
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.as_str() == "PWD")
        .count();
    assert_eq!(pwd_count, 1, "超时失效后不应再发送命令");
}
