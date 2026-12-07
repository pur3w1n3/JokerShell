//! 真 wire I/O 证据：带虚拟文件系统的本地假 FTP 服务器 ↔ FtpSession，
//! 覆盖目录递归上传/下载、REST 续传下载、APPE / REST+STOR 续传上传与回退。

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jsh_ftp::{FtpConfig, FtpSession, UploadResumeMode};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default, Clone)]
struct VirtualFs {
    /// 绝对路径 → 内容。
    files: HashMap<String, Vec<u8>>,
    /// 绝对目录路径（根为 "/"）。
    dirs: HashSet<String>,
    /// 符号链接路径（目录递归时必须跳过，不跟随）。
    links: HashSet<String>,
}

impl VirtualFs {
    fn with_root() -> Self {
        let mut fs = Self::default();
        fs.dirs.insert("/".into());
        fs
    }

    fn add_dir(&mut self, path: &str) {
        // 同时补齐父目录，测试里手写的路径才不需要逐个插入。
        let mut cur = if path.is_empty() {
            "/".to_string()
        } else {
            path.to_string()
        };
        loop {
            self.dirs.insert(cur.clone());
            if cur == "/" {
                break;
            }
            match cur.rfind('/') {
                Some(0) => cur = "/".into(),
                Some(idx) => cur.truncate(idx),
                None => break,
            }
        }
    }

    fn add_file(&mut self, path: &str, data: &[u8]) {
        if let Some((parent, _)) = path.rsplit_once('/') {
            self.add_dir(if parent.is_empty() { "/" } else { parent });
        }
        self.files.insert(path.to_string(), data.to_vec());
    }
}

#[derive(Clone)]
struct State {
    fs: Arc<Mutex<VirtualFs>>,
    commands: Arc<Mutex<Vec<String>>>,
    /// REST 是否可用（FEAT 广告 REST STREAM）。
    rest_supported: bool,
    /// APPE 是否可用。
    appe_supported: bool,
}

fn parent_of(path: &str) -> String {
    match path.rsplit_once('/') {
        Some(("", _)) | None => "/".into(),
        Some((p, _)) => p.to_string(),
    }
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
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

async fn open_passive<W: AsyncWrite + Unpin>(
    w: &mut W,
    listener: &mut Option<TcpListener>,
) -> io::Result<()> {
    let l = TcpListener::bind("127.0.0.1:0").await?;
    let port = l.local_addr()?.port();
    *listener = Some(l);
    reply(
        w,
        &format!("229 Entering Extended Passive Mode (|||{port}|)"),
    )
    .await
}

async fn serve_one(stream: TcpStream, state: State) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut data_listener: Option<TcpListener> = None;
    let mut cwd = "/".to_string();
    let mut pending_rest: Option<u64> = None;

    reply(&mut write, "220 resume/tree test server ready").await?;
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
        let arg = arg.to_string();

        match cmd.as_str() {
            "USER" => reply(&mut write, "331 Password required").await?,
            "PASS" => reply(&mut write, "230 Logged in").await?,
            "FEAT" => {
                let mut feat = String::from("211-Features\r\n UTF8\r\n MLSD\r\n");
                if state.rest_supported {
                    feat.push_str(" REST STREAM\r\n");
                }
                feat.push_str("211 END\r\n");
                write.write_all(feat.as_bytes()).await?;
            }
            "OPTS" => reply(&mut write, "200 OPTS OK").await?,
            "TYPE" => reply(&mut write, "200 Type set to I").await?,
            "PWD" => reply(&mut write, &format!("257 \"{cwd}\" is current directory")).await?,
            "CWD" => {
                let exists = {
                    let fs = state.fs.lock().unwrap();
                    fs.dirs.contains(arg.trim_end_matches('/'))
                        || fs.dirs.contains(&arg)
                        || arg == "/"
                };
                if exists {
                    cwd = if arg.is_empty() {
                        "/".into()
                    } else {
                        arg.clone()
                    };
                    reply(&mut write, "250 Directory changed").await?;
                } else {
                    reply(&mut write, "550 No such directory").await?;
                }
            }
            "MKD" => {
                state.fs.lock().unwrap().add_dir(&arg);
                reply(&mut write, "257 Directory created").await?;
            }
            "SIZE" => {
                let size = state
                    .fs
                    .lock()
                    .unwrap()
                    .files
                    .get(arg.trim_end_matches('/'))
                    .map(Vec::len);
                match size {
                    Some(n) => reply(&mut write, &format!("213 {n}")).await?,
                    None => reply(&mut write, "550 No such file").await?,
                }
            }
            "REST" => {
                if state.rest_supported {
                    pending_rest = arg.trim().parse::<u64>().ok();
                    reply(&mut write, "350 Restarting at offset").await?;
                } else {
                    reply(&mut write, "502 REST not supported").await?;
                }
            }
            "EPSV" => open_passive(&mut write, &mut data_listener).await?,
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
            "LIST" | "MLSD" => {
                let dir = if arg.is_empty() {
                    cwd.clone()
                } else {
                    arg.trim_end_matches('/').to_string()
                };
                let dir = if dir.is_empty() { "/".into() } else { dir };
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let mut out = Vec::new();
                {
                    let fs = state.fs.lock().unwrap();
                    let mut names: Vec<(String, bool, Option<usize>, bool)> = Vec::new();
                    for (path, content) in &fs.files {
                        if parent_of(path) == dir {
                            names.push((
                                name_of(path).to_string(),
                                false,
                                Some(content.len()),
                                false,
                            ));
                        }
                    }
                    for path in &fs.dirs {
                        if path != "/" && parent_of(path) == dir {
                            names.push((name_of(path).to_string(), true, None, false));
                        }
                    }
                    for path in &fs.links {
                        if parent_of(path) == dir {
                            names.push((name_of(path).to_string(), false, None, true));
                        }
                    }
                    names.sort();
                    for (name, is_dir, size, is_link) in names {
                        if cmd == "MLSD" {
                            let kind = if is_link {
                                "OS.unix=slink:/pub/target".to_string()
                            } else if is_dir {
                                "dir".to_string()
                            } else {
                                format!("file;size={}", size.unwrap_or(0))
                            };
                            out.extend_from_slice(format!("type={kind}; {name}\r\n").as_bytes());
                        } else if is_link {
                            out.extend_from_slice(
                                format!(
                                    "lrwxrwxrwx 1 root root 4 Jan 01 12:34 {name} -> target\r\n"
                                )
                                .as_bytes(),
                            );
                        } else if is_dir {
                            out.extend_from_slice(
                                format!("drwxr-xr-x 2 root root 4096 Jan 01 12:34 {name}\r\n")
                                    .as_bytes(),
                            );
                        } else {
                            out.extend_from_slice(
                                format!(
                                    "-rw-r--r-- 1 root root {} Jan 01 12:34 {name}\r\n",
                                    size.unwrap_or(0)
                                )
                                .as_bytes(),
                            );
                        }
                    }
                }
                data.write_all(&out).await?;
                data.shutdown().await?;
                reply(&mut write, "226 Transfer complete").await?;
            }
            "RETR" => {
                let content = state.fs.lock().unwrap().files.get(&arg).cloned();
                let Some(content) = content else {
                    reply(&mut write, "550 No such file").await?;
                    continue;
                };
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let offset = pending_rest.take().unwrap_or(0) as usize;
                let slice = content.get(offset..).unwrap_or(&[]);
                data.write_all(slice).await?;
                data.shutdown().await?;
                reply(&mut write, "226 Transfer complete").await?;
            }
            "STOR" => {
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let mut uploaded = Vec::new();
                data.read_to_end(&mut uploaded).await?;
                {
                    let mut fs = state.fs.lock().unwrap();
                    if let Some(offset) = pending_rest.take() {
                        let entry = fs.files.entry(arg.clone()).or_default();
                        entry.truncate(offset as usize);
                        entry.extend_from_slice(&uploaded);
                    } else {
                        fs.files.insert(arg.clone(), uploaded);
                    }
                }
                reply(&mut write, "226 Transfer complete").await?;
            }
            "APPE" => {
                if !state.appe_supported {
                    reply(&mut write, "502 APPE not supported").await?;
                    continue;
                }
                let mut data = accept_data(&mut data_listener).await?;
                reply(&mut write, "150 Opening data connection").await?;
                let mut uploaded = Vec::new();
                data.read_to_end(&mut uploaded).await?;
                state
                    .fs
                    .lock()
                    .unwrap()
                    .files
                    .entry(arg.clone())
                    .or_default()
                    .extend_from_slice(&uploaded);
                reply(&mut write, "226 Transfer complete").await?;
            }
            "DELE" => {
                let removed = {
                    let mut fs = state.fs.lock().unwrap();
                    fs.files.remove(&arg).is_some() || fs.links.remove(&arg)
                };
                if removed {
                    reply(&mut write, "250 File deleted").await?;
                } else {
                    reply(&mut write, "550 No such file").await?;
                }
            }
            "RMD" => {
                let removed = state.fs.lock().unwrap().dirs.remove(&arg);
                if removed {
                    reply(&mut write, "250 Directory removed").await?;
                } else {
                    reply(&mut write, "550 No such directory").await?;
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

async fn start_server(fs: VirtualFs, rest_supported: bool, appe_supported: bool) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = State {
        fs: Arc::new(Mutex::new(fs)),
        commands: Arc::new(Mutex::new(Vec::new())),
        rest_supported,
        appe_supported,
    };
    let server_state = state.clone();
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = server_state.clone();
            tokio::spawn(async move {
                let _ = serve_one(stream, st).await;
            });
        }
    });
    Server {
        port,
        state,
        handle,
    }
}

async fn connect(server: &Server) -> FtpSession {
    FtpSession::open(FtpConfig::new("127.0.0.1", server.port, "test", "secret"))
        .await
        .expect("握手与登录应成功")
}

/// 独立临时目录：测试结束删除。
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let mut p = std::env::temp_dir();
        let unique = format!(
            "jsh-ftp-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        p.push(unique);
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

#[tokio::test]
async fn upload_tree_creates_dirs_and_streams_files() {
    let local = TempDir::new("upload-tree");
    std::fs::create_dir_all(local.path().join("sub/deep")).unwrap();
    std::fs::write(local.path().join("a.txt"), b"alpha").unwrap();
    std::fs::write(local.path().join("sub/b.txt"), b"bravo!!").unwrap();
    std::fs::write(local.path().join("sub/deep/c.bin"), [1u8, 2, 3]).unwrap();

    let server = start_server(VirtualFs::with_root(), true, true).await;
    let mut session = connect(&server).await;
    let mut progress = |_path: &str, _done: u64, _total: u64| {};
    let report = session
        .upload_tree(local.path(), "/up", &mut progress)
        .await
        .unwrap();

    assert_eq!(report.files, 3);
    assert_eq!(report.bytes, 5 + 7 + 3);
    assert!(report.directories >= 2);
    let fs = server.state.fs.lock().unwrap();
    assert_eq!(fs.files.get("/up/a.txt").unwrap(), b"alpha");
    assert_eq!(fs.files.get("/up/sub/b.txt").unwrap(), b"bravo!!");
    assert_eq!(fs.files.get("/up/sub/deep/c.bin").unwrap(), &[1, 2, 3]);
    assert!(fs.dirs.contains("/up/sub/deep"));
}

#[tokio::test]
async fn download_tree_recurses_and_skips_links() {
    let local = TempDir::new("download-tree");
    let mut fs = VirtualFs::with_root();
    fs.add_file("/src/a.txt", b"alpha");
    fs.add_file("/src/sub/b.txt", b"bravo!!");
    fs.links.insert("/src/sub/link".into());

    let server = start_server(fs, true, true).await;
    let mut session = connect(&server).await;
    let mut progress = |_path: &str, _done: u64, _total: u64| {};
    let report = session
        .download_tree("/src", local.path(), &mut progress)
        .await
        .unwrap();

    assert_eq!(report.files, 2);
    assert_eq!(report.directories, 1);
    assert_eq!(report.skipped_links, 1, "符号链接不应跟随");
    assert_eq!(std::fs::read(local.path().join("a.txt")).unwrap(), b"alpha");
    assert_eq!(
        std::fs::read(local.path().join("sub/b.txt")).unwrap(),
        b"bravo!!"
    );
    assert!(!local.path().join("sub/link").exists());
}

#[tokio::test]
async fn read_resume_uses_rest_and_reports_fallback() {
    let mut fs = VirtualFs::with_root();
    fs.add_file("/data.bin", b"0123456789");

    // REST 可用：只返回偏移之后的数据。
    let server = start_server(fs.clone(), true, true).await;
    let mut session = connect(&server).await;
    let mut progress = |_done: u64, _total: u64| {};
    let out = session
        .read_file_resume("/data.bin", 4, &mut progress)
        .await
        .unwrap();
    assert_eq!(out.data, b"456789");
    assert_eq!(out.resumed_from, 4);
    assert!(!out.rest_fallback);
    assert!(server
        .state
        .commands
        .lock()
        .unwrap()
        .iter()
        .any(|c| c == "REST 4"));

    // REST 不可用：回退全量并明确标记。
    let server = start_server(fs, false, true).await;
    let mut session = connect(&server).await;
    let mut progress = |_done: u64, _total: u64| {};
    let out = session
        .read_file_resume("/data.bin", 4, &mut progress)
        .await
        .unwrap();
    assert_eq!(out.data, b"0123456789");
    assert_eq!(out.resumed_from, 0);
    assert!(out.rest_fallback, "服务器拒绝 REST 必须标记回退");
}

#[tokio::test]
async fn write_resume_prefers_appe() {
    let mut fs = VirtualFs::with_root();
    fs.add_file("/up.bin", b"abc");
    let server = start_server(fs, true, true).await;
    let mut session = connect(&server).await;
    let mut progress = |_done: u64, _total: u64| {};
    let out = session
        .write_file_resume("/up.bin", b"abcdef", &mut progress)
        .await
        .unwrap();
    assert_eq!(out.mode, UploadResumeMode::Append);
    assert_eq!(out.uploaded_from, 3);
    assert_eq!(out.bytes, 3);
    assert_eq!(
        server
            .state
            .fs
            .lock()
            .unwrap()
            .files
            .get("/up.bin")
            .unwrap(),
        b"abcdef"
    );
}

#[tokio::test]
async fn write_resume_falls_back_to_rest_then_full() {
    // APPE 不可用、REST 可用：走 REST + STOR。
    let mut fs = VirtualFs::with_root();
    fs.add_file("/up.bin", b"abc");
    let server = start_server(fs, true, false).await;
    let mut session = connect(&server).await;
    let mut progress = |_done: u64, _total: u64| {};
    let out = session
        .write_file_resume("/up.bin", b"abcdef", &mut progress)
        .await
        .unwrap();
    assert_eq!(out.mode, UploadResumeMode::Rest);
    assert_eq!(
        server
            .state
            .fs
            .lock()
            .unwrap()
            .files
            .get("/up.bin")
            .unwrap(),
        b"abcdef"
    );

    // APPE 与 REST 都不可用：全量覆盖。
    let mut fs = VirtualFs::with_root();
    fs.add_file("/up.bin", b"abc");
    let server = start_server(fs, false, false).await;
    let mut session = connect(&server).await;
    let mut progress = |_done: u64, _total: u64| {};
    let out = session
        .write_file_resume("/up.bin", b"abcdef", &mut progress)
        .await
        .unwrap();
    assert_eq!(out.mode, UploadResumeMode::Full);
    assert_eq!(
        server
            .state
            .fs
            .lock()
            .unwrap()
            .files
            .get("/up.bin")
            .unwrap(),
        b"abcdef"
    );
}

#[tokio::test]
async fn remove_tree_deletes_children_then_dirs_and_keeps_link_targets() {
    let mut fs = VirtualFs::with_root();
    fs.add_file("/del/a.txt", b"a");
    fs.add_file("/del/sub/b.txt", b"bb");
    fs.add_file("/keep/c.txt", b"c");
    // 符号链接只删链接自身：目标的真实文件必须保留。
    fs.links.insert("/del/link".into());

    let server = start_server(fs, true, true).await;
    let mut session = connect(&server).await;
    let report = session.remove_tree("/del").await.unwrap();

    assert_eq!(report.files, 3, "a.txt + sub/b.txt + 链接");
    assert_eq!(report.directories, 2, "/del 与 /del/sub");
    let fs = server.state.fs.lock().unwrap();
    assert!(!fs.dirs.contains("/del"));
    assert!(!fs.dirs.contains("/del/sub"));
    assert!(!fs.files.contains_key("/del/a.txt"));
    assert!(!fs.links.contains("/del/link"));
    assert!(
        fs.files.contains_key("/keep/c.txt"),
        "链接目标/无关文件必须保留"
    );
}

#[tokio::test]
async fn remove_tree_reports_missing_root() {
    let server = start_server(VirtualFs::with_root(), true, true).await;
    let mut session = connect(&server).await;
    // 根目录不存在：列目录应失败，绝不能静默返回成功。
    assert!(session.remove_tree("/nope").await.is_err());
}

#[tokio::test]
async fn download_file_streaming_resumes_local_file() {
    let local = TempDir::new("stream-resume");
    let target = local.path().join("copy.bin");
    std::fs::write(&target, b"0123").unwrap();
    let mut fs = VirtualFs::with_root();
    fs.add_file("/data.bin", b"0123456789");
    let server = start_server(fs, true, true).await;
    let mut session = connect(&server).await;
    let mut progress = |_done: u64, _total: u64| {};
    let out = session
        .download_file_streaming("/data.bin", &target, true, &mut progress)
        .await
        .unwrap();
    assert_eq!(out.resumed_from, 4);
    assert_eq!(out.bytes, 6);
    assert_eq!(std::fs::read(&target).unwrap(), b"0123456789");
}

/// 大文件分块传输必须多次回调进度，且进度单调、末次等于总大小。
#[tokio::test]
async fn streaming_transfers_report_incremental_progress() {
    let local = TempDir::new("progress");
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let src = local.path().join("big.bin");
    std::fs::write(&src, &payload).unwrap();
    let server = start_server(VirtualFs::with_root(), true, true).await;
    let mut session = connect(&server).await;

    let mut up_samples: Vec<(u64, u64)> = Vec::new();
    session
        .upload_file_streaming(&src, "/big.bin", false, &mut |done, total| {
            up_samples.push((done, total))
        })
        .await
        .unwrap();
    assert!(up_samples.len() > 1, "上传应分块上报: {up_samples:?}");
    assert!(
        up_samples.windows(2).all(|w| w[0].0 <= w[1].0),
        "进度必须单调"
    );
    assert_eq!(up_samples.last().unwrap().0, payload.len() as u64);

    let out = local.path().join("copy.bin");
    let mut down_samples: Vec<(u64, u64)> = Vec::new();
    session
        .download_file_streaming("/big.bin", &out, false, &mut |done, total| {
            down_samples.push((done, total))
        })
        .await
        .unwrap();
    assert!(down_samples.len() > 1, "下载应分块上报: {down_samples:?}");
    assert!(down_samples.windows(2).all(|w| w[0].0 <= w[1].0));
    assert_eq!(std::fs::read(&out).unwrap(), payload);
}

/// 取消检查在分块边界生效：上传返回 Cancelled，且已发送部分保留在远端。
#[tokio::test]
async fn cancellable_upload_stops_at_chunk_boundary() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let local = TempDir::new("cancel-upload");
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let src = local.path().join("big.bin");
    std::fs::write(&src, &payload).unwrap();
    let server = start_server(VirtualFs::with_root(), true, true).await;
    let mut session = connect(&server).await;

    let cancel = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let flag = cancel.clone();
    let last = seen.clone();
    let mut progress = move |done: u64, _total: u64| {
        last.store(done, Ordering::Relaxed);
        flag.store(true, Ordering::Relaxed);
    };
    let check = {
        let cancel = cancel.clone();
        move || cancel.load(Ordering::Relaxed)
    };
    let result = session
        .upload_file_streaming_cancellable(&src, "/big.bin", false, &mut progress, &check)
        .await;
    assert!(
        matches!(result, Err(jsh_core::DomainError::Cancelled)),
        "取消应返回 Cancelled: {result:?}"
    );
    let seen = seen.load(Ordering::Relaxed);
    assert!(
        seen > 0 && seen < payload.len() as u64,
        "应在中途停止: {seen}"
    );
}

/// 取消下载：返回 Cancelled，本地半成品文件保留（可续传）。
#[tokio::test]
async fn cancellable_download_keeps_partial_file() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let local = TempDir::new("cancel-download");
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let mut fs = VirtualFs::with_root();
    fs.add_file("/big.bin", &payload);
    let server = start_server(fs, true, true).await;
    let mut session = connect(&server).await;
    let target = local.path().join("part.bin");

    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut progress = move |_done: u64, _total: u64| {
        flag.store(true, Ordering::Relaxed);
    };
    let check = {
        let cancel = cancel.clone();
        move || cancel.load(Ordering::Relaxed)
    };
    let result = session
        .download_file_streaming_cancellable("/big.bin", &target, false, &mut progress, &check)
        .await;
    assert!(
        matches!(result, Err(jsh_core::DomainError::Cancelled)),
        "取消应返回 Cancelled: {result:?}"
    );
    let partial = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    assert!(
        partial > 0 && partial < payload.len() as u64,
        "应保留部分文件: {partial}"
    );
}

/// 取消目录下载：在第一个文件之后停止，不继续展开后续文件。
#[tokio::test]
async fn cancellable_download_tree_stops_between_entries() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let local = TempDir::new("cancel-tree");
    let mut fs = VirtualFs::with_root();
    fs.add_file("/src/a.bin", &vec![7u8; 200_000]);
    fs.add_file("/src/b.bin", &vec![8u8; 200_000]);
    let server = start_server(fs, true, true).await;
    let mut session = connect(&server).await;

    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut progress = move |_path: &str, _done: u64, _total: u64| {
        flag.store(true, Ordering::Relaxed);
    };
    let check = {
        let cancel = cancel.clone();
        move || cancel.load(Ordering::Relaxed)
    };
    let result = session
        .download_tree_cancellable("/src", local.path(), &mut progress, &check)
        .await;
    assert!(
        matches!(result, Err(jsh_core::DomainError::Cancelled)),
        "取消应返回 Cancelled: {result:?}"
    );
    assert!(
        !local.path().join("b.bin").exists(),
        "取消后不应继续下一个文件"
    );
}
