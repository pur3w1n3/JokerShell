//! 本机回环 mock FTP 服务端测试：验证 FTP/FTPS 适配层的续传模式、已完整跳过、
//! REST 回退、目录递归完整统计（成功/跳过/失败）与失败项记录。不连接任何真实外部主机。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use jsh_app_service::{AppService, NewConnection, ServiceOptions};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
struct MockState {
    files: HashMap<String, Vec<u8>>,
    mtimes: HashMap<String, SystemTime>,
    dirs: HashSet<String>,
    symlinks: HashMap<String, String>,
    supports_rest: bool,
    supports_appe: bool,
    supports_size: bool,
    fail_paths: HashSet<String>,
    requests: Vec<String>,
    send_delay_ms: u64,
}

impl MockState {
    fn new() -> Self {
        let mut s = Self {
            supports_rest: true,
            supports_appe: true,
            supports_size: true,
            ..Default::default()
        };
        s.dirs.insert("/".to_string());
        s
    }
    fn add_dir(&mut self, path: &str) {
        self.dirs.insert(path.to_string());
        let mut cur = path.to_string();
        while let Some(idx) = cur.rfind('/') {
            if idx == 0 {
                break;
            }
            cur.truncate(idx);
            self.dirs.insert(cur.clone());
        }
        self.dirs.insert("/".to_string());
    }
    fn put_file(&mut self, path: &str, data: &[u8]) {
        if let Some((parent, _)) = path.rsplit_once('/') {
            self.add_dir(if parent.is_empty() { "/" } else { parent });
        }
        self.files.insert(path.to_string(), data.to_vec());
        self.mtimes.insert(path.to_string(), SystemTime::now());
    }

    fn touch(&mut self, path: &str) {
        self.mtimes.insert(path.to_string(), SystemTime::now());
    }
}

/// Format `SystemTime` as FTP MDTM `YYYYMMDDHHMMSS` (UTC).
fn mdtm_timestamp(t: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Utc> = t.into();
    dt.format("%Y%m%d%H%M%S").to_string()
}

fn normalize(cwd: &str, arg: &str) -> String {
    let raw = if arg.starts_with('/') {
        arg.to_string()
    } else if cwd == "/" {
        format!("/{arg}")
    } else {
        format!("{cwd}/{arg}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

fn parent_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

struct MockFtp {
    addr: std::net::SocketAddr,
    state: Arc<Mutex<MockState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockFtp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_mock() -> MockFtp {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(MockState::new()));
    let state_c = state.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let st = state_c.clone();
            tokio::spawn(async move {
                let _ = handle_conn(stream, st).await;
            });
        }
    });
    MockFtp { addr, state, task }
}

async fn reply(w: &mut tokio::net::tcp::OwnedWriteHalf, line: &str) {
    let _ = w.write_all(line.as_bytes()).await;
    let _ = w.write_all(b"\r\n").await;
    let _ = w.flush().await;
}

async fn data_send(listener: Option<TcpListener>, payload: Vec<u8>, delay_ms: u64) {
    if let Some(l) = listener {
        if let Ok((mut data, _)) = l.accept().await {
            if delay_ms == 0 {
                let _ = data.write_all(&payload).await;
            } else {
                for chunk in payload.chunks(16 * 1024) {
                    if data.write_all(chunk).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
            }
            let _ = data.shutdown().await;
        }
    }
}

async fn data_recv(listener: Option<TcpListener>) -> Vec<u8> {
    if let Some(l) = listener {
        if let Ok((mut data, _)) = l.accept().await {
            let mut buf = Vec::new();
            let _ = data.read_to_end(&mut buf).await;
            return buf;
        }
    }
    Vec::new()
}

async fn handle_conn(stream: TcpStream, state: Arc<Mutex<MockState>>) -> std::io::Result<()> {
    let (read_half, mut w) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    reply(&mut w, "220 mock ftp ready").await;
    let mut cwd = "/".to_string();
    let mut pasv: Option<TcpListener> = None;
    let mut rest_offset: Option<u64> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let cmd_line = line.trim_end_matches(['\r', '\n']).to_string();
        let (cmd, arg) = match cmd_line.split_once(' ') {
            Some((c, a)) => (c.to_ascii_uppercase(), a.to_string()),
            None => (cmd_line.to_ascii_uppercase(), String::new()),
        };
        state
            .lock()
            .unwrap()
            .requests
            .push(format!("{cmd} {arg}").trim().to_string());
        match cmd.as_str() {
            "USER" => reply(&mut w, "331 password required").await,
            "PASS" => reply(&mut w, "230 logged in").await,
            "TYPE" => reply(&mut w, "200 type ok").await,
            "FEAT" => {
                let _ = w.write_all(b"211-Features:\r\n UTF8\r\n211 End\r\n").await;
                let _ = w.flush().await;
            }
            "OPTS" => reply(&mut w, "200 opts ok").await,
            "PWD" => reply(&mut w, &format!("257 \"{cwd}\" is current directory")).await,
            "CWD" => {
                let p = normalize(&cwd, &arg);
                if state.lock().unwrap().dirs.contains(&p) {
                    cwd = p;
                    reply(&mut w, "250 ok").await;
                } else {
                    reply(&mut w, "550 no such directory").await;
                }
            }
            "EPSV" => reply(&mut w, "500 epsv unsupported").await,
            "PASV" => match TcpListener::bind("127.0.0.1:0").await {
                Ok(l) => {
                    let port = l.local_addr().unwrap().port();
                    pasv = Some(l);
                    reply(
                        &mut w,
                        &format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{})",
                            port / 256,
                            port % 256
                        ),
                    )
                    .await;
                }
                Err(_) => reply(&mut w, "425 cannot open data").await,
            },
            "LIST" => {
                let p = if arg.is_empty() {
                    cwd.clone()
                } else {
                    normalize(&cwd, &arg)
                };
                let out = {
                    let st = state.lock().unwrap();
                    let mut out = String::new();
                    for d in st.dirs.iter() {
                        if *d == "/" || d == &p || parent_of(d) != p {
                            continue;
                        }
                        out.push_str(&format!(
                            "drwxr-xr-x 1 owner group 0 Jan 01 12:34 {}\r\n",
                            name_of(d)
                        ));
                    }
                    for f in st.files.keys() {
                        if parent_of(f) != p {
                            continue;
                        }
                        let len = st.files.get(f).map(|v| v.len()).unwrap_or(0);
                        out.push_str(&format!(
                            "-rw-r--r-- 1 owner group {len} Jan 01 12:34 {}\r\n",
                            name_of(f)
                        ));
                    }
                    for (l, target) in st.symlinks.iter() {
                        if parent_of(l) != p {
                            continue;
                        }
                        out.push_str(&format!(
                            "lrwxrwxrwx 1 owner group 0 Jan 01 12:34 {} -> {target}\r\n",
                            name_of(l)
                        ));
                    }
                    out
                };
                reply(&mut w, "150 opening data").await;
                data_send(pasv.take(), out.into_bytes(), 0).await;
                reply(&mut w, "226 transfer complete").await;
            }
            "SIZE" => {
                let p = normalize(&cwd, &arg);
                let size = {
                    let st = state.lock().unwrap();
                    if st.supports_size {
                        st.files.get(&p).map(|data| data.len())
                    } else {
                        None
                    }
                };
                match size {
                    Some(len) => reply(&mut w, &format!("213 {len}")).await,
                    None => reply(&mut w, "550 no size").await,
                }
            }
            "MDTM" => {
                let p = normalize(&cwd, &arg);
                let mtime = {
                    let st = state.lock().unwrap();
                    st.files.get(&p).map(|_| {
                        st.mtimes
                            .get(&p)
                            .copied()
                            .unwrap_or_else(SystemTime::now)
                    })
                };
                match mtime {
                    Some(t) => reply(&mut w, &format!("213 {}", mdtm_timestamp(t))).await,
                    None => reply(&mut w, "550 no such file").await,
                }
            }
            "REST" => {
                let supports = state.lock().unwrap().supports_rest;
                if supports {
                    if let Ok(off) = arg.trim().parse::<u64>() {
                        rest_offset = Some(off);
                        reply(&mut w, "350 restarting").await;
                    } else {
                        reply(&mut w, "501 bad offset").await;
                    }
                } else {
                    reply(&mut w, "502 rest unsupported").await;
                }
            }
            "RETR" => {
                let p = normalize(&cwd, &arg);
                let (data, delay) = {
                    let st = state.lock().unwrap();
                    (st.files.get(&p).cloned(), st.send_delay_ms)
                };
                match data {
                    Some(bytes) => {
                        let start = rest_offset.take().unwrap_or(0) as usize;
                        let slice = if start <= bytes.len() {
                            bytes[start..].to_vec()
                        } else {
                            Vec::new()
                        };
                        reply(&mut w, "150 opening data").await;
                        data_send(pasv.take(), slice, delay).await;
                        reply(&mut w, "226 transfer complete").await;
                    }
                    None => {
                        rest_offset = None;
                        pasv = None;
                        reply(&mut w, "550 no such file").await;
                    }
                }
            }
            "STOR" => {
                let p = normalize(&cwd, &arg);
                let fail = state.lock().unwrap().fail_paths.contains(&p);
                if fail {
                    pasv = None;
                    rest_offset = None;
                    reply(&mut w, "550 fail path").await;
                    continue;
                }
                let off = rest_offset.take().unwrap_or(0) as usize;
                reply(&mut w, "150 opening data").await;
                let incoming = data_recv(pasv.take()).await;
                {
                    let mut st = state.lock().unwrap();
                    if off > 0 {
                        let mut merged = st.files.get(&p).cloned().unwrap_or_default();
                        if merged.len() > off {
                            merged.truncate(off);
                        }
                        while merged.len() < off {
                            merged.push(0);
                        }
                        merged.extend_from_slice(&incoming);
                        st.files.insert(p.clone(), merged);
                    } else {
                        st.files.insert(p.clone(), incoming);
                    }
                    st.touch(&p);
                }
                reply(&mut w, "226 transfer complete").await;
            }
            "APPE" => {
                let p = normalize(&cwd, &arg);
                let (supports, fail) = {
                    let st = state.lock().unwrap();
                    (st.supports_appe, st.fail_paths.contains(&p))
                };
                if !supports || fail {
                    pasv = None;
                    rest_offset = None;
                    reply(&mut w, "502 appe unsupported").await;
                    continue;
                }
                reply(&mut w, "150 opening data").await;
                let incoming = data_recv(pasv.take()).await;
                {
                    let mut st = state.lock().unwrap();
                    st.files.entry(p.clone()).or_default().extend_from_slice(&incoming);
                    st.touch(&p);
                }
                reply(&mut w, "226 transfer complete").await;
            }
            "MKD" => {
                let p = normalize(&cwd, &arg);
                let created = {
                    let mut st = state.lock().unwrap();
                    if st.dirs.contains(&p) || st.files.contains_key(&p) {
                        false
                    } else {
                        st.add_dir(&p);
                        true
                    }
                };
                if created {
                    reply(&mut w, "257 created").await;
                } else {
                    reply(&mut w, "550 exists").await;
                }
            }
            "DELE" => {
                let p = normalize(&cwd, &arg);
                let removed = state.lock().unwrap().files.remove(&p).is_some();
                if removed {
                    reply(&mut w, "250 deleted").await;
                } else {
                    reply(&mut w, "550 missing").await;
                }
            }
            "RMD" => {
                let p = normalize(&cwd, &arg);
                let removed = state.lock().unwrap().dirs.remove(&p);
                if removed {
                    reply(&mut w, "250 removed").await;
                } else {
                    reply(&mut w, "550 missing").await;
                }
            }
            "RNFR" => reply(&mut w, "350 ready").await,
            "RNTO" => reply(&mut w, "250 renamed").await,
            "QUIT" => {
                reply(&mut w, "221 bye").await;
                break;
            }
            _ => reply(&mut w, "502 unknown").await,
        }
    }
    Ok(())
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("jsh-ftp-it-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn connect_mock(service: &Arc<AppService>, port: u16) -> String {
    let dto = service
        .create_profile(NewConnection {
            name: "Mock FTP".into(),
            kind: 4,
            host: "127.0.0.1".into(),
            port: port.to_string(),
            username: "user".into(),
            password: "pw".into(),
            ..Default::default()
        })
        .unwrap();
    service.connect(&dto.id).await.unwrap();
    service
        .state()
        .ftp_sessions
        .iter()
        .next()
        .map(|e| e.key().get().to_string())
        .expect("ftp session registered")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ftp_download_pause_resume_and_cancel_keep_terminal_state() {
    let mock = start_mock().await;
    let payload: Vec<u8> = (0..512 * 1024).map(|i| (i % 251) as u8).collect();
    {
        let mut st = mock.state.lock().unwrap();
        st.put_file("/big.bin", &payload);
        st.send_delay_ms = 20;
    }
    let dir = temp_dir("pause");
    let service =
        Arc::new(AppService::new(ServiceOptions::new(&dir).with_memory_credentials()).unwrap());
    let sid = connect_mock(&service, mock.addr.port()).await;
    let local = dir.join("big.bin");
    let local_s = local.to_string_lossy().to_string();

    let svc = service.clone();
    let sid_c = sid.clone();
    let local_c = local_s.clone();
    let task = tokio::spawn(async move {
        svc.ftp_download_resume(&sid_c, "/big.bin", &local_c, Some(true))
            .await
    });
    let task_id = wait_running_transfer(&service, "/big.bin").await;
    // 等首批数据真正落盘后再暂停，验证半成品文件续传。
    for _ in 0..200 {
        if std::fs::metadata(&local)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    service.pause_transfer(task_id).await.unwrap();
    let err = task.await.unwrap().unwrap_err();
    assert!(err.contains("暂停"), "{err}");
    let rec = service
        .list_transfers()
        .into_iter()
        .find(|r| r.id == task_id)
        .unwrap();
    assert_eq!(rec.state, "paused");
    let partial_len = std::fs::metadata(&local).unwrap().len();
    assert!(
        partial_len > 0 && partial_len < payload.len() as u64,
        "partial={partial_len}"
    );

    // 恢复：从本地已有长度 REST 续传，最终内容完整一致。
    service.resume_transfer(task_id).await.unwrap();
    let rec = service
        .list_transfers()
        .into_iter()
        .find(|r| r.id == task_id)
        .unwrap();
    assert_eq!(rec.state, "completed");
    assert_eq!(std::fs::read(&local).unwrap(), payload);

    // 取消：任务落成 cancelled，且返回后不再继续写目标文件。
    let _ = std::fs::remove_file(&local);
    let svc = service.clone();
    let sid_c = sid.clone();
    let local_c = local_s.clone();
    let task = tokio::spawn(async move {
        svc.ftp_download_resume(&sid_c, "/big.bin", &local_c, Some(true))
            .await
    });
    let task_id = wait_running_transfer(&service, "/big.bin").await;
    service.cancel_transfer(task_id).await.unwrap();
    let err = task.await.unwrap().unwrap_err();
    assert!(err.contains("取消"), "{err}");
    let rec = service
        .list_transfers()
        .into_iter()
        .find(|r| r.id == task_id)
        .unwrap();
    assert_eq!(rec.state, "cancelled");
    let len_after_cancel = std::fs::metadata(&local).map(|m| m.len()).unwrap_or(0);
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let len_later = std::fs::metadata(&local).map(|m| m.len()).unwrap_or(0);
    assert_eq!(len_after_cancel, len_later, "取消后不得继续写入目标");

    let _ = service.ftp_quit(&sid).await;
    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}

async fn wait_running_transfer(service: &Arc<AppService>, remote: &str) -> u64 {
    for _ in 0..400 {
        if let Some(rec) = service
            .list_transfers()
            .into_iter()
            .rev()
            .find(|r| r.remote == remote && r.state == "running")
        {
            return rec.id;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("transfer {remote} did not enter running state");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ftp_download_resume_complete_and_rest_fallback() {
    let mock = start_mock().await;
    mock.state
        .lock()
        .unwrap()
        .put_file("/file.bin", b"0123456789");
    mock.state
        .lock()
        .unwrap()
        .put_file("/fallback.bin", b"abcdef");
    let dir = temp_dir("download");
    let service =
        Arc::new(AppService::new(ServiceOptions::new(&dir).with_memory_credentials()).unwrap());
    let sid = connect_mock(&service, mock.addr.port()).await;
    let local = dir.join("file.bin");
    std::fs::write(&local, b"01234").unwrap();
    let local_s = local.to_string_lossy().to_string();

    let out = service
        .ftp_download_resume(&sid, "/file.bin", &local_s, Some(true))
        .await
        .unwrap();
    assert_eq!(out.mode, "resume");
    assert_eq!(out.resumed_from, 5);
    assert_eq!(out.bytes, 5);
    assert!(!out.already_complete);
    assert_eq!(std::fs::read(&local).unwrap(), b"0123456789");

    let out = service
        .ftp_download_resume(&sid, "/file.bin", &local_s, Some(true))
        .await
        .unwrap();
    assert_eq!(out.mode, "complete");
    assert!(out.already_complete);
    assert_eq!(out.bytes, 0);
    assert_eq!(std::fs::read(&local).unwrap(), b"0123456789");

    // 服务器拒绝 REST：回退全量并给出 restFallback 提示。
    mock.state.lock().unwrap().supports_rest = false;
    let fallback_local = dir.join("fallback.bin");
    std::fs::write(&fallback_local, b"012").unwrap();
    let out = service
        .ftp_download_resume(
            &sid,
            "/fallback.bin",
            &fallback_local.to_string_lossy(),
            Some(true),
        )
        .await
        .unwrap();
    assert_eq!(out.mode, "full");
    assert!(out.rest_fallback);
    assert_eq!(out.resumed_from, 0);
    assert_eq!(out.bytes, 6);
    assert!(!out.already_complete);
    assert_eq!(std::fs::read(&fallback_local).unwrap(), b"abcdef");

    // 旧入口保持全量覆盖语义（resume=false）。
    let _ = service.ftp_quit(&sid).await;
    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ftp_upload_modes_append_rest_complete_and_fallback() {
    let mock = start_mock().await;
    mock.state.lock().unwrap().put_file("/up.bin", b"0123");
    let dir = temp_dir("upload");
    let service =
        Arc::new(AppService::new(ServiceOptions::new(&dir).with_memory_credentials()).unwrap());
    let sid = connect_mock(&service, mock.addr.port()).await;
    let local = dir.join("up.bin");
    std::fs::write(&local, b"0123456789").unwrap();
    let local_s = local.to_string_lossy().to_string();

    // APPE 追加
    let out = service
        .ftp_upload_resume(&sid, &local_s, "/up.bin", Some(true))
        .await
        .unwrap();
    assert_eq!(out.mode, "append");
    assert_eq!(out.resumed_from, 4);
    assert_eq!(out.bytes, 6);
    assert!(!out.already_complete);
    assert_eq!(
        mock.state.lock().unwrap().files.get("/up.bin").unwrap(),
        b"0123456789"
    );

    // 远端已完整：不重传
    let out = service
        .ftp_upload_resume(&sid, &local_s, "/up.bin", Some(true))
        .await
        .unwrap();
    assert_eq!(out.mode, "complete");
    assert!(out.already_complete);
    assert_eq!(out.bytes, 0);

    // APPE 不可用，回退 REST + STOR
    mock.state.lock().unwrap().supports_appe = false;
    mock.state.lock().unwrap().put_file("/rest.bin", b"012");
    let out = service
        .ftp_upload_resume(&sid, &local_s, "/rest.bin", Some(true))
        .await
        .unwrap();
    assert_eq!(out.mode, "rest");
    assert_eq!(out.resumed_from, 3);
    assert_eq!(out.bytes, 7);
    assert_eq!(
        mock.state.lock().unwrap().files.get("/rest.bin").unwrap(),
        b"0123456789"
    );

    // 两种续传都不可用：回退全量 STOR
    mock.state.lock().unwrap().supports_rest = false;
    mock.state.lock().unwrap().put_file("/full.bin", b"01");
    let out = service
        .ftp_upload_resume(&sid, &local_s, "/full.bin", Some(true))
        .await
        .unwrap();
    assert_eq!(out.mode, "full");
    assert_eq!(out.resumed_from, 0);
    assert_eq!(out.bytes, 10);
    assert_eq!(
        mock.state.lock().unwrap().files.get("/full.bin").unwrap(),
        b"0123456789"
    );

    // resume=false 强制全量覆盖已完整远端文件
    let out = service
        .ftp_upload_resume(&sid, &local_s, "/up.bin", Some(false))
        .await
        .unwrap();
    assert_eq!(out.mode, "full");
    assert_eq!(out.bytes, 10);
    assert!(!out.already_complete);

    let _ = service.ftp_quit(&sid).await;
    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ftp_tree_reports_success_skips_failures_and_parent_semantics() {
    let mock = start_mock().await;
    let dir = temp_dir("tree");
    let service =
        Arc::new(AppService::new(ServiceOptions::new(&dir).with_memory_credentials()).unwrap());
    let sid = connect_mock(&service, mock.addr.port()).await;

    // 本地目录树：a.txt + sub/b.txt；以及一个会让 mock 失败的远端目标。
    let src = dir.join("upload_src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("a.txt"), b"hello").unwrap();
    std::fs::write(src.join("sub").join("b.txt"), b"world!").unwrap();
    mock.state
        .lock()
        .unwrap()
        .fail_paths
        .insert("/upload/upload_src/a.txt".to_string());

    let report = service
        .ftp_upload_tree_to_parent(&sid, &src.to_string_lossy(), "/upload")
        .await
        .unwrap();
    assert_eq!(report.files, 1, "只有 b.txt 成功: {report:?}");
    assert_eq!(report.directories, 1, "sub 目录创建成功: {report:?}");
    assert_eq!(report.bytes, 6);
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(report.failed[0].path.ends_with("/upload/upload_src/a.txt"));
    assert!(
        report.failed[0].reason.contains("550"),
        "{:?}",
        report.failed[0]
    );
    assert_eq!(report.skipped.len(), 0);
    let st = mock.state.lock().unwrap();
    assert_eq!(
        st.files.get("/upload/upload_src/sub/b.txt").unwrap(),
        b"world!"
    );
    assert!(!st.files.contains_key("/upload/upload_src/a.txt"));
    drop(st);

    // 传输中心终态：有失败项时标记 failed，且错误摘要包含失败路径。
    let recs = service.list_transfers();
    let last = recs.last().expect("transfer record");
    assert_eq!(last.state, "failed");
    assert!(last.error.as_deref().unwrap_or("").contains("a.txt"));
    assert!(last.error.as_deref().unwrap_or("").contains("1 项失败"));

    // 移除失败注入后重试目录上传：a.txt 上传成功，b.txt 已完整跳过（alreadyComplete）。
    mock.state.lock().unwrap().fail_paths.clear();
    let report = service
        .ftp_upload_tree_to_parent(&sid, &src.to_string_lossy(), "/upload")
        .await
        .unwrap();
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(report.files, 2);
    // 默认传输为全量覆盖（不再隐式续传/跳过等长文件）。
    assert_eq!(report.already_complete, 0, "默认全量覆盖: {report:?}");
    assert_eq!(report.bytes, 11, "a.txt + b.txt 均全量上传");

    // 目录下载：含正常文件、子目录、非法远端条目名（跳过）与链接（跳过）。
    {
        let mut st = mock.state.lock().unwrap();
        st.put_file("/remote/a.txt", b"hello");
        st.put_file("/remote/sub/b.txt", b"world");
        st.put_file("/remote/bad\\name.txt", b"evil");
        st.symlinks
            .insert("/remote/link".to_string(), "/etc/passwd".to_string());
    }
    let local_root = dir.join("download_root");
    let report = service
        .ftp_download_tree(&sid, "/remote", &local_root.to_string_lossy())
        .await
        .unwrap();
    assert_eq!(report.files, 2, "{report:?}");
    assert_eq!(report.directories, 1, "{report:?}");
    assert_eq!(report.bytes, 10);
    assert_eq!(report.skipped_links, 1, "{report:?}");
    assert_eq!(report.skipped_other, 1, "{report:?}");
    assert_eq!(report.skipped.len(), 2, "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(std::fs::read(local_root.join("a.txt")).unwrap(), b"hello");
    assert_eq!(
        std::fs::read(local_root.join("sub").join("b.txt")).unwrap(),
        b"world"
    );
    assert!(!local_root.join("bad\\name.txt").exists());
    assert!(!local_root.join("link").exists());

    // 再次下载：同长度文件已完整，不重写；非法条目仍计入跳过。
    let report = service
        .ftp_download_tree(&sid, "/remote", &local_root.to_string_lossy())
        .await
        .unwrap();
    // 默认目录下载同样全量覆盖，不因本地等长跳过（避免漏同步已修改文件）。
    assert_eq!(report.files, 2, "{report:?}");
    assert_eq!(report.already_complete, 0, "{report:?}");
    assert_eq!(report.bytes, 10);

    // 下载到父目录：在 local_parent 下创建远端目录同名子目录。
    let parent = dir.join("parent_target");
    let report = service
        .ftp_download_tree_into_parent(&sid, "/remote", &parent.to_string_lossy())
        .await
        .unwrap();
    assert_eq!(report.files, 2);
    assert!(parent.join("remote").join("a.txt").is_file());

    let _ = service.ftp_quit(&sid).await;
    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}
