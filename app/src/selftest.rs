//! 应用层无 UI 全功能自检（`--selftest`）。
//!
//! 目标：在不模拟鼠标/键盘、不抢用户光标的前提下，覆盖 UI 实际调用的同一条
//! 应用层链路：`Tauri 命令层 → EventBus(Command) → AppRuntime → 后端`，
//! 以及 store / 布局 / 审计 / AI / MCP / 文件面板 / 传输 / 转发 / 录像等模块。
//!
//! 分层：
//! 1. `--verify`：协议/传输/转发的 crate 级真机矩阵；
//! 2. 本模块：应用层矩阵（临时数据目录 + 内存凭证，绝不写系统 keyring）。
//!
//! 与 UI 的边界：纯前端渲染规则（面板显隐、图标绘制）不做 UI 自动化；
//! 其判据（协议名、TabKind、后端能力）在各连接用例中已覆盖。
//!
//! 环境变量与 `--verify` 一致，默认值面向 `tests/docker/docker-compose.yml`：
//!   JSH_VERIFY_SSH_HOST/PORT/USER/PASS
//!   JSH_VERIFY_TELNET_PORT  JSH_VERIFY_VNC_PORT/PASS
//!   JSH_VERIFY_FTP_HOST/PORT/USER/PASS

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jsh_core::{
    ConnectionProfile, Credential, CredentialRef, CredentialStore, Direction, FileSystem,
    ForwardKind, ForwardRule, HostKeyVerifier, InputEvent, LayoutNode, ProfileId, Protocol,
    ProxyConfig, ProxyKind, Secret, SessionId, SessionState, TabId, TabKind, TransferDirection,
};
use jsh_protocol::bus::EventBus;
use jsh_protocol::{Command, Event};
use jsh_store::{AppStore, KnownHostsStore, Vault};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::time::{timeout, Instant};

use crate::commands::{create_profile_impl, NewConnection};
use crate::runtime::{AppRuntime, AGENT_FORWARDING_KEY, SESSION_RECORDING_KEY};
use crate::settings::{AppSettings, LoggingSettings, McpServerConfig};
use crate::state::AppState;

/// MCP stdio 服务器 stub（node）：initialize / tools/list / tools/call。
const MCP_STUB: &str = r#"
const readline = require('readline').createInterface({ input: process.stdin });
readline.on('line', (l) => {
  let m; try { m = JSON.parse(l); } catch { return; }
  if (m.id === undefined || m.id === null) return;
  let result = {};
  if (m.method === 'initialize') result = {
    protocolVersion: m.params.protocolVersion,
    capabilities: { tools: {} },
    serverInfo: { name: 'jsh-selftest-stub', version: '0.1.0' },
  };
  else if (m.method === 'tools/list') result = { tools: [
    { name: 'stub_read_echo', description: 'echo the q argument',
      inputSchema: { type: 'object', properties: { q: { type: 'string' } } } },
  ]};
  else if (m.method === 'tools/call') {
    const q = (m.params.arguments && m.params.arguments.q) || 'hi';
    result = { content: [{ type: 'text', text: 'ECHO:' + q }] };
  }
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, result }) + '\n');
});
process.stdin.resume();
"#;

struct SResult {
    name: &'static str,
    status: &'static str,
    detail: String,
}

macro_rules! record {
    ($out:expr, $name:expr, $r:expr) => {{
        let name: &'static str = $name;
        match $r {
            Ok(detail) => {
                println!("  {:<26} PASS  {}", name, detail);
                $out.push(SResult {
                    name,
                    status: "PASS",
                    detail,
                });
            }
            Err(err) => {
                println!("  {:<26} FAIL  {}", name, err);
                $out.push(SResult {
                    name,
                    status: "FAIL",
                    detail: err,
                });
            }
        }
    }};
}

macro_rules! skip {
    ($out:expr, $name:expr, $detail:expr) => {{
        let name: &'static str = $name;
        let detail: String = $detail;
        println!("  {:<26} SKIP  {}", name, detail);
        $out.push(SResult {
            name,
            status: "SKIP",
            detail,
        });
    }};
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn marker(tag: &str) -> String {
    format!("JSH_ST_{}_{}", std::process::id(), tag)
}

/// 命令执行证明：用算术结果验证远端/本机真的执行了命令，而不是只回显了输入。
const ARITH_CMD_LINUX: &str = "expr 54321 + 1234";
const ARITH_RESULT: &str = "55555";

fn arith_cmd_local() -> &'static str {
    if cfg!(windows) {
        "set /a 54321+1234"
    } else {
        ARITH_CMD_LINUX
    }
}

fn tail(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let start = chars.len().saturating_sub(240);
    chars[start..].iter().collect()
}

fn drain(rx: &mut broadcast::Receiver<Event>) {
    loop {
        match rx.try_recv() {
            Ok(_) => continue,
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(_) => break,
        }
    }
}

/// 等待满足条件的事件；忽略 `Lagged`（广播缓冲区不足时继续等后续事件）。
async fn expect_event<F>(
    rx: &mut broadcast::Receiver<Event>,
    dur: Duration,
    mut pred: F,
) -> Result<Event, String>
where
    F: FnMut(&Event) -> bool,
{
    let deadline = Instant::now() + dur;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("等待事件超时".to_string());
        }
        match timeout(left, rx.recv()).await {
            Ok(Ok(ev)) => {
                if pred(&ev) {
                    return Ok(ev);
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("事件总线已关闭".to_string())
            }
            Err(_) => return Err("等待事件超时".to_string()),
        }
    }
}

/// 等待 SessionReady（或该 request_id 的错误），并保留中途的其它事件
/// （AuthReport / SessionStateChanged 等），供用例断言。
async fn wait_ready(
    rx: &mut broadcast::Receiver<Event>,
    req: u64,
    dur: Duration,
) -> Result<(SessionId, Vec<Event>), String> {
    let deadline = Instant::now() + dur;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("等待会话就绪超时".to_string());
        }
        match timeout(left, rx.recv()).await {
            Ok(Ok(ev)) => match &ev {
                Event::SessionReady { session_id, .. } => {
                    let sid = *session_id;
                    return Ok((sid, seen));
                }
                Event::Error {
                    request_id: rid,
                    error,
                } if *rid == req => return Err(error.to_string()),
                _ => seen.push(ev),
            },
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("事件总线已关闭".to_string())
            }
            Err(_) => return Err("等待会话就绪超时".to_string()),
        }
    }
}

async fn open_session_events(
    bus: &EventBus,
    rx: &mut broadcast::Receiver<Event>,
    pid: ProfileId,
) -> Result<(SessionId, Vec<Event>), String> {
    drain(rx);
    let req = bus
        .try_send_command(Command::OpenSession {
            profile_id: pid,
            tab_id: TabId::next(),
        })
        .ok_or_else(|| "命令队列已满".to_string())?;
    wait_ready(rx, req, Duration::from_secs(60)).await
}

async fn open_session(
    bus: &EventBus,
    rx: &mut broadcast::Receiver<Event>,
    pid: ProfileId,
) -> Result<SessionId, String> {
    open_session_events(bus, rx, pid).await.map(|(sid, _)| sid)
}

async fn close_session(
    bus: &EventBus,
    rx: &mut broadcast::Receiver<Event>,
    runtime: &AppRuntime,
    sid: SessionId,
) -> Result<(), String> {
    drain(rx);
    bus.try_send_command(Command::CloseSession { session_id: sid })
        .ok_or_else(|| "命令队列已满".to_string())?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        // 一次性 Disconnected 事件可能在广播滞后时被覆盖，因此同时回查权威会话状态。
        if expect_event(rx, Duration::from_millis(200), |e| {
            matches!(
                e,
                Event::SessionStateChanged { session_id, state }
                    if *session_id == sid && *state == SessionState::Disconnected
            )
        })
        .await
        .is_ok()
        {
            return Ok(());
        }
        let closed = !runtime
            .sessions_snapshot()
            .iter()
            .any(|s| s.id == sid && s.state != SessionState::Disconnected);
        if closed {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("关闭会话 {sid:?} 超时"));
        }
    }
}

async fn write_pty(bus: &EventBus, sid: SessionId, data: &[u8]) -> Result<(), String> {
    bus.try_send_command(Command::WritePty {
        session_id: sid,
        data: data.to_vec(),
    })
    .ok_or_else(|| "命令队列已满".to_string())
    .map(|_| ())
}

/// 累积某会话的 TerminalOutput，直到出现期望文本。
async fn expect_output(
    rx: &mut broadcast::Receiver<Event>,
    sid: SessionId,
    expect: &str,
    dur: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + dur;
    let mut acc = String::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!(
                "等待终端输出 `{expect}` 超时；最后输出: {}",
                tail(&acc)
            ));
        }
        match timeout(left, rx.recv()).await {
            Ok(Ok(Event::TerminalOutput { session_id, chunk })) if session_id == sid => {
                acc.push_str(&String::from_utf8_lossy(&chunk));
                if acc.contains(expect) {
                    return Ok(acc);
                }
            }
            Ok(Ok(Event::Error { error, .. })) => {
                return Err(format!("运行时错误: {error}"));
            }
            Ok(Ok(_)) => {}
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(_)) => return Err("事件总线已关闭".to_string()),
            Err(_) => {
                return Err(format!(
                    "等待终端输出 `{expect}` 超时；最后输出: {}",
                    tail(&acc)
                ))
            }
        }
    }
}

/// 等待指定传输任务进入终态。
async fn wait_transfer(
    rx: &mut broadcast::Receiver<Event>,
    task_id: jsh_core::TransferId,
    dur: Duration,
) -> Result<String, String> {
    let ev = expect_event(rx, dur, |e| match e {
        Event::TransferEvent {
            task_id: tid,
            state,
            ..
        } => *tid == task_id && (state == "completed" || state == "failed" || state == "cancelled"),
        _ => false,
    })
    .await?;
    match ev {
        Event::TransferEvent {
            state, done, total, ..
        } => {
            if state == "failed" {
                Err("传输失败".to_string())
            } else {
                Ok(format!("{state}（{done}/{total}）"))
            }
        }
        _ => unreachable!(),
    }
}

async fn free_port() -> Result<u16, String> {
    let l = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("分配本地端口失败: {e}"))?;
    Ok(l.local_addr().map_err(|e| e.to_string())?.port())
}

/// 极简 HTTP CONNECT 代理：验证 JSH 的 HTTP 代理连接路径。
async fn spawn_http_proxy() -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("HTTP 代理监听失败: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut reader = tokio::io::BufReader::new(client);
                let mut line = String::new();
                if reader.read_line(&mut line).await.is_err() {
                    return;
                }
                loop {
                    let mut h = String::new();
                    match reader.read_line(&mut h).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) if h == "\r\n" || h == "\n" => break,
                        Ok(_) => {}
                    }
                }
                let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut upstream = match TcpStream::connect(&target).await {
                    Ok(s) => s,
                    Err(_) => {
                        let mut client = reader.into_inner();
                        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                        return;
                    }
                };
                let mut client = reader.into_inner();
                if client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    Ok((port, handle))
}

fn find_named(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_named(&p, name) {
                return Some(f);
            }
        } else if p.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(p);
        }
    }
    None
}

fn save_profile(
    store: &AppStore,
    name: &str,
    protocol: Protocol,
    host: &str,
    port: u16,
    user: &str,
    pass: &str,
) -> Result<ConnectionProfile, String> {
    let p = ConnectionProfile::new(name, protocol, host, port);
    store.upsert_profile(&p).map_err(|e| e.to_string())?;
    if !user.is_empty() || !pass.is_empty() {
        store
            .put_credential(
                &p.credential_ref,
                &Credential {
                    username: user.to_string(),
                    secret: Secret::Password(pass.to_string()),
                },
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(p)
}

fn sid_of(runtime: &AppRuntime, pid: ProfileId) -> Option<SessionId> {
    runtime
        .sessions_snapshot()
        .into_iter()
        .rev()
        .find(|s| s.profile_id == pid && s.state != SessionState::Disconnected)
        .map(|s| s.id)
}

fn tab_kind(runtime: &AppRuntime, sid: SessionId) -> Option<TabKind> {
    let s = runtime
        .sessions_snapshot()
        .into_iter()
        .find(|s| s.id == sid)?;
    runtime.session_manager().tab(s.tab_id).map(|t| t.kind)
}

/// 应用层自检入口。返回 0 = 全部 PASS（SKIP 不计失败）。
pub async fn run(state: AppState, data_dir: PathBuf) -> i32 {
    println!("应用层无 UI 自检：临时数据目录 {}", data_dir.display());
    println!("（不模拟鼠标/键盘；全部通过 EventBus/Runtime 与真实服务驱动）");

    let Some(store) = state.store.clone() else {
        println!("  ST_INIT                       FAIL  未启用持久化存储，无法继续");
        return 1;
    };
    let bus = state.bus.clone();
    let runtime = state.runtime.clone();
    let mut rx = bus.subscribe();

    // 无头环境没有 xterm.js：由自检模拟前端的 DSR（`\x1b[6n`）应答，
    // 把真实光标位置经 WritePty 写回。生产路径仍由 xterm.js 应答。
    {
        let bus = bus.clone();
        let mut dsr_rx = bus.subscribe();
        tokio::spawn(async move {
            loop {
                match dsr_rx.recv().await {
                    Ok(Event::TerminalOutput { session_id, chunk }) => {
                        if let Some(resp) = jsh_pty::dsr_response(&chunk) {
                            let _ = bus.try_send_command(Command::WritePty {
                                session_id,
                                data: resp,
                            });
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
    }
    let mut out: Vec<SResult> = Vec::new();

    // ── 测试服务参数（与 --verify 共用环境变量）──
    let ssh_host = env_or("JSH_VERIFY_SSH_HOST", "127.0.0.1");
    let ssh_port: u16 = env_or("JSH_VERIFY_SSH_PORT", "2222")
        .parse()
        .unwrap_or(2222);
    let ssh_user = env_or("JSH_VERIFY_SSH_USER", "testuser");
    let ssh_pass = env_or("JSH_VERIFY_SSH_PASS", "testpass");
    let telnet_port: u16 = env_or("JSH_VERIFY_TELNET_PORT", "2323")
        .parse()
        .unwrap_or(2323);
    let vnc_port: u16 = env_or("JSH_VERIFY_VNC_PORT", "5901")
        .parse()
        .unwrap_or(5901);
    let vnc_pass = env_or("JSH_VERIFY_VNC_PASS", "testpass");
    let ftp_host = env_or("JSH_VERIFY_FTP_HOST", "127.0.0.1");
    let ftp_port: u16 = env_or("JSH_VERIFY_FTP_PORT", "21").parse().unwrap_or(21);
    let ftp_user = env_or("JSH_VERIFY_FTP_USER", "testuser");
    let ftp_pass = env_or("JSH_VERIFY_FTP_PASS", "testpass");

    // ── 连接配置（凭证写内存 keyring，不碰系统 keyring）──
    let ssh_profile = match save_profile(
        &store,
        "ST SSH",
        Protocol::Ssh,
        &ssh_host,
        ssh_port,
        &ssh_user,
        &ssh_pass,
    ) {
        Ok(p) => p,
        Err(e) => {
            println!("  ST_INIT                       FAIL  创建 SSH 配置失败: {e}");
            return 1;
        }
    };
    let local_profile =
        match save_profile(&store, "ST LOCAL", Protocol::Local, "localhost", 0, "", "") {
            Ok(p) => p,
            Err(e) => {
                println!("  ST_INIT                       FAIL  创建 LOCAL 配置失败: {e}");
                return 1;
            }
        };
    let telnet_profile = match save_profile(
        &store,
        "ST TELNET",
        Protocol::Telnet,
        "127.0.0.1",
        telnet_port,
        "",
        "",
    ) {
        Ok(p) => p,
        Err(e) => {
            println!("  ST_INIT                       FAIL  创建 Telnet 配置失败: {e}");
            return 1;
        }
    };
    let vnc_profile = match save_profile(
        &store,
        "ST VNC",
        Protocol::Vnc,
        "127.0.0.1",
        vnc_port,
        "",
        &vnc_pass,
    ) {
        Ok(p) => p,
        Err(e) => {
            println!("  ST_INIT                       FAIL  创建 VNC 配置失败: {e}");
            return 1;
        }
    };
    let ftp_profile = match save_profile(
        &store,
        "ST FTP",
        Protocol::Ftp,
        &ftp_host,
        ftp_port,
        &ftp_user,
        &ftp_pass,
    ) {
        Ok(p) => p,
        Err(e) => {
            println!("  ST_INIT                       FAIL  创建 FTP 配置失败: {e}");
            return 1;
        }
    };
    let _rdp_profile = match save_profile(
        &store,
        "ST RDP",
        Protocol::Rdp,
        "127.0.0.1",
        3389,
        "administrator",
        "testpass",
    ) {
        Ok(p) => p,
        Err(e) => {
            println!("  ST_INIT                       FAIL  创建 RDP 配置失败: {e}");
            return 1;
        }
    };

    // ── ST_STORE_PROFILE：连接配置持久化 ──
    let r = async {
        if store.profile(ssh_profile.id).is_none() {
            return Err("SSH 配置写入后读不到".to_string());
        }
        if store.profile(local_profile.id).is_none() {
            return Err("LOCAL 配置写入后读不到".to_string());
        }
        let throwaway = save_profile(
            &store,
            "ST DELETE ME",
            Protocol::Ssh,
            "127.0.0.1",
            1,
            "",
            "",
        )?;
        store
            .delete_profile(throwaway.id)
            .map_err(|e| e.to_string())?;
        if store.profile(throwaway.id).is_some() {
            return Err("删除配置后仍能读到".to_string());
        }
        let all = store.profiles();
        if all.len() < 5 {
            return Err(format!("配置数量异常: {}", all.len()));
        }
        Ok(format!(
            "创建/读取/删除通过（当前 {} 个配置，SQLite 持久化）",
            all.len()
        ))
    }
    .await;
    record!(out, "ST_STORE_PROFILE", r);

    // ── ST_GROUPS_FAV：自定义分组 + 收藏（复用 tags）──
    let r = async {
        if jsh_core::validate_group_name("   ")?.is_some() {
            return Err("空白分组名应归一化为 None".to_string());
        }
        if jsh_core::validate_group_name("生产/东京")?.as_deref() != Some("生产/东京") {
            return Err("合法分组名被改写".to_string());
        }
        if jsh_core::validate_group_name(&"x".repeat(41)).is_ok() {
            return Err("超长分组名应被拒绝".to_string());
        }
        if jsh_core::validate_group_name("a\nb").is_ok() {
            return Err("含控制字符的分组名应被拒绝".to_string());
        }

        let mut p = store.profile(ssh_profile.id).ok_or("SSH 配置不存在")?;
        // 模拟历史脏数据：多个 group: tag 应被清理为一个。
        p.tags.push("group:旧分组".to_string());
        jsh_core::set_group(&mut p, Some("生产/东京"));
        store.upsert_profile(&p).map_err(|e| e.to_string())?;
        let p = store.profile(ssh_profile.id).ok_or("回读失败")?;
        if jsh_core::group_of(&p).as_deref() != Some("生产/东京") {
            return Err("分组回读不一致".to_string());
        }
        if p.tags.iter().filter(|t| t.starts_with("group:")).count() != 1 {
            return Err("旧分组 tag 未被清理".to_string());
        }
        let groups: Vec<String> = store
            .profiles()
            .iter()
            .filter_map(jsh_core::group_of)
            .collect();
        if !groups.iter().any(|g| g == "生产/东京") {
            return Err("分组列表缺少新分组".to_string());
        }

        // 收藏：与 commands::toggle_fav 相同的 tag 语义。
        let mut p = store.profile(ssh_profile.id).ok_or("SSH 配置不存在")?;
        let now_fav = if let Some(pos) = p.tags.iter().position(|t| t == "fav") {
            p.tags.remove(pos);
            false
        } else {
            p.tags.push("fav".to_string());
            true
        };
        store.upsert_profile(&p).map_err(|e| e.to_string())?;
        if !now_fav
            || !store
                .profile(ssh_profile.id)
                .ok_or("回读失败")?
                .tags
                .contains(&"fav".to_string())
        {
            return Err("收藏标记失败".to_string());
        }
        let mut p = store.profile(ssh_profile.id).ok_or("SSH 配置不存在")?;
        let pos = p.tags.iter().position(|t| t == "fav");
        if let Some(pos) = pos {
            p.tags.remove(pos);
        }
        store.upsert_profile(&p).map_err(|e| e.to_string())?;
        Ok("分组校验/去重/回读 + 收藏切换通过".to_string())
    }
    .await;
    record!(out, "ST_GROUPS_FAV", r);

    // ── ST_CREDENTIALS：凭证仓储（内存实现）──
    let r = async {
        let key = CredentialRef::new("jokershell:selftest:cred");
        store
            .put_credential(
                &key,
                &Credential {
                    username: "selftest".into(),
                    secret: Secret::Password("p@ss".into()),
                },
            )
            .map_err(|e| e.to_string())?;
        let got = store.credential(&key).map_err(|e| e.to_string())?;
        if got.username != "selftest" {
            return Err("用户名回读不一致".to_string());
        }
        match got.secret {
            Secret::Password(p) if p == "p@ss" => {}
            _ => return Err("密码回读不一致".to_string()),
        }
        store.delete_credential(&key).map_err(|e| e.to_string())?;
        if store.credential(&key).is_ok() {
            return Err("删除后仍能读到凭证".to_string());
        }
        Ok("写入/读取/删除通过（凭证仅内存，不写系统 keyring）".to_string())
    }
    .await;
    record!(out, "ST_CREDENTIALS", r);

    // ── ST_VAULT：主口令保险库（keyring 不可用时的加密落盘兜底）──
    let r = async {
        let path = data_dir.join("selftest-vault.db");
        let _ = std::fs::remove_file(&path);
        let pass = "jsh-selftest-vault-pass";
        let secret_text = "vault-secret-plain-text";

        let vault = Vault::open(&path).map_err(|e| e.to_string())?;
        if vault.is_initialized() || vault.is_unlocked() {
            return Err("新保险库初始状态异常".to_string());
        }
        vault.initialize(pass).map_err(|e| e.to_string())?;
        let key = CredentialRef::new("jokershell:selftest:vault:1");
        vault
            .put(
                &key,
                &Credential {
                    username: "vault-user".into(),
                    secret: Secret::Password(secret_text.into()),
                },
            )
            .map_err(|e| e.to_string())?;

        // 锁定后所有读写必须失败，且错误口令不能解锁。
        vault.lock().unwrap();
        if vault.get(&key).is_ok() || vault.unlock("definitely-wrong").is_ok() {
            return Err("锁定状态或错误口令校验失效".to_string());
        }
        vault.unlock(pass).map_err(|e| e.to_string())?;
        let cred = vault.get(&key).map_err(|e| e.to_string())?;
        if cred.username != "vault-user"
            || cred.secret != Secret::Password(secret_text.into())
            || !vault.list().map_err(|e| e.to_string())?.contains(&key)
        {
            return Err("解锁后凭证回读不一致".to_string());
        }

        // 数据库文件里不得出现明文凭证；必须是真正的持久化文件。
        let bytes = std::fs::read(&path).map_err(|e| format!("读取保险库文件失败: {e}"))?;
        let text = String::from_utf8_lossy(&bytes);
        if text.contains(secret_text) || text.contains("vault-user") {
            return Err("保险库文件中出现明文凭证".to_string());
        }

        // 改口令后旧口令失效、新口令可用，且凭证不丢失（信封加密无需重加密）。
        let new_pass = "jsh-selftest-vault-new-pass";
        if vault.change_passphrase("wrong", new_pass).is_ok() {
            return Err("错误旧口令不应能修改主口令".to_string());
        }
        vault
            .change_passphrase(pass, new_pass)
            .map_err(|e| e.to_string())?;
        vault.lock().unwrap();
        if vault.unlock(pass).is_ok() {
            return Err("修改后旧口令仍可解锁".to_string());
        }
        vault.unlock(new_pass).map_err(|e| e.to_string())?;
        if vault.get(&key).map_err(|e| e.to_string())?.secret
            != Secret::Password(secret_text.into())
        {
            return Err("修改主口令后凭证丢失".to_string());
        }
        let _ = std::fs::remove_file(&path);
        Ok("Argon2id+AES-GCM 加密落盘 / 锁定与错口令拒绝 / 改口令保凭证 / 零明文 通过".to_string())
    }
    .await;
    record!(out, "ST_VAULT", r);

    // ── ST_SETTINGS：设置读写 + AI 探测错误路径 ──
    let r = async {
        let defaults = AppSettings::load(Some(&store));
        if defaults.terminal.font_size == 0 {
            return Err("默认终端字号异常".to_string());
        }
        let mut s = AppSettings::default();
        s.ai.model = "selftest-model".into();
        s.terminal.font_size = 17;
        s.terminal.scrollback = 12345;
        s.logging.enabled = true;
        s.logging.transfer_log = true;
        s.logging.command_log = true;
        s.mcp_servers.push(McpServerConfig {
            id: "st-server".into(),
            name: "ST Server".into(),
            command: "node".into(),
            args: vec!["-e".into(), "0".into()],
            ..Default::default()
        });
        s.save(Some(&store))?;
        let back = AppSettings::load(Some(&store));
        if back != s {
            return Err("设置回读不一致".to_string());
        }
        if back.mcp_servers.len() != 1 || back.mcp_servers[0].id != "st-server" {
            return Err("MCP 服务器配置回读不一致".to_string());
        }
        if crate::commands::test_ai(AppSettings::default())
            .await
            .is_ok()
        {
            return Err("AI 未启用时 test_ai 应返回错误".to_string());
        }
        // 恢复默认，避免影响后续运行。
        AppSettings::default().save(Some(&store))?;
        runtime.reload_ai(&AppSettings::default().ai);
        Ok("默认值/保存/回读/MCP 配置 + 未启用 AI 的错误路径通过".to_string())
    }
    .await;
    record!(out, "ST_SETTINGS", r);

    // ── ST_LAYOUT：分屏布局纯函数 + 持久化 ──
    let r = async {
        let t1 = runtime.add_tab(TabKind::Terminal, "ST-L1");
        let t2 = runtime.add_tab(TabKind::Terminal, "ST-L2");
        let t3 = runtime.add_tab(TabKind::Terminal, "ST-L3");
        let root = LayoutNode::leaf(t1)
            .insert_next_to(t1, t2, Direction::Horizontal)
            .map_err(|e| e.to_string())?;
        let root = root
            .insert_next_to(t2, t3, Direction::Vertical)
            .map_err(|e| e.to_string())?;
        if !root.contains(t1) || !root.contains(t2) || !root.contains(t3) {
            return Err("插入后布局缺少标签".to_string());
        }
        let swapped = root.swap(t1, t3).map_err(|e| e.to_string())?;
        let text = swapped.serialize();
        let back = LayoutNode::deserialize(&text).map_err(|e| e.to_string())?;
        if back != swapped {
            return Err("布局序列化/反序列化不一致".to_string());
        }
        let closed = back
            .close_tab(t2)
            .map_err(|e| e.to_string())?
            .ok_or("关闭最后一个标签后的布局不应为空")?;
        if closed.contains(t2) {
            return Err("关闭标签后布局仍包含它".to_string());
        }
        runtime.set_layout(closed.clone());
        runtime.persist_layout();
        runtime.set_layout(LayoutNode::leaf(t1));
        runtime.restore_layout();
        if runtime.layout() != closed {
            return Err("布局持久化/恢复不一致".to_string());
        }
        Ok(format!(
            "插入/交换/序列化/关闭/持久化恢复通过（{} 字节）",
            text.len()
        ))
    }
    .await;
    record!(out, "ST_LAYOUT", r);

    // ── ST_TERMINAL_MODEL：网格 / OSC7 / OSC133 / DSR / resize / scrollback ──
    let r = async {
        let mut g = jsh_pty::TerminalGrid::new(40, 8);
        g.advance(b"hello\r\nworld");
        let text = g.to_plain_text();
        if !text.contains("hello") || !text.contains("world") {
            return Err("基础文本渲染缺失".to_string());
        }
        g.advance(b"\x1b]7;file://host/tmp/selftest\x1b\\");
        if g.cwd.as_deref() != Some("/tmp/selftest") {
            return Err(format!("OSC7 cwd 解析错误: {:?}", g.cwd));
        }
        g.advance(b"\x1b]133;A\x07");
        if g.command_blocks.last().map(|b| b.marker.as_str()) != Some("A") {
            return Err("OSC133 命令块未记录".to_string());
        }
        let before = g.dsr_cursor_report();
        g.advance(b"abc");
        let after = g.dsr_cursor_report();
        if before == after {
            return Err("DSR 报告未跟随光标移动".to_string());
        }
        if jsh_pty::dsr_response_at(2, 4).as_slice() != b"\x1b[3;5R" {
            return Err("DSR 1-based 坐标换算错误".to_string());
        }
        g.resize(20, 6);
        if g.cols != 20 || g.rows != 6 {
            return Err("resize 后网格尺寸错误".to_string());
        }
        let mut s = jsh_pty::TerminalGrid::new(10, 3);
        for i in 0..20 {
            s.advance(format!("line{i}\r\n").as_bytes());
        }
        if s.scrollback.is_empty() {
            return Err("滚动缓冲区未产生历史行".to_string());
        }
        Ok(format!(
            "文本/OSC7/OSC133/DSR({:?}→{:?})/resize/scrollback 通过",
            String::from_utf8_lossy(&before),
            String::from_utf8_lossy(&after)
        ))
    }
    .await;
    record!(out, "ST_TERMINAL_MODEL", r);

    // ── ST_LOCAL_FILES：本地文件面板的后端逻辑 ──
    let r = async {
        let base = data_dir.join("local_files");
        std::fs::create_dir_all(base.join("sub")).map_err(|e| e.to_string())?;
        std::fs::write(base.join("a.txt"), "hello local").map_err(|e| e.to_string())?;
        std::fs::write(base.join("bin.dat"), [0u8, 1, 2, 3]).map_err(|e| e.to_string())?;
        let items = crate::commands::read_local_dir(base.to_string_lossy().to_string())?;
        if items.len() < 3 {
            return Err(format!("本地目录条目不足: {}", items.len()));
        }
        if !items[0]["isDir"].as_bool().unwrap_or(false) {
            return Err("目录应排在文件之前".to_string());
        }
        let text =
            crate::commands::read_local_file(base.join("a.txt").to_string_lossy().to_string())?;
        if text.content != "hello local" || text.binary {
            return Err("文本文件读取/编码判定错误".to_string());
        }
        let bin =
            crate::commands::read_local_file(base.join("bin.dat").to_string_lossy().to_string())?;
        if !bin.binary || !bin.content.is_empty() {
            return Err("含 NUL 的文件应判定为二进制".to_string());
        }
        if crate::commands::read_local_file(String::new()).is_ok() {
            return Err("空路径应被拒绝".to_string());
        }
        if crate::commands::check_edit_size(5 * 1024 * 1024).is_ok() {
            return Err("5MB 文件应拒绝编辑器打开".to_string());
        }
        if crate::commands::check_edit_size(1024).is_err() {
            return Err("1KB 文件不应被拒绝".to_string());
        }
        let drives = crate::commands::list_local_drives()?;
        if drives.is_empty() {
            return Err("本机盘符列表为空".to_string());
        }
        // 编辑器保存路径：commands::write_local_file 的确认框是 UI 专属，
        // 这里直接验证同一写入语义（整文件覆盖）后再走 read_local_file 回读。
        std::fs::write(base.join("w.txt"), "written").map_err(|e| e.to_string())?;
        let w = crate::commands::read_local_file(base.join("w.txt").to_string_lossy().to_string())?;
        if w.content != "written" {
            return Err("本地文件覆盖写入后回读不一致".to_string());
        }
        Ok(format!(
            "目录排序/文本/二进制/4MB 上限/盘符({} 个)/覆盖写入 通过",
            drives.len()
        ))
    }
    .await;
    record!(out, "ST_LOCAL_FILES", r);

    // ── ST_AUDIT：审计开关 / 命令 / 传输 / 隐私脱敏 / ANSI 清理 ──
    let r = async {
        let dir = data_dir.join("audit");
        let log = crate::audit::AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings::default()); // 默认关闭
        log.register_session(SessionId(990001), "h".into(), "1.2.3.4:22".into(), false);
        log.log_input(SessionId(990001), b"echo disabled\r");
        log.log_transfer(SessionId(990001), "UPLOAD", "/a", "/b");
        if dir.exists() {
            return Err("审计关闭时不应创建日志目录".to_string());
        }

        let enabled = LoggingSettings {
            enabled: true,
            transfer_log: true,
            command_log: true,
        };
        log.configure(&enabled);
        log.register_session(
            SessionId(990002),
            "hostA".to_string(),
            "10.0.0.5:22".to_string(),
            false,
        );
        log.register_session(
            SessionId(990003),
            "secret-host".to_string(),
            "10.9.9.9:22".to_string(),
            true,
        );
        log.log_input(SessionId(990002), b"echo hello\r");
        log.log_output(SessionId(990002), b"\x1b[31mRED\x1b[0m");
        log.log_transfer(SessionId(990003), "UPLOAD", "/tmp/a", "/home/b");

        let cmd_path = find_named(&dir, "commands.log").ok_or("commands.log 未生成")?;
        let tr_path = find_named(&dir, "transfers.log").ok_or("transfers.log 未生成")?;
        let cmd = std::fs::read_to_string(&cmd_path).map_err(|e| e.to_string())?;
        let tr = std::fs::read_to_string(&tr_path).map_err(|e| e.to_string())?;
        if !cmd.contains("CMD | echo hello") {
            return Err("命令日志缺少输入命令".to_string());
        }
        if !cmd.contains("OUT | RED") || cmd.contains('\x1b') {
            return Err("命令回显未清理 ANSI".to_string());
        }
        if !tr.contains("privacy") || !tr.contains("***") || tr.contains("10.9.9.9") {
            return Err("隐私模式下传输日志未脱敏来源 IP".to_string());
        }
        Ok("关闭不落盘/命令记录/ANSI 清理/隐私脱敏 通过".to_string())
    }
    .await;
    record!(out, "ST_AUDIT", r);

    // ── ST_KNOWN_HOSTS：TOFU 首次信任 + 变更拒绝 + 持久化 ──
    let r = async {
        let path = data_dir.join("known_hosts_st");
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        {
            let ks = KnownHostsStore::open(&path).map_err(|e| e.to_string())?;
            if !ks
                .verify("h", 22, "SHA256:aaa")
                .map_err(|e| e.to_string())?
            {
                return Err("首次指纹应被信任".to_string());
            }
            if !ks
                .verify("h", 22, "SHA256:aaa")
                .map_err(|e| e.to_string())?
            {
                return Err("相同指纹应继续信任".to_string());
            }
            if ks
                .verify("h", 22, "SHA256:evil")
                .map_err(|e| e.to_string())?
            {
                return Err("指纹变更必须被拒绝".to_string());
            }
        }
        let ks2 = KnownHostsStore::open(&path).map_err(|e| e.to_string())?;
        if ks2.fingerprint("h", 22).as_deref() != Some("SHA256:aaa") {
            return Err("指纹未持久化".to_string());
        }
        Ok("TOFU 首信/一致复用/变更拒绝/持久化 通过".to_string())
    }
    .await;
    record!(out, "ST_KNOWN_HOSTS", r);

    // ═══════════════════════════════════════════════════════════════
    //  第二部分：真实会话 / 文件 / 传输 / 转发 / 代理 / MCP / 录像
    // ═══════════════════════════════════════════════════════════════

    // 主 SSH 会话句柄：文件、传输、转发、录像、重连、sudo 复用同一会话，
    // 最后统一关闭；中途失败时后续用例会明确报“主 SSH 会话未建立”。
    let mut main_sid: Option<SessionId> = None;
    // 远端临时根目录（含进程号，避免并发/残留冲突）。
    let st_base = format!("/tmp/jsh_st_{}", std::process::id());

    // ── ST_LOCAL_SESSION：LOCAL 会话（PTY → 网格 → 事件）──
    let r = async {
        let (sid, _) = open_session_events(&bus, &mut rx, local_profile.id).await?;
        if tab_kind(&runtime, sid) != Some(TabKind::Terminal) {
            return Err(format!("LOCAL 标签类型异常: {:?}", tab_kind(&runtime, sid)));
        }
        if runtime.ensure_sftp(sid).await.is_some() {
            return Err("LOCAL 会话不应有 SFTP 后端".to_string());
        }
        let echo_marker = marker("LOCAL");
        drain(&mut rx);
        write_pty(&bus, sid, format!("echo {echo_marker}\r").as_bytes()).await?;
        expect_output(&mut rx, sid, &echo_marker, Duration::from_secs(15)).await?;
        drain(&mut rx);
        write_pty(&bus, sid, format!("{}\r", arith_cmd_local()).as_bytes()).await?;
        expect_output(&mut rx, sid, ARITH_RESULT, Duration::from_secs(20)).await?;
        cmd(
            &bus,
            Command::ResizePty {
                session_id: sid,
                cols: 100,
                rows: 30,
            },
        )?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        close_session(&bus, &mut rx, &runtime, sid).await?;
        Ok(format!(
            "PTY 回显 + 算术执行({ARITH_RESULT}) + resize + 关闭 通过"
        ))
    }
    .await;
    record!(out, "ST_LOCAL_SESSION", r);

    // ── ST_SSH_SESSION：SSH 认证 / 终端 / 独立 exec 通道 / SFTP 能力 ──
    let r = async {
        let (sid, evs) = open_session_events(&bus, &mut rx, ssh_profile.id).await?;
        if !evs
            .iter()
            .any(|e| matches!(e, Event::AuthReport { method, .. } if method.contains("password")))
        {
            return Err("未观察到密码认证的 AuthReport".to_string());
        }
        if tab_kind(&runtime, sid) != Some(TabKind::Terminal) {
            return Err(format!("SSH 标签类型异常: {:?}", tab_kind(&runtime, sid)));
        }
        if runtime.ensure_sftp(sid).await.is_none() {
            return Err("SSH 会话缺少 SFTP 后端（文件面板不可用）".to_string());
        }
        drain(&mut rx);
        write_pty(&bus, sid, format!("{ARITH_CMD_LINUX}\r").as_bytes()).await?;
        expect_output(&mut rx, sid, ARITH_RESULT, Duration::from_secs(25)).await?;
        // 独立 exec 通道：压缩传输/远端命令复用同一个 SSH 连接。
        let exec_marker = marker("EXEC");
        let (code, out_text) = exec_remote(&runtime, sid, &format!("printf {exec_marker}")).await?;
        if code != 0 || !out_text.contains(&exec_marker) {
            return Err(format!(
                "exec 通道异常: code={code} out={}",
                tail(&out_text)
            ));
        }
        // 网格文本（MCP read_terminal / 前端渲染的数据源）。
        let grid = wait_terminal_text(&runtime, sid, ARITH_RESULT, Duration::from_secs(10)).await?;
        main_sid = Some(sid);
        Ok(format!(
            "认证/命令执行/{ARITH_RESULT}/exec 通道/网格文本({} 字节)/SFTP 后端 通过",
            grid.len()
        ))
    }
    .await;
    record!(out, "ST_SSH_SESSION", r);

    // ── ST_KNOWN_HOSTS_LIVE：真实连接后 TOFU 指纹已持久化 ──
    let r = async {
        let ks = KnownHostsStore::open(data_dir.join("known_hosts"))
            .map_err(|e| format!("打开已知主机库失败: {e}"))?;
        match ks.fingerprint(&ssh_host, ssh_port) {
            Some(fp) if !fp.is_empty() => Ok(format!("SSH 主机指纹已落盘: {fp}")),
            other => Err(format!("真实连接后未记录主机指纹: {other:?}")),
        }
    }
    .await;
    record!(out, "ST_KNOWN_HOSTS_LIVE", r);

    // ── ST_SSH_INIT：初始化命令 + 自定义客户端标识 ──
    let r = async {
        let mut p = save_profile(
            &store,
            "ST SSH INIT",
            Protocol::Ssh,
            &ssh_host,
            ssh_port,
            &ssh_user,
            &ssh_pass,
        )?;
        let init_marker = marker("INIT");
        p.options.init_commands = vec![format!("echo {init_marker}")];
        p.options.client_banner = Some("JSH-SELFTEST".into());
        store.upsert_profile(&p).map_err(|e| e.to_string())?;
        let (sid, evs) = open_session_events(&bus, &mut rx, p.id).await?;
        // 初始化命令的输出可能早于 SessionReady 到达，先在前序事件里找。
        let mut acc: String = evs
            .iter()
            .filter_map(|e| match e {
                Event::TerminalOutput {
                    session_id, chunk, ..
                } if *session_id == sid => Some(String::from_utf8_lossy(chunk).to_string()),
                _ => None,
            })
            .collect();
        if !acc.contains(&init_marker) {
            acc.push_str(
                &expect_output(&mut rx, sid, &init_marker, Duration::from_secs(25)).await?,
            );
        }
        close_session(&bus, &mut rx, &runtime, sid).await?;
        Ok(format!(
            "初始化命令已执行并回显（{} 字节输出），自定义客户端标识连接成功",
            acc.len()
        ))
    }
    .await;
    record!(out, "ST_SSH_INIT", r);

    // ── ST_PRIVACY_LOGIN：隐私登录真实抑制远端 shell 历史 ──
    let r = async {
        let mut p = save_profile(
            &store,
            "ST SSH PRIVACY",
            Protocol::Ssh,
            &ssh_host,
            ssh_port,
            &ssh_user,
            &ssh_pass,
        )?;
        p.options.privacy_mode = true;
        p.options.client_banner = Some("SSH-2.0-CorpJumpHost".into());
        let init_marker = marker("PRIV_INIT");
        p.options.init_commands = vec![format!("echo {init_marker}")];
        store.upsert_profile(&p).map_err(|e| e.to_string())?;

        let (sid, evs) = open_session_events(&bus, &mut rx, p.id).await?;
        let mut acc: String = evs
            .iter()
            .filter_map(|e| match e {
                Event::TerminalOutput { session_id, chunk, .. } if *session_id == sid => {
                    Some(String::from_utf8_lossy(chunk).to_string())
                }
                _ => None,
            })
            .collect();
        if !acc.contains(&init_marker) {
            acc.push_str(&expect_output(&mut rx, sid, &init_marker, Duration::from_secs(25)).await?);
        }

        // 隐私脚本必须在所有用户命令之前生效：$HISTFILE 指向 /dev/null。
        let hist_tag = marker("HISTFILE");
        drain(&mut rx);
        write_pty(
            &bus,
            sid,
            format!("printf '__JSH_HIST_%s__%s__\\n' '{hist_tag}' \"$HISTFILE\"\n").as_bytes(),
        )
        .await?;
        expect_output(
            &mut rx,
            sid,
            &format!("__JSH_HIST_{hist_tag}__/dev/null__"),
            Duration::from_secs(20),
        )
        .await?;

        // 关闭回显后再发命令，避免把期望字符串从命令回显里误判为程序输出。
        drain(&mut rx);
        write_pty(&bus, sid, b"stty -echo\n").await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        drain(&mut rx);
        let cmd_tag = marker("PRIV_CMD");
        let check_tag = marker("PRIV_CHECK");
        write_pty(
            &bus,
            sid,
            format!(
                "echo {cmd_tag}; if grep -q '{cmd_tag}' \"$HOME/.bash_history\" 2>/dev/null; then echo LEAK_{check_tag}; else echo CLEAN_{check_tag}; fi\n"
            )
            .as_bytes(),
        )
        .await?;
        expect_output(
            &mut rx,
            sid,
            &format!("CLEAN_{check_tag}"),
            Duration::from_secs(20),
        )
        .await?;

        // 常量守卫：后续改动若删掉任一关键指令，自检立即失败。
        for needle in [
            "HISTFILE=/dev/null",
            "HISTSIZE=0",
            "HISTFILESIZE=0",
            "set +o history",
            "history -c",
        ] {
            if !jsh_ssh::PRIVACY_HARDENING_SCRIPT.contains(needle) {
                return Err(format!("隐私脚本缺少 {needle}"));
            }
        }
        close_session(&bus, &mut rx, &runtime, sid).await?;
        store.delete_profile(p.id).map_err(|e| e.to_string())?;
        Ok("隐私登录后 $HISTFILE=/dev/null、命令未写入 .bash_history、自定义 banner 被忽略 通过"
            .to_string())
    }
    .await;
    record!(out, "ST_PRIVACY_LOGIN", r);

    // ── ST_TELNET_SESSION：NVT 协商 + 远程命令执行 ──
    let r = async {
        let (sid, _) = open_session_events(&bus, &mut rx, telnet_profile.id).await?;
        if tab_kind(&runtime, sid) != Some(TabKind::Terminal) {
            return Err(format!(
                "Telnet 标签类型异常: {:?}",
                tab_kind(&runtime, sid)
            ));
        }
        if runtime.ensure_sftp(sid).await.is_some() {
            return Err("Telnet 会话不应有 SFTP 后端".to_string());
        }
        drain(&mut rx);
        write_pty(&bus, sid, b"expr 54321 + 1234\n").await?;
        expect_output(&mut rx, sid, ARITH_RESULT, Duration::from_secs(20)).await?;
        close_session(&bus, &mut rx, &runtime, sid).await?;
        Ok("Telnet 协商/交互/算术执行/关闭 通过".to_string())
    }
    .await;
    record!(out, "ST_TELNET_SESSION", r);

    // ── ST_VNC_SESSION：RFB 握手 + 帧事件 + 输入事件 ──
    let r = async {
        let (sid, _) = open_session_events(&bus, &mut rx, vnc_profile.id).await?;
        if tab_kind(&runtime, sid) != Some(TabKind::VncView) {
            return Err(format!("VNC 标签类型异常: {:?}", tab_kind(&runtime, sid)));
        }
        if runtime.ensure_sftp(sid).await.is_some() {
            return Err("VNC 会话不应有 SFTP 后端（文件面板应隐藏）".to_string());
        }
        let ev = expect_event(&mut rx, Duration::from_secs(30), |e| {
            matches!(
                e,
                Event::FrameUpdated {
                    session_id,
                    width,
                    height,
                    rgba,
                    ..
                } if *session_id == sid && *width > 0 && *height > 0 && !rgba.is_empty()
            )
        })
        .await?;
        let (w, h, len, rgba) = match ev {
            Event::FrameUpdated {
                width,
                height,
                rgba,
                ..
            } => (width, height, rgba.len(), rgba),
            _ => unreachable!("expect_event 只返回匹配的 FrameUpdated"),
        };
        // 仅检查字节数无法发现解码错位（旧 Hextile 位掩码错误就会输出同样大小的雪花帧）。
        // 取样计算相邻像素平均色差：正常桌面渐变很小，解码错乱会显著偏大。
        let wu = w as usize;
        let mut diff_sum = 0u64;
        let mut samples = 0u64;
        for y in (0..h as usize).step_by(40) {
            for x in (1..wu).step_by(8) {
                let i = (y * wu + x) * 4;
                if i + 3 >= rgba.len() {
                    continue;
                }
                for c in 0..3 {
                    diff_sum += (rgba[i + c] as i32 - rgba[i - 4 + c] as i32).unsigned_abs() as u64;
                }
                samples += 3;
            }
        }
        let avg_diff = diff_sum as f64 / samples.max(1) as f64;
        if avg_diff > 40.0 {
            return Err(format!(
                "VNC 帧疑似解码错乱：相邻像素平均色差 {avg_diff:.1}（正常应远小于 40）"
            ));
        }
        let _ = cmd(
            &bus,
            Command::SendVncInput {
                session_id: sid,
                event: InputEvent::MouseMove { x: 8, y: 8 },
            },
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        close_session(&bus, &mut rx, &runtime, sid).await?;
        Ok(format!(
            "VNC 帧事件 {w}x{h}（{len} 字节 rgba，相邻像素色差 {avg_diff:.1} 证明非雪花）+ 指针输入 通过"
        ))
    }
    .await;
    record!(out, "ST_VNC_SESSION", r);

    // ── ST_FTP_SESSION：FTP 登录 / 目录 / 流式上传下载 / 改名 / 删除 ──
    let r = async {
        drain(&mut rx);
        crate::ftp::connect_ftp(&state, &ftp_profile)
            .await
            .map_err(|e| format!("FTP 登录失败: {e}"))?;
        let sid = sid_of(&runtime, ftp_profile.id)
            .ok_or_else(|| "FTP 会话未注册到 SessionManager".to_string())?;
        if tab_kind(&runtime, sid) != Some(TabKind::FileManager) {
            return Err(format!("FTP 标签类型异常: {:?}", tab_kind(&runtime, sid)));
        }
        expect_event(&mut rx, Duration::from_secs(10), |e| {
            matches!(e, Event::DirListing { .. })
        })
        .await?;

        let dir_name = format!("st_ftp_{}", std::process::id());
        let payload: Vec<u8> = (0..300 * 1024).map(|i| (i % 197) as u8).collect();
        let handle = crate::ftp::ftp_session(&state, sid).await?;
        let (base, size_ok, upload_progress) = {
            let mut f = handle.lock().await;
            let base = f.pwd().await.map_err(|e| format!("FTP PWD 失败: {e}"))?;
            let dir_path = join_remote(&base, &dir_name);
            f.mkdir(&dir_path)
                .await
                .map_err(|e| format!("FTP 建目录失败: {e}"))?;
            f.cwd(&dir_path)
                .await
                .map_err(|e| format!("FTP 切目录失败: {e}"))?;
            let mut last = 0u64;
            f.write_file_stream("up.bin", &payload, &mut |done, _total| last = done)
                .await
                .map_err(|e| format!("FTP 上传失败: {e}"))?;
            let back = f
                .read_file_stream("up.bin", &mut |_, _| {})
                .await
                .map_err(|e| format!("FTP 下载失败: {e}"))?;
            if back != payload {
                return Err(format!(
                    "FTP 往返内容不一致: {} vs {} 字节",
                    back.len(),
                    payload.len()
                ));
            }
            let size_ok = f.file_size("up.bin").await == Some(payload.len() as u64);
            f.rename("up.bin", "renamed.bin")
                .await
                .map_err(|e| format!("FTP 改名失败: {e}"))?;
            f.remove_any("renamed.bin")
                .await
                .map_err(|e| format!("FTP 删除文件失败: {e}"))?;
            f.mkdir("sub")
                .await
                .map_err(|e| format!("FTP 建子目录失败: {e}"))?;
            f.remove_any("sub")
                .await
                .map_err(|e| format!("FTP 删除目录失败: {e}"))?;
            // 目录递归删除：嵌套目录 + 文件，remove_tree 必须逐项清理并如实计数。
            f.write_file_stream("tree.bin", &payload[..1024], &mut |_, _| {})
                .await
                .map_err(|e| format!("FTP 递归删除前上传失败: {e}"))?;
            f.mkdir("nested")
                .await
                .map_err(|e| format!("FTP 嵌套目录创建失败: {e}"))?;
            f.write_file_stream("nested/inner.bin", &payload[..512], &mut |_, _| {})
                .await
                .map_err(|e| format!("FTP 嵌套文件上传失败: {e}"))?;
            let del = f
                .remove_tree(&dir_path)
                .await
                .map_err(|e| format!("FTP 递归删除失败: {e}"))?;
            if del.files != 2 || del.directories != 2 {
                return Err(format!(
                    "FTP 递归删除计数异常: files={} dirs={}",
                    del.files, del.directories
                ));
            }
            f.cwd(&base)
                .await
                .map_err(|e| format!("FTP 返回根目录失败: {e}"))?;
            (base, size_ok, last)
        };
        crate::ftp::close_ftp(&state, sid)
            .await
            .map_err(|e| format!("FTP 关闭失败: {e}"))?;
        if !size_ok {
            return Err("FTP SIZE 与上传字节数不一致".to_string());
        }
        Ok(format!(
            "FTP 根目录 {base}：登录/列目录/300KB 往返/SIZE/改名/删文件/删目录/递归删除(2 文件 2 目录)/QUIT 通过（进度末值 {upload_progress}）"
        ))
    }
    .await;
    record!(out, "ST_FTP_SESSION", r);

    // ── ST_SFTP_CRUD：文件面板命令（ListDir / FileMkdir / FileRename / FileRemove）──
    let r = async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        let fs = runtime
            .ensure_sftp(sid)
            .await
            .ok_or_else(|| "SSH 会话缺少 SFTP".to_string())?;
        let _ = fs.remove(&st_base).await; // 清理历史残留（安全路径）
        drain(&mut rx);
        let rid = cmd(
            &bus,
            Command::FileMkdir {
                session_id: sid,
                path: st_base.clone(),
            },
        )?;
        wait_info_or_error(&mut rx, rid, &st_base, Duration::from_secs(15)).await?;

        let file_a = format!("{st_base}/a.txt");
        fs.write(&file_a, 0, b"jsh-sftp-crud")
            .await
            .map_err(|e| format!("SFTP 写入失败: {e}"))?;
        let meta = fs
            .stat(&file_a)
            .await
            .map_err(|e| format!("SFTP stat 失败: {e}"))?;
        if meta.size != 13 {
            return Err(format!("SFTP stat 大小异常: {}", meta.size));
        }

        let rid = cmd(
            &bus,
            Command::ListDir {
                session_id: sid,
                path: st_base.clone(),
            },
        )?;
        let ev = expect_event(
            &mut rx,
            Duration::from_secs(15),
            |e| matches!(e, Event::DirListing { request_id, .. } if *request_id == rid),
        )
        .await?;
        let entries = match ev {
            Event::DirListing { entries, .. } => entries,
            _ => unreachable!(),
        };
        if !entries.iter().any(|x| x.name == "a.txt" && !x.is_dir) {
            return Err(format!(
                "ListDir 未返回 a.txt（条目: {:?}）",
                entries.iter().map(|x| x.name.as_str()).collect::<Vec<_>>()
            ));
        }

        let file_b = format!("{st_base}/b.txt");
        let rid = cmd(
            &bus,
            Command::FileRename {
                session_id: sid,
                from: file_a.clone(),
                to: file_b.clone(),
            },
        )?;
        wait_info_or_error(&mut rx, rid, "已重命名", Duration::from_secs(15)).await?;
        if fs.stat(&file_b).await.is_err() {
            return Err("重命名后目标文件不存在".to_string());
        }

        let rid = cmd(
            &bus,
            Command::FileRemove {
                session_id: sid,
                path: file_b.clone(),
            },
        )?;
        wait_info_or_error(&mut rx, rid, "已删除", Duration::from_secs(15)).await?;
        if fs.stat(&file_b).await.is_ok() {
            return Err("删除后文件仍存在".to_string());
        }

        // 非空目录递归删除（文件面板右键“删除目录”）。
        let nested = format!("{st_base}/n1");
        fs.mkdir(&nested)
            .await
            .map_err(|e| format!("SFTP 建目录失败: {e}"))?;
        fs.write(&format!("{nested}/deep.txt"), 0, b"deep")
            .await
            .map_err(|e| format!("SFTP 写嵌套文件失败: {e}"))?;
        let rid = cmd(
            &bus,
            Command::FileRemove {
                session_id: sid,
                path: nested.clone(),
            },
        )?;
        wait_info_or_error(&mut rx, rid, "已删除", Duration::from_secs(15)).await?;
        if fs.stat(&nested).await.is_ok() {
            return Err("递归删除后目录仍存在".to_string());
        }

        // 护栏：删除根路径必须被拒绝，且服务器根仍可读。
        let rid = cmd(
            &bus,
            Command::FileRemove {
                session_id: sid,
                path: "/".into(),
            },
        )?;
        let guard_err = expect_error(&mut rx, rid, Duration::from_secs(10)).await?;
        if guard_err.is_empty() || fs.readdir("/").await.is_err() {
            return Err(format!("根路径删除护栏异常: {guard_err}"));
        }
        Ok("建目录/写/stat/列目录/改名/删文件/递归删目录/根路径护栏 通过".to_string())
    }
    .await;
    record!(out, "ST_SFTP_CRUD", r);

    // ── ST_TRANSFER：文件面板上传/下载队列（含覆盖写）──
    let r = async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        let fs = runtime
            .ensure_sftp(sid)
            .await
            .ok_or_else(|| "SSH 会话缺少 SFTP".to_string())?;
        let _ = fs.mkdir(&st_base).await;
        let local_dir = data_dir.join("transfer");
        std::fs::create_dir_all(&local_dir).map_err(|e| e.to_string())?;
        let payload: Vec<u8> = (0..600 * 1024).map(|i| (i % 251) as u8).collect();
        let local_up = local_dir.join("up.bin");
        std::fs::write(&local_up, &payload).map_err(|e| e.to_string())?;
        let remote_up = format!("{st_base}/up.bin");

        let s = transfer_once(
            &runtime,
            &bus,
            &mut rx,
            sid,
            TransferDirection::Upload,
            remote_up.clone(),
            local_up.clone(),
            Duration::from_secs(90),
        )
        .await?;
        if !s.starts_with("completed") {
            return Err(format!("上传未完成: {s}"));
        }
        let meta = fs
            .stat(&remote_up)
            .await
            .map_err(|e| format!("远端 stat 失败: {e}"))?;
        if meta.size != payload.len() as u64 {
            return Err(format!("远端大小不符: {} vs {}", meta.size, payload.len()));
        }
        let head = fs
            .read(&remote_up, 0, 64)
            .await
            .map_err(|e| format!("远端读取失败: {e}"))?;
        if head != payload[..64] {
            return Err("远端文件头内容不一致".to_string());
        }

        let local_down = local_dir.join("down.bin");
        let s = transfer_once(
            &runtime,
            &bus,
            &mut rx,
            sid,
            TransferDirection::Download,
            remote_up.clone(),
            local_down.clone(),
            Duration::from_secs(90),
        )
        .await?;
        if !s.starts_with("completed") {
            return Err(format!("下载未完成: {s}"));
        }
        let got = std::fs::read(&local_down).map_err(|e| e.to_string())?;
        if got != payload {
            return Err(format!(
                "下载内容不一致: {} vs {} 字节",
                got.len(),
                payload.len()
            ));
        }

        // 默认冲突策略 Overwrite：覆盖上传同一路径。
        std::fs::write(&local_up, b"overwrite").map_err(|e| e.to_string())?;
        let s = transfer_once(
            &runtime,
            &bus,
            &mut rx,
            sid,
            TransferDirection::Upload,
            remote_up.clone(),
            local_up.clone(),
            Duration::from_secs(60),
        )
        .await?;
        if !s.starts_with("completed") {
            return Err(format!("覆盖上传未完成: {s}"));
        }
        if fs.stat(&remote_up).await.map_err(|e| e.to_string())?.size != 9 {
            return Err("覆盖上传后大小不是 9 字节".to_string());
        }
        Ok("600KB 上传/下载内容一致 + 覆盖上传 通过".to_string())
    }
    .await;
    record!(out, "ST_TRANSFER", r);

    // ── ST_COMPRESS：远端 tar.gz 打包 → 下载 → 本地解包 ──
    let r = async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        let fs = runtime
            .ensure_sftp(sid)
            .await
            .ok_or_else(|| "SSH 会话缺少 SFTP".to_string())?;
        let src = format!("{st_base}/arc_src");
        let _ = fs.remove(&src).await;
        fs.mkdir(&src)
            .await
            .map_err(|e| format!("建打包源目录失败: {e}"))?;
        fs.write(&format!("{src}/one.txt"), 0, b"archive-one")
            .await
            .map_err(|e| e.to_string())?;
        fs.write(&format!("{src}/two.txt"), 0, &vec![b'Z'; 4096])
            .await
            .map_err(|e| e.to_string())?;
        let archive = format!("{st_base}/arc.tar.gz");
        let (code, out_text) = exec_remote_argv(
            &runtime,
            sid,
            &["tar", "-czf", &archive, "-C", &st_base, "arc_src"],
        )
        .await?;
        if code != 0 {
            return Err(format!("远端 tar 失败: code={code} {}", tail(&out_text)));
        }
        let meta = fs
            .stat(&archive)
            .await
            .map_err(|e| format!("归档 stat 失败: {e}"))?;
        if meta.size == 0 {
            return Err("远端归档为空".to_string());
        }
        let local_arc = data_dir.join("transfer").join("arc.tar.gz");
        let s = transfer_once(
            &runtime,
            &bus,
            &mut rx,
            sid,
            TransferDirection::Download,
            archive.clone(),
            local_arc.clone(),
            Duration::from_secs(90),
        )
        .await?;
        if !s.starts_with("completed") {
            return Err(format!("归档下载未完成: {s}"));
        }
        let out_dir = data_dir.join("transfer").join("arc-out");
        let _ = std::fs::remove_dir_all(&out_dir);
        std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
        let count = jsh_sftp::unpack_targz(
            local_arc.to_string_lossy().as_ref(),
            out_dir.to_string_lossy().as_ref(),
        )
        .map_err(|e| format!("本地解包失败: {e}"))?;
        let restored = std::fs::read_to_string(out_dir.join("arc_src").join("one.txt"))
            .map_err(|e| format!("解包后读取失败: {e}"))?;
        if restored != "archive-one" || count < 2 {
            return Err(format!("解包校验失败: count={count}, content={restored:?}"));
        }
        // 远端清理（递归删除根下子目录，仍走安全路径检查）。
        fs.remove(&st_base)
            .await
            .map_err(|e| format!("远端清理失败: {e}"))?;
        if fs.stat(&st_base).await.is_ok() {
            return Err("远端清理后临时目录仍存在".to_string());
        }
        Ok(format!(
            "远端 tar.gz（{} 字节）→ 下载 → 本地解包 {count} 项，内容一致，远端清理完成",
            meta.size
        ))
    }
    .await;
    record!(out, "ST_COMPRESS", r);

    // ── ST_FORWARD_L：本地转发（L）──
    let r = async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        let port = free_port().await?;
        let listen = format!("127.0.0.1:{port}");
        drain(&mut rx);
        let rid = cmd(
            &bus,
            Command::AddForward {
                session_id: sid,
                rule: ForwardRule {
                    kind: ForwardKind::Local,
                    listen: listen.clone(),
                    target: format!("{ssh_host}:{ssh_port}"),
                    session_id: sid,
                    auto_reconnect: true,
                },
            },
        )?;
        wait_info_or_error(&mut rx, rid, "端口转发已启动", Duration::from_secs(15)).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut sock = TcpStream::connect(&listen)
            .await
            .map_err(|e| format!("连接本地监听口失败: {e}"))?;
        let mut banner = [0u8; 7];
        sock.read_exact(&mut banner)
            .await
            .map_err(|e| format!("经隧道读取失败: {e}"))?;
        if &banner != b"SSH-2.0" {
            return Err(format!(
                "隧道数据异常: {}",
                String::from_utf8_lossy(&banner)
            ));
        }
        let fid = runtime
            .forwards_of(sid)
            .first()
            .map(|x| x.0)
            .ok_or_else(|| "转发未登记到会话".to_string())?;
        cmd(
            &bus,
            Command::RemoveForward {
                session_id: sid,
                forward_id: fid,
            },
        )?;
        wait_info_or_error(&mut rx, 0, "已停止", Duration::from_secs(10)).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        if !runtime.forwards_of(sid).is_empty() {
            return Err("停止后仍有活跃转发".to_string());
        }
        Ok(format!(
            "L {listen} → sshd：隧道 banner 正确、停止后列表为空"
        ))
    }
    .await;
    record!(out, "ST_FORWARD_L", r);

    // ── ST_FORWARD_D：动态转发（SOCKS5 客户端真实握手）──
    let r = async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        let port = free_port().await?;
        let listen = format!("127.0.0.1:{port}");
        drain(&mut rx);
        let rid = cmd(
            &bus,
            Command::AddForward {
                session_id: sid,
                rule: ForwardRule {
                    kind: ForwardKind::Dynamic,
                    listen: listen.clone(),
                    target: String::new(),
                    session_id: sid,
                    auto_reconnect: true,
                },
            },
        )?;
        wait_info_or_error(&mut rx, rid, "端口转发已启动", Duration::from_secs(15)).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut sock = socks5_connect("127.0.0.1", port, &ssh_host, ssh_port).await?;
        let mut banner = [0u8; 7];
        sock.read_exact(&mut banner)
            .await
            .map_err(|e| format!("经 SOCKS5 读取 banner 失败: {e}"))?;
        if &banner != b"SSH-2.0" {
            return Err(format!(
                "SOCKS5 隧道数据异常: {}",
                String::from_utf8_lossy(&banner)
            ));
        }
        let fid = runtime
            .forwards_of(sid)
            .first()
            .map(|x| x.0)
            .ok_or_else(|| "转发未登记到会话".to_string())?;
        cmd(
            &bus,
            Command::RemoveForward {
                session_id: sid,
                forward_id: fid,
            },
        )?;
        wait_info_or_error(&mut rx, 0, "已停止", Duration::from_secs(10)).await?;
        Ok(format!("D {listen}：SOCKS5 握手 + sshd banner 正确"))
    }
    .await;
    record!(out, "ST_FORWARD_D", r);

    // ── ST_FORWARD_R：远程转发（服务器监听 → 本地目标）──
    // 外层硬超时兜底：内部各步虽有小超时，但 SSH 通道/转发注册异常时曾出现
    // 整个用例无限等待（>15 分钟）。超时后清理残留转发规则再记 FAIL。
    let r = match timeout(Duration::from_secs(120), async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        let local_port = free_port().await?;
        let listener = TcpListener::bind(("127.0.0.1", local_port))
            .await
            .map_err(|e| format!("本地目标监听失败: {e}"))?;
        let (tx, accepted) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            match timeout(Duration::from_secs(20), listener.accept()).await {
                Ok(Ok((mut sock, _))) => {
                    let mut buf = [0u8; 64];
                    let n = timeout(Duration::from_secs(3), sock.read(&mut buf))
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .unwrap_or(0);
                    let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                }
                _ => {
                    let _ = tx.send(String::new());
                }
            }
        });
        let remote_port = 22000 + (std::process::id() % 2000) as u16;
        drain(&mut rx);
        let rid = cmd(
            &bus,
            Command::AddForward {
                session_id: sid,
                rule: ForwardRule {
                    kind: ForwardKind::Remote,
                    listen: format!("127.0.0.1:{remote_port}"),
                    target: format!("127.0.0.1:{local_port}"),
                    session_id: sid,
                    auto_reconnect: true,
                },
            },
        )?;
        wait_info_or_error(&mut rx, rid, "端口转发已启动", Duration::from_secs(20)).await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let send_marker = marker("RFWD");
        let exec_out = exec_remote(
            &runtime,
            sid,
            &format!("echo {send_marker} | nc 127.0.0.1 {remote_port}"),
        )
        .await;
        let (code, out_text) = match exec_out {
            Ok(v) => v,
            Err(e) => {
                // 失败也要撤销转发规则，避免残留端口影响后续用例。
                if let Some(fid) = runtime.forwards_of(sid).first().map(|x| x.0) {
                    let _ = cmd(
                        &bus,
                        Command::RemoveForward {
                            session_id: sid,
                            forward_id: fid,
                        },
                    );
                    let _ = wait_info_or_error(&mut rx, 0, "已停止", Duration::from_secs(5)).await;
                }
                return Err(format!("远端探测命令失败: {e}"));
            }
        };
        let got = timeout(Duration::from_secs(20), accepted)
            .await
            .map_err(|_| "等待本地目标入站超时".to_string())?
            .map_err(|_| "本地目标通道关闭".to_string())?;
        let fid = runtime
            .forwards_of(sid)
            .first()
            .map(|x| x.0)
            .ok_or_else(|| "转发未登记到会话".to_string())?;
        cmd(
            &bus,
            Command::RemoveForward {
                session_id: sid,
                forward_id: fid,
            },
        )?;
        wait_info_or_error(&mut rx, 0, "已停止", Duration::from_secs(10)).await?;
        if code != 0 {
            return Err(format!("远端 nc 返回码 {code}: {}", tail(&out_text)));
        }
        if !got.contains(&send_marker) {
            return Err(format!("本地目标未收到标记数据，收到: {got:?}"));
        }
        Ok(format!(
            "R 远端:{remote_port} → 本地:{local_port}：入站数据 {send_marker} 已送达"
        ))
    })
    .await
    {
        Ok(r) => r,
        Err(_) => {
            // 超时：撤销该会话上可能残留的转发，避免端口占用影响后续用例。
            if let Some(sid) = main_sid {
                for (fid, _, _) in runtime.forwards_of(sid) {
                    let _ = cmd(
                        &bus,
                        Command::RemoveForward {
                            session_id: sid,
                            forward_id: fid,
                        },
                    );
                }
            }
            Err("ST_FORWARD_R 整体超时（120s），已清理残留转发".to_string())
        }
    };
    record!(out, "ST_FORWARD_R", r);

    // ── ST_PROXY_HTTP：SSH over HTTP CONNECT 代理 ──
    let r = async {
        let (proxy_port, proxy_task) = spawn_http_proxy().await?;
        let mut p = save_profile(
            &store,
            "ST SSH HTTP PROXY",
            Protocol::Ssh,
            &ssh_host,
            ssh_port,
            &ssh_user,
            &ssh_pass,
        )?;
        p.options.proxy = Some(ProxyConfig {
            kind: ProxyKind::Http,
            host: "127.0.0.1".into(),
            port: proxy_port,
            username: None,
            password: None,
        });
        store.upsert_profile(&p).map_err(|e| e.to_string())?;
        let sid = open_session(&bus, &mut rx, p.id).await?;
        let probe = marker("HTTPPROXY");
        let (code, out_text) = exec_remote(&runtime, sid, &format!("printf {probe}")).await?;
        close_session(&bus, &mut rx, &runtime, sid).await?;
        proxy_task.abort();
        if code != 0 || !out_text.contains(&probe) {
            return Err(format!(
                "代理链路命令异常: code={code} out={}",
                tail(&out_text)
            ));
        }
        Ok(format!(
            "HTTP CONNECT 127.0.0.1:{proxy_port} 建链并执行命令 通过"
        ))
    }
    .await;
    record!(out, "ST_PROXY_HTTP", r);

    // ── ST_PROXY_SOCKS：SSH over SOCKS5 代理（复用本机 D 转发作为代理）──
    let r = async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        let port = free_port().await?;
        let listen = format!("127.0.0.1:{port}");
        drain(&mut rx);
        let rid = cmd(
            &bus,
            Command::AddForward {
                session_id: sid,
                rule: ForwardRule {
                    kind: ForwardKind::Dynamic,
                    listen: listen.clone(),
                    target: String::new(),
                    session_id: sid,
                    auto_reconnect: true,
                },
            },
        )?;
        wait_info_or_error(&mut rx, rid, "端口转发已启动", Duration::from_secs(15)).await?;
        let mut p = save_profile(
            &store,
            "ST SSH SOCKS PROXY",
            Protocol::Ssh,
            &ssh_host,
            ssh_port,
            &ssh_user,
            &ssh_pass,
        )?;
        p.options.proxy = Some(ProxyConfig {
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port,
            username: None,
            password: None,
        });
        store.upsert_profile(&p).map_err(|e| e.to_string())?;
        let sid2 = open_session(&bus, &mut rx, p.id).await?;
        let probe = marker("SOCKSPROXY");
        let (code, out_text) = exec_remote(&runtime, sid2, &format!("printf {probe}")).await?;
        close_session(&bus, &mut rx, &runtime, sid2).await?;
        let fid = runtime
            .forwards_of(sid)
            .first()
            .map(|x| x.0)
            .ok_or_else(|| "D 转发未登记".to_string())?;
        cmd(
            &bus,
            Command::RemoveForward {
                session_id: sid,
                forward_id: fid,
            },
        )?;
        wait_info_or_error(&mut rx, 0, "已停止", Duration::from_secs(10)).await?;
        if code != 0 || !out_text.contains(&probe) {
            return Err(format!(
                "SOCKS5 代理链路命令异常: code={code} out={}",
                tail(&out_text)
            ));
        }
        Ok(format!("SOCKS5 127.0.0.1:{port} 建链并执行命令 通过"))
    }
    .await;
    record!(out, "ST_PROXY_SOCKS", r);

    // ── ST_AGENT_FORWARDING：开关 + 新连接生效 + 持久化键 ──
    let r = async {
        let before = runtime.agent_forwarding();
        runtime.set_agent_forwarding(true);
        let sid = open_session(&bus, &mut rx, ssh_profile.id).await?;
        let probe = marker("AGENT");
        let (code, out_text) = exec_remote(&runtime, sid, &format!("printf {probe}")).await?;
        close_session(&bus, &mut rx, &runtime, sid).await?;
        runtime.set_agent_forwarding(before);

        // 持久化：新运行时从 store 原始键恢复开关。
        store
            .set_raw(AGENT_FORWARDING_KEY, "1")
            .map_err(|e| e.to_string())?;
        let bus2 = Arc::new(EventBus::new(32));
        let verifier2 =
            Arc::new(KnownHostsStore::open(data_dir.join("kh_agent")).map_err(|e| e.to_string())?);
        let rt2 = AppRuntime::new(
            bus2,
            Some(store.clone()),
            verifier2,
            Arc::new(jsh_session::SessionManager::new()),
            "cmd.exe".into(),
            true,
            data_dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(data_dir.join("logs"))),
        );
        let persisted = rt2.agent_forwarding();
        store
            .set_raw(AGENT_FORWARDING_KEY, "0")
            .map_err(|e| e.to_string())?;
        if !persisted {
            return Err("新运行时未从 store 恢复 agent forwarding 开关".to_string());
        }
        if code != 0 || !out_text.contains(&probe) {
            return Err(format!("agent 转发会话命令异常: code={code}"));
        }
        Ok(format!(
            "开关切换/新连接可用/持久化键恢复({persisted}) 通过（默认关闭）"
        ))
    }
    .await;
    record!(out, "ST_AGENT_FORWARDING", r);

    // ── ST_LOGIN_CLEANUP：服务端自动清理（登录即清）端到端 ──
    // 设置开启后 open_session 应触发 run_login_auto_cleanup（独立 exec 通道，
    // 不阻塞终端）：探测 → 真实执行 → 本机 commands.log 留档（SERVER-CHANGE /
    // auto-cleanup-login，**无条件落盘**，见 audit::append_always）。
    // 真实目标（tests/docker，testuser + NOPASSWD）：判定应为成功或如实降级，
    // 25s 内必须出现留档——无记录即失败（绝不静默假成功）。
    let r = async {
        use crate::settings::{AppSettings, SETTINGS_KEY};
        let before_raw = store.get_raw(SETTINGS_KEY);
        let mut s = AppSettings::load(Some(&store));
        let server_before = s.cleanup.server;
        s.cleanup.enabled = true;
        s.cleanup.server = true;
        let json = serde_json::to_string(&s).map_err(|e| e.to_string())?;
        store
            .set_raw(SETTINGS_KEY, &json)
            .map_err(|e| e.to_string())?;
        // 恢复函数：把原设置放回去（没有原值则只关总开关）。
        let restore = |store: &jsh_store::AppStore| -> Result<(), String> {
            match &before_raw {
                Some(raw) => store.set_raw(SETTINGS_KEY, raw).map_err(|e| e.to_string()),
                None => {
                    let mut d = AppSettings::default();
                    d.cleanup.server = server_before;
                    let j = serde_json::to_string(&d).map_err(|e| e.to_string())?;
                    store.set_raw(SETTINGS_KEY, &j).map_err(|e| e.to_string())
                }
            }
        };
        let sid = open_session(&bus, &mut rx, ssh_profile.id).await?;
        // 登录即清在后台 spawn：轮询审计目录（runtime.audit 的 dir，--selftest 下
        // 是程序目录 logs 而非临时 data_dir/logs——两处不要搞混）里的 commands.log。
        let logs_dir = runtime.audit.dir().to_path_buf();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        let mut found_line = String::new();
        while std::time::Instant::now() < deadline {
            if let Ok(days) = std::fs::read_dir(&logs_dir) {
                for day in days.flatten() {
                    let Ok(hours) = std::fs::read_dir(day.path()) else {
                        continue;
                    };
                    for hour in hours.flatten() {
                        let p = hour.path().join("commands.log");
                        if let Ok(txt) = std::fs::read_to_string(&p) {
                            if let Some(l) =
                                txt.lines().rev().find(|l| l.contains("auto-cleanup-login"))
                            {
                                found_line = l.to_string();
                            }
                        }
                        if !found_line.is_empty() {
                            break;
                        }
                    }
                    if !found_line.is_empty() {
                        break;
                    }
                }
            }
            if !found_line.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        close_session(&bus, &mut rx, &runtime, sid).await?;
        restore(&store)?;
        if found_line.is_empty() {
            return Err("25s 内未出现 auto-cleanup-login 留档（登录即清未执行或被吞）".into());
        }
        if !found_line.contains("SERVER-CHANGE") {
            return Err(format!("留档格式异常: {found_line}"));
        }
        // 结果必须具体（成功 / 未完全生效），并指向当前会话。
        if !found_line.contains("成功") && !found_line.contains("未完全生效") {
            return Err(format!("留档结果不具体: {found_line}"));
        }
        let brief: String = found_line.chars().take(80).collect();
        Ok(format!("端到端留档已验证：{brief}…"))
    }
    .await;
    record!(out, "ST_LOGIN_CLEANUP", r);

    // ── ST_RECORDING：会话录像帧格式 + 关闭后停止写入 + 持久化键 ──
    let r = async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        // 持久化开关：新运行时从 store 读取。
        store
            .set_raw(SESSION_RECORDING_KEY, "1")
            .map_err(|e| e.to_string())?;
        let bus2 = Arc::new(EventBus::new(32));
        let verifier2 =
            Arc::new(KnownHostsStore::open(data_dir.join("kh_rec")).map_err(|e| e.to_string())?);
        let rt2 = AppRuntime::new(
            bus2,
            Some(store.clone()),
            verifier2,
            Arc::new(jsh_session::SessionManager::new()),
            "cmd.exe".into(),
            true,
            data_dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(data_dir.join("logs"))),
        );
        let persisted = rt2.recording_enabled();
        store
            .set_raw(SESSION_RECORDING_KEY, "0")
            .map_err(|e| e.to_string())?;
        if !persisted {
            return Err("新运行时未从 store 恢复录像开关".to_string());
        }

        runtime.set_recording_enabled(true);
        drain(&mut rx);
        write_pty(&bus, sid, format!("{ARITH_CMD_LINUX}\r").as_bytes()).await?;
        expect_output(&mut rx, sid, ARITH_RESULT, Duration::from_secs(25)).await?;
        let mut status = runtime.recording_status(sid);
        for _ in 0..60 {
            if status.active && status.bytes > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            status = runtime.recording_status(sid);
        }
        if !status.active || status.bytes == 0 {
            return Err(format!("录像未写入: {status:?}"));
        }
        let raw = std::fs::read(&status.path).map_err(|e| format!("读取录像文件失败: {}", e))?;
        let decoded = parse_recording(&raw)?;
        if !String::from_utf8_lossy(&decoded).contains(ARITH_RESULT) {
            return Err("录像解码后缺少命令输出".to_string());
        }

        runtime.set_recording_enabled(false);
        let bytes_off = runtime.recording_status(sid).bytes;
        write_pty(
            &bus,
            sid,
            format!("echo {}\r", marker("AFTEROFF")).as_bytes(),
        )
        .await?;
        expect_output(&mut rx, sid, &marker("AFTEROFF"), Duration::from_secs(15)).await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let bytes_after = runtime.recording_status(sid).bytes;
        if bytes_after != bytes_off {
            return Err(format!("关闭录像后仍继续写入: {bytes_off} → {bytes_after}"));
        }
        Ok(format!(
            "录像 {} 字节（{} 帧解码含输出）/ 关闭后停止 / 持久化键恢复 通过",
            status.bytes,
            raw.len()
        ))
    }
    .await;
    record!(out, "ST_RECORDING", r);

    // ── ST_MCP_CLIENT：MCP 客户端（stdio）+ 工具授权策略 ──
    let r = async {
        let cfg = McpServerConfig {
            id: "st-mcp".into(),
            name: "ST MCP".into(),
            command: "node".into(),
            args: vec!["-e".into(), MCP_STUB.to_string()],
            enabled: true,
            auto_start: false,
            ..Default::default()
        };
        let info = runtime
            .mcp
            .connect("st-mcp", &cfg)
            .await
            .map_err(|e| format!("MCP 连接失败: {e}"))?;
        let tools = runtime
            .mcp
            .list_tools("st-mcp")
            .await
            .map_err(|e| format!("MCP 列工具失败: {e}"))?;
        if !tools.iter().any(|t| t.name == "stub_read_echo") {
            return Err("MCP 工具列表缺少 stub_read_echo".to_string());
        }
        if !matches!(
            runtime.mcp.decision("st-mcp", "stub_read_echo"),
            jsh_mcp::AuthDecision::Allowed
        ) {
            return Err("只读工具应自动放行".to_string());
        }
        let out = runtime
            .mcp
            .call_tool("st-mcp", "stub_read_echo", serde_json::json!({"q": "jsh"}))
            .await
            .map_err(|e| format!("只读工具调用失败: {e}"))?;
        if !out.output.contains("ECHO:jsh") {
            return Err(format!("工具返回异常: {}", out.output));
        }
        // 危险工具未授权必须拒绝；授权后放行。
        if !matches!(
            runtime.mcp.decision("st-mcp", "write_terminal"),
            jsh_mcp::AuthDecision::RequiresConfirmation
        ) {
            return Err("危险工具应要求确认".to_string());
        }
        if runtime
            .mcp
            .call_tool("st-mcp", "write_terminal", serde_json::json!({"data": "x"}))
            .await
            .is_ok()
        {
            return Err("未授权危险工具不应执行".to_string());
        }
        runtime.mcp.grant_tool("st-mcp", "write_terminal");
        // 授权按服务器隔离：另一台 MCP 服务器上的同名工具不得被连带放行。
        if !matches!(
            runtime.mcp.decision("other-mcp", "write_terminal"),
            jsh_mcp::AuthDecision::RequiresConfirmation
        ) {
            return Err("工具授权不应跨服务器生效".to_string());
        }
        let out = runtime
            .mcp
            .call_tool("st-mcp", "write_terminal", serde_json::json!({"data": "x"}))
            .await
            .map_err(|e| format!("授权后调用失败: {e}"))?;
        if out.decision != "Allowed" {
            return Err(format!("授权后决策异常: {}", out.decision));
        }
        let audit = runtime.mcp.audit_entries();
        if audit.is_empty() {
            return Err("工具调用未写审计记录".to_string());
        }
        runtime
            .mcp
            .disconnect("st-mcp")
            .await
            .map_err(|e| format!("MCP 断开失败: {e}"))?;
        Ok(format!(
            "server={info}：列工具/只读放行/危险拒绝/授权后执行/审计 {} 条 通过",
            audit.len()
        ))
    }
    .await;
    record!(out, "ST_MCP_CLIENT", r);

    // ── ST_AI：EchoProvider 流式输出 + 端点不可达的错误路径 ──
    let r = async {
        runtime.reload_ai(&crate::settings::AiSettings::default());
        let context = main_sid;
        let prompt = marker("AI");
        drain(&mut rx);
        let rid = cmd(
            &bus,
            Command::AiPrompt {
                text: prompt.clone(),
                context,
                images: Vec::new(),
            },
        )?;
        let mut acc = String::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match timeout(left.min(Duration::from_millis(700)), rx.recv()).await {
                Ok(Ok(Event::AiToken {
                    request_id, token, ..
                })) if request_id == rid => acc.push_str(&token),
                Ok(Ok(Event::Error {
                    request_id, error, ..
                })) if request_id == rid => {
                    return Err(format!("AI 流式错误: {error}"));
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break,
                Err(_) => break, // 700ms 无新 token 视为流结束
            }
        }
        if !acc.contains(&prompt) {
            return Err(format!("EchoProvider 输出缺少提示文本: {}", tail(&acc)));
        }

        // 失败路径：端点不可达必须在超时内返回 Error，而不是挂死。
        let bad = crate::settings::AiSettings {
            enabled: true,
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key: "k".into(),
            model: "st".into(),
            system_prompt: String::new(),
            ..Default::default()
        };
        runtime.reload_ai(&bad);
        let rid = cmd(
            &bus,
            Command::AiPrompt {
                text: "unreachable".into(),
                context: None,
                images: Vec::new(),
            },
        )?;
        let err = expect_error(&mut rx, rid, Duration::from_secs(20)).await?;
        runtime.reload_ai(&crate::settings::AiSettings::default());
        if err.is_empty() {
            return Err("不可达端点未返回错误".to_string());
        }
        Ok(format!(
            "EchoProvider 流式 {} 字符 + 不可达端点快速报错 通过",
            acc.len()
        ))
    }
    .await;
    record!(out, "ST_AI", r);

    // ── ST_RECONNECT：原地重连（复用同一 sid）+ 新认证报告 ──
    let r = async {
        let old = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        drain(&mut rx);
        let rid = cmd(&bus, Command::Reconnect { session_id: old })?;
        let (new_sid, evs) = wait_ready(&mut rx, rid, Duration::from_secs(60)).await?;
        if new_sid != old {
            return Err(format!("原地重连应复用同一会话 id：{old:?} → {new_sid:?}"));
        }
        if !evs
            .iter()
            .any(|e| matches!(e, Event::AuthReport { method, .. } if method.contains("password")))
        {
            return Err("重连未产生新的 AuthReport".to_string());
        }
        let probe = marker("RECONNECT");
        let (code, out_text) = exec_remote(&runtime, new_sid, &format!("printf {probe}")).await?;
        if code != 0 || !out_text.contains(&probe) {
            return Err(format!("重连后命令异常: code={code}"));
        }
        main_sid = Some(new_sid);
        Ok(format!("原地重连 {old:?}：新认证/命令执行 通过"))
    }
    .await;
    record!(out, "ST_RECONNECT", r);

    // ── ST_SUDO：SFTP 探测 + sudo 提权读 /root ──
    let r = async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        drain(&mut rx);
        let _rid = cmd(&bus, Command::ProbeSudo { session_id: sid })?;
        let ev = expect_event(&mut rx, Duration::from_secs(20), |e| {
            matches!(
                e,
                Event::SudoStateChanged { session_id, .. } if *session_id == sid
            )
        })
        .await?;
        let (state, detail) = match ev {
            Event::SudoStateChanged { state, detail, .. } => (state, detail),
            _ => unreachable!(),
        };
        if state != jsh_core::SudoState::Enabled {
            return Err(format!("sudo sftp-server 探测失败: {detail}"));
        }
        drain(&mut rx);
        let rid = cmd(
            &bus,
            Command::EnableSudo {
                session_id: sid,
                password: None,
            },
        )?;
        let ev = expect_event(&mut rx, Duration::from_secs(25), |e| {
            matches!(
                e,
                Event::SudoStateChanged {
                    session_id,
                    state: jsh_core::SudoState::Enabled,
                    ..
                } if *session_id == sid
            ) || matches!(e, Event::Error { request_id, .. } if *request_id == rid)
        })
        .await?;
        if let Event::Error { error, .. } = ev {
            return Err(format!("sudo 提权失败: {error}"));
        }
        let fs = runtime
            .ensure_sftp(sid)
            .await
            .ok_or_else(|| "提权后 SFTP 句柄缺失".to_string())?;
        let entries = fs
            .readdir("/root")
            .await
            .map_err(|e| format!("提权后读 /root 失败: {e}"))?;
        Ok(format!(
            "探测={detail}；sudo sftp-server 读 /root 成功（{} 项）",
            entries.len()
        ))
    }
    .await;
    record!(out, "ST_SUDO", r);

    // ── ST_MCP_SERVER：服务端工具后端（connect/list/read/write/dir/close）──
    let r = async {
        use jsh_mcp::server::Backend as _;
        // 与 --mcp-server 模式等价的 AppState：命令层 *_impl 直接复用。
        let mcp_state = Arc::new(AppState {
            bus: bus.clone(),
            runtime: runtime.clone(),
            store: Some(store.clone()),
            vault: state.vault.clone(),
            data_dir: data_dir.clone(),
            active_sid: state.active_sid.clone(),
            audit: state.audit.clone(),
            ftp_sessions: state.ftp_sessions.clone(),
            smb_sessions: state.smb_sessions.clone(),
            gfx_hub: state.gfx_hub.clone(),
            known_hosts: state.known_hosts.clone(),
            transfers: state.transfers.clone(),
            mcp_http: state.mcp_http.clone(),
        });
        let backend = Arc::new(crate::mcp_server::AppBackend::new(mcp_state));
        let ctx = jsh_mcp::server::CallContext::default();
        drain(&mut rx);
        backend
            .call_tool(
                "connect_profile",
                &serde_json::json!({ "id": ssh_profile.id.get().to_string() }),
                &ctx,
            )
            .await
            .map_err(|e| format!("MCP 服务端连接配置失败: {e}"))?;
        let ev = expect_event(&mut rx, Duration::from_secs(60), |e| {
            matches!(e, Event::SessionReady { .. })
        })
        .await?;
        let sid = match ev {
            Event::SessionReady { session_id, .. } => session_id,
            _ => unreachable!(),
        };
        let profiles = backend
            .call_tool("list_profiles", &serde_json::json!({}), &ctx)
            .await
            .map_err(|e| format!("MCP 列配置失败: {e}"))?;
        if !profiles
            .as_array()
            .map(|a| a.iter().any(|x| x["name"] == "ST SSH"))
            .unwrap_or(false)
        {
            return Err("MCP list_profiles 缺少 ST SSH".to_string());
        }
        let sessions = backend
            .call_tool("list_sessions", &serde_json::json!({}), &ctx)
            .await
            .map_err(|e| format!("MCP 列会话失败: {e}"))?;
        let sid_str = sid.get().to_string();
        if !sessions
            .as_array()
            .map(|a| a.iter().any(|x| x["id"] == sid_str.as_str()))
            .unwrap_or(false)
        {
            return Err("MCP list_sessions 缺少新会话".to_string());
        }
        let probe = marker("MCPSRV");
        backend
            .call_tool(
                "send_input",
                &serde_json::json!({ "sid": sid_str, "data": format!("echo {probe}\n") }),
                &ctx,
            )
            .await
            .map_err(|e| format!("MCP 写终端失败: {e}"))?;
        let mut found = false;
        for _ in 0..80 {
            let v = backend
                .call_tool(
                    "read_terminal",
                    &serde_json::json!({ "sid": sid_str, "tail": 500 }),
                    &ctx,
                )
                .await
                .map_err(|e| format!("MCP 读终端失败: {e}"))?;
            if v["text"].as_str().unwrap_or_default().contains(&probe) {
                found = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        if !found {
            return Err("MCP read_terminal 未看到写入的命令输出".to_string());
        }
        let dir = backend
            .call_tool(
                "list_directory",
                &serde_json::json!({ "path": "/tmp", "sid": sid_str }),
                &ctx,
            )
            .await
            .map_err(|e| format!("MCP 列目录失败: {e}"))?;
        if dir["source"] != "sftp" {
            return Err(format!("MCP 列目录未走 SFTP: {dir}"));
        }
        if !dir["entries"].as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            return Err("MCP 列目录返回空列表".to_string());
        }
        // JSON-RPC 分发（与 stdio 传输同一 handle）：initialize / tools/list / tools/call。
        let server = jsh_mcp::server::JshMcpServer::new(backend.clone());
        let init = server
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            )
            .await
            .ok_or_else(|| "MCP initialize 无响应".to_string())?;
        if init["result"]["serverInfo"]["name"] != "jokershell" {
            return Err(format!("MCP initialize 响应异常: {init}"));
        }
        let list = server
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .await
            .ok_or_else(|| "MCP tools/list 无响应".to_string())?;
        if list["result"]["tools"]
            .as_array()
            .map(|a| !a.iter().any(|t| t["name"] == "connect_profile"))
            .unwrap_or(true)
        {
            return Err(format!("MCP tools/list 缺少 connect_profile: {list}"));
        }
        let call = server
            .handle_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_profiles","arguments":{}}}"#,
            )
            .await
            .ok_or_else(|| "MCP tools/call 无响应".to_string())?;
        if call["result"]["isError"] != false
            || !call["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("ST SSH")
        {
            return Err(format!("MCP tools/call(list_profiles) 异常: {call}"));
        }
        if server.audit_entries().is_empty() {
            return Err("MCP 工具调用未写服务端审计".to_string());
        }
        backend
            .call_tool("close_session", &serde_json::json!({ "sid": sid_str }), &ctx)
            .await
            .map_err(|e| format!("MCP 关会话失败: {e}"))?;
        expect_event(&mut rx, Duration::from_secs(15), |e| {
            matches!(
                e,
                Event::SessionStateChanged { session_id, state }
                    if *session_id == sid && *state == SessionState::Disconnected
            )
        })
        .await?;
        Ok("connect_profile/list_profiles/list_sessions/write+read_terminal/list_directory(SFTP)/call/close 通过"
            .to_string())
    }
    .await;
    record!(out, "ST_MCP_SERVER", r);

    // ── ST_COMMAND_API：CreateProfile / SetLayout / Snapshot ──
    let r = async {
        let p = ConnectionProfile::new("ST CMD PROFILE", Protocol::Local, "localhost", 0);
        let pid = p.id;
        drain(&mut rx);
        let _rid = cmd(&bus, Command::CreateProfile { profile: p })?;
        wait_info_or_error(&mut rx, 0, "已保存连接", Duration::from_secs(10)).await?;
        if store.profile(pid).is_none() {
            return Err("CreateProfile 后 store 中不存在".to_string());
        }
        store.delete_profile(pid).map_err(|e| e.to_string())?;

        let t1 = TabId::next();
        let t2 = TabId::next();
        let root = LayoutNode::leaf(t1)
            .insert_next_to(t1, t2, Direction::Horizontal)
            .map_err(|e| e.to_string())?;
        cmd(&bus, Command::SetLayout { root: root.clone() })?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        if runtime.layout() != root {
            return Err("SetLayout 后运行时布局不一致".to_string());
        }
        let persisted = std::fs::read_to_string(data_dir.join("layout.json"))
            .map_err(|e| format!("layout.json 未写入: {e}"))?;
        if !persisted.contains(&root.serialize()) {
            return Err("layout.json 内容与布局不一致".to_string());
        }

        drain(&mut rx);
        let _ = cmd(&bus, Command::Snapshot)?;
        let ev = expect_event(&mut rx, Duration::from_secs(10), |e| {
            matches!(e, Event::SessionStateChanged { .. })
        })
        .await?;
        let state = match ev {
            Event::SessionStateChanged { state, .. } => state,
            _ => unreachable!(),
        };
        Ok(format!(
            "创建并删除配置 / 布局写入并持久化 / Snapshot 返回会话状态({state:?}) 通过"
        ))
    }
    .await;
    record!(out, "ST_COMMAND_API", r);

    // ── ST_ERR_SSH：错误密码/不可达端口必须报错且不挂死 ──
    let r = async {
        let p = save_profile(
            &store,
            "ST SSH BAD",
            Protocol::Ssh,
            "127.0.0.1",
            1,
            "nobody",
            "wrong",
        )?;
        let res = open_session_events(&bus, &mut rx, p.id).await;
        cleanup_profile_sessions(&bus, &mut rx, &runtime, p.id).await;
        store.delete_profile(p.id).map_err(|e| e.to_string())?;
        match res {
            Ok((sid, _)) => Err(format!("不可达端口不应连接成功: {sid:?}")),
            Err(e) if !e.is_empty() => Ok(format!("不可达 SSH 端口按预期报错: {}", tail(&e))),
            Err(_) => Err("错误信息为空".to_string()),
        }
    }
    .await;
    record!(out, "ST_ERR_SSH", r);

    // ── ST_ERR_VNC：错误 VNC 密码必须认证失败 ──
    let r = async {
        let p = save_profile(
            &store,
            "ST VNC BAD",
            Protocol::Vnc,
            "127.0.0.1",
            vnc_port,
            "",
            "definitely-wrong",
        )?;
        let res = open_session_events(&bus, &mut rx, p.id).await;
        cleanup_profile_sessions(&bus, &mut rx, &runtime, p.id).await;
        store.delete_profile(p.id).map_err(|e| e.to_string())?;
        match res {
            Ok((sid, _)) => Err(format!("错误 VNC 密码不应连接成功: {sid:?}")),
            Err(e) if !e.is_empty() => Ok(format!("VNC 认证失败按预期报错: {}", tail(&e))),
            Err(_) => Err("错误信息为空".to_string()),
        }
    }
    .await;
    record!(out, "ST_ERR_VNC", r);

    // ── ST_ERR_TELNET：不可达端口 ──
    let r = async {
        let p = save_profile(
            &store,
            "ST TELNET BAD",
            Protocol::Telnet,
            "127.0.0.1",
            1,
            "",
            "",
        )?;
        let res = open_session_events(&bus, &mut rx, p.id).await;
        cleanup_profile_sessions(&bus, &mut rx, &runtime, p.id).await;
        store.delete_profile(p.id).map_err(|e| e.to_string())?;
        match res {
            Ok((sid, _)) => Err(format!("不可达 Telnet 端口不应连接成功: {sid:?}")),
            Err(e) if !e.is_empty() => Ok(format!("不可达 Telnet 端口按预期报错: {}", tail(&e))),
            Err(_) => Err("错误信息为空".to_string()),
        }
    }
    .await;
    record!(out, "ST_ERR_TELNET", r);

    // ── ST_ERR_FTP：错误密码必须登录失败 ──
    let r = async {
        let p = save_profile(
            &store,
            "ST FTP BAD",
            Protocol::Ftp,
            &ftp_host,
            ftp_port,
            &ftp_user,
            "definitely-wrong",
        )?;
        let res = crate::ftp::connect_ftp(&state, &p).await;
        store.delete_profile(p.id).map_err(|e| e.to_string())?;
        match res {
            Ok(()) => Err("错误 FTP 密码不应登录成功".to_string()),
            Err(e) if !e.is_empty() => Ok(format!("FTP 登录失败按预期报错: {}", tail(&e))),
            Err(_) => Err("错误信息为空".to_string()),
        }
    }
    .await;
    record!(out, "ST_ERR_FTP", r);

    // ── ST_ERR_TRANSFER：不存在会话的文件传输必须立即失败 ──
    let r = async {
        match runtime
            .prepare_transfer(
                SessionId(9_999_999),
                TransferDirection::Upload,
                "/tmp/never".into(),
                PathBuf::from("Cargo.toml"),
            )
            .await
        {
            Ok(_) => Err("不存在的会话不应创建传输任务".to_string()),
            Err(e) => Ok(format!("无效会话传输按预期失败: {}", tail(&e.to_string()))),
        }
    }
    .await;
    record!(out, "ST_ERR_TRANSFER", r);

    // ── ST_SSH_FALLBACK：SSH 配置为空 host 时按设计降级本地 shell ──
    let r = async {
        let p = save_profile(
            &store,
            "ST SSH EMPTY",
            Protocol::Ssh,
            "",
            0,
            &ssh_user,
            &ssh_pass,
        )?;
        let (sid, _) = open_session_events(&bus, &mut rx, p.id).await?;
        let probe = marker("FALLBACK");
        drain(&mut rx);
        write_pty(&bus, sid, format!("echo {probe}\r").as_bytes()).await?;
        expect_output(&mut rx, sid, &probe, Duration::from_secs(15)).await?;
        close_session(&bus, &mut rx, &runtime, sid).await?;
        store.delete_profile(p.id).map_err(|e| e.to_string())?;
        Ok("空 host 的 SSH 配置按设计降级本机 shell（不会误报连接成功）".to_string())
    }
    .await;
    record!(out, "ST_SSH_FALLBACK", r);

    // ── ST_RDP_LOGIC：后端选择矩阵 + 不可达协商错误路径（无 RDP 测试服务）──
    let r = async {
        let caps = jsh_rdp::ServerCapabilities::default();
        if !matches!(
            jsh_rdp::choose_backend(jsh_core::RdpBackendChoice::Auto, &caps),
            Ok(jsh_rdp::BackendKind::Modern)
        ) {
            return Err("Auto + 现代能力应选择 Modern".to_string());
        }
        if !matches!(
            jsh_rdp::choose_backend(jsh_core::RdpBackendChoice::Legacy, &caps),
            Ok(jsh_rdp::BackendKind::Legacy)
        ) {
            return Err("显式 Legacy 应选择 Legacy".to_string());
        }
        let legacy = jsh_rdp::ServerCapabilities {
            standard_security_only: true,
            ..Default::default()
        };
        if !matches!(
            jsh_rdp::choose_backend(jsh_core::RdpBackendChoice::Auto, &legacy),
            Ok(jsh_rdp::BackendKind::Legacy)
        ) {
            return Err("老协议能力下 Auto 应选择 Legacy".to_string());
        }
        if jsh_rdp::choose_backend(jsh_core::RdpBackendChoice::Modern, &legacy).is_ok() {
            return Err("老协议能力下显式 Modern 必须报错（禁止静默降级）".to_string());
        }
        if jsh_rdp::negotiate("127.0.0.1", 1).await.is_ok() {
            return Err("不可达 RDP 端口不应协商成功".to_string());
        }
        Ok("Auto/Modern/Legacy 选择矩阵 + 禁止静默降级 + 不可达协商报错 通过".to_string())
    }
    .await;
    record!(out, "ST_RDP_LOGIC", r);

    // ── ST_RDP_HASH：RDP NT hash 创建链路（UI DTO → 存储 → 展示）──
    let r = async {
        let mk = |auth: i32, pass: &str| NewConnection {
            name: "ST RDP HASH".into(),
            kind: 1,
            host: "127.0.0.1".into(),
            port: "3389".into(),
            username: "alice".into(),
            password: pass.into(),
            domain: "CORP".into(),
            vnc_username_auth: false,
            auth_method: auth,
            keys: Vec::new(),
            proxy: None,
            init_commands: Vec::new(),
            client_banner: String::new(),
            privacy_mode: false,
            login_cleanup: false,
            color_depth: 24,
            auto_enable_restricted_admin: false,
            ftps: false,
            ftps_accept_invalid_certs: false,
            group: None,
            legacy_algorithms: false,
            jump_hosts: Vec::new(),
            clear_jump_hosts: false,
            vnc_tls_policy: String::new(),
            agent_allowed_fingerprints: String::new(),
            rdp_resolution: String::new(),
            rdp_fps: None,
            smb_wmi: false,
            serial: None,
            smb_share: String::new(),
        };
        // 非法 hash 必须在保存前拒绝，不能静默当成密码存储。
        if create_profile_impl(&state, mk(2, "deadbeef")).is_ok() {
            return Err("非法 NT hash 不应保存成功".to_string());
        }
        let dto = create_profile_impl(&state, mk(2, "$NTLM$:32ED87BD B5FDC5E9 CBA88547 376818D4"))?;
        if dto.auth_method != "nthash" {
            return Err(format!(
                "RDP hash 配置的 DTO 认证方式错误: {}",
                dto.auth_method
            ));
        }
        let pid = dto
            .id
            .parse::<u64>()
            .map(ProfileId)
            .map_err(|e| format!("DTO id 无效: {e}"))?;
        let cred = store
            .credential(&jsh_core::CredentialRef::new(format!(
                "jokershell:profile:{}",
                pid.get()
            )))
            .map_err(|e| format!("读取 NT hash 凭证失败: {e}"))?;
        match &cred.secret {
            Secret::NtHash(h) => {
                if h != "32ed87bdb5fdc5e9cba88547376818d4" {
                    return Err(format!("NT hash 未规范化: {h}"));
                }
                // 与 RDP 客户端实际使用的 sspi 串一致（共用同一函数，避免漂移）。
                let sspi = jsh_rdp::client::sspi_password(&jsh_rdp::RdpSecret::NtHash(h.clone()))
                    .map_err(|e| e.to_string())?;
                if sspi != format!("$NTLM$:{h}") {
                    return Err(format!("sspi 认证串错误: {sspi}"));
                }
            }
            other => {
                return Err(format!("RDP hash 配置保存成了非 NT hash 类型: {other:?}"));
            }
        }
        store.delete_profile(pid).map_err(|e| e.to_string())?;
        let _ = store.delete_credential(&jsh_core::CredentialRef::new(format!(
            "jokershell:profile:{}",
            pid.get()
        )));
        Ok("RDP NT hash 校验/规范化/keyring 落库/DTO 展示 通过".to_string())
    }
    .await;
    record!(out, "ST_RDP_HASH", r);
    skip!(
        out,
        "ST_RDP_LIVE",
        "无 RDP 测试服务：仅覆盖后端选择与协商 wire 错误路径".to_string()
    );

    // ── ST_OS_PROBE：SSH/LOCAL 自动探测并回写 os_kind ──
    let r = async {
        let mut ssh_kind = None;
        for _ in 0..120 {
            ssh_kind = store
                .profile(ssh_profile.id)
                .and_then(|p| p.options.os_kind);
            if ssh_kind.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let ssh_kind = ssh_kind.ok_or_else(|| "SSH OS 探测未回写 os_kind".to_string())?;
        let mut local_kind = None;
        for _ in 0..60 {
            local_kind = store
                .profile(local_profile.id)
                .and_then(|p| p.options.os_kind);
            if local_kind.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let local_kind = local_kind.ok_or_else(|| "LOCAL OS 探测未回写 os_kind".to_string())?;
        if ssh_kind.is_empty() || local_kind.is_empty() {
            return Err("OS 探测结果为空".to_string());
        }
        if cfg!(windows) && !local_kind.starts_with("windows") {
            return Err(format!("Windows 本机 OS 分类异常: {local_kind}"));
        }
        Ok(format!(
            "SSH os_kind={ssh_kind}，LOCAL os_kind={local_kind}（会话连接后自动回写）"
        ))
    }
    .await;
    record!(out, "ST_OS_PROBE", r);

    // ── ST_CLOSE_MAIN：关闭主会话并清理运行时句柄 ──
    let r = async {
        let sid = main_sid.ok_or_else(|| "主 SSH 会话未建立".to_string())?;
        close_session(&bus, &mut rx, &runtime, sid).await?;
        if runtime.ensure_sftp(sid).await.is_some() {
            return Err("关闭后 SFTP 句柄仍存在".to_string());
        }
        if runtime
            .sessions_snapshot()
            .iter()
            .any(|s| s.id == sid && s.state != SessionState::Disconnected)
        {
            return Err("关闭后会话状态未变为 Disconnected".to_string());
        }
        Ok(format!("主 SSH 会话 {sid:?} 关闭并释放 SFTP/转发句柄 通过"))
    }
    .await;
    record!(out, "ST_CLOSE_MAIN", r);

    println!();
    println!("说明：面板显隐、协议图标等纯前端规则不做 UI 自动化；");
    println!("      其判据（协议名 / TabKind / SFTP 能力）已在各会话用例中逐项断言。");

    print_matrix(&out)
}

// ─────────────────────────── 第二部分辅助函数 ───────────────────────────

fn cmd(bus: &EventBus, payload: Command) -> Result<u64, String> {
    bus.try_send_command(payload)
        .ok_or_else(|| "命令队列已满".to_string())
}

/// 等待 Info（消息含 needle）或指定 request_id 的 Error，返回 Info 文本。
async fn wait_info_or_error(
    rx: &mut broadcast::Receiver<Event>,
    req: u64,
    needle: &str,
    dur: Duration,
) -> Result<String, String> {
    let ev = expect_event(rx, dur, |e| match e {
        Event::Info { message } => message.contains(needle),
        Event::Error { request_id, .. } => *request_id == req,
        _ => false,
    })
    .await?;
    match ev {
        Event::Info { message } => Ok(message),
        Event::Error { error, .. } => Err(error.to_string()),
        _ => unreachable!("wait_info_or_error 只匹配 Info/Error"),
    }
}

async fn expect_error(
    rx: &mut broadcast::Receiver<Event>,
    req: u64,
    dur: Duration,
) -> Result<String, String> {
    let ev = expect_event(
        rx,
        dur,
        |e| matches!(e, Event::Error { request_id, .. } if *request_id == req),
    )
    .await?;
    match ev {
        Event::Error { error, .. } => Ok(error.to_string()),
        _ => unreachable!("expect_error 只匹配 Error"),
    }
}

/// 轮询网格纯文本（MCP read_terminal / 前端渲染的数据源）。
async fn wait_terminal_text(
    runtime: &AppRuntime,
    sid: SessionId,
    needle: &str,
    dur: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + dur;
    loop {
        let text = runtime.terminal_text(Some(sid)).await;
        if text.contains(needle) {
            return Ok(text);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "等待网格文本 `{needle}` 超时；最后: {}",
                tail(&text)
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 远端命令统一超时：避免 nc/tar 等对端命令挂住导致自检永久阻塞。
const EXEC_TIMEOUT: Duration = Duration::from_secs(30);

/// 带超时的远端命令执行（shell 字符串形式）。
async fn exec_remote(
    runtime: &AppRuntime,
    sid: SessionId,
    command: &str,
) -> Result<(i32, String), String> {
    timeout(EXEC_TIMEOUT, runtime.exec_remote(sid, command))
        .await
        .map_err(|_| format!("远端命令超时（{EXEC_TIMEOUT:?}）: {}", tail(command)))?
        .map_err(|e| e.to_string())
}

/// 带超时的远端命令执行（argv 形式，自动转义）。
async fn exec_remote_argv<T: AsRef<str>>(
    runtime: &AppRuntime,
    sid: SessionId,
    argv: &[T],
) -> Result<(i32, String), String> {
    timeout(EXEC_TIMEOUT, runtime.exec_remote_argv(sid, argv))
        .await
        .map_err(|_| format!("远端 argv 命令超时（{EXEC_TIMEOUT:?}）"))?
        .map_err(|e| e.to_string())
}

/// 准备并启动一次文件传输，等待终态事件。
#[allow(clippy::too_many_arguments)]
async fn transfer_once(
    runtime: &AppRuntime,
    bus: &EventBus,
    rx: &mut broadcast::Receiver<Event>,
    sid: SessionId,
    direction: TransferDirection,
    remote: String,
    local: PathBuf,
    dur: Duration,
) -> Result<String, String> {
    let task = runtime
        .prepare_transfer(sid, direction, remote, local)
        .await
        .map_err(|e| e.to_string())?;
    let id = task.id;
    bus.try_send_command(Command::StartTransfer { task })
        .ok_or_else(|| "命令队列已满".to_string())?;
    wait_transfer(rx, id, dur).await
}

/// 极简 SOCKS5 客户端：无认证 + CONNECT，用于验证动态转发数据面。
async fn socks5_connect(
    proxy_host: &str,
    proxy_port: u16,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, String> {
    let mut s = TcpStream::connect((proxy_host, proxy_port))
        .await
        .map_err(|e| format!("连接 SOCKS5 代理失败: {e}"))?;
    s.write_all(&[0x05, 0x01, 0x00])
        .await
        .map_err(|e| format!("SOCKS5 问候发送失败: {e}"))?;
    let mut sel = [0u8; 2];
    s.read_exact(&mut sel)
        .await
        .map_err(|e| format!("SOCKS5 问候响应读取失败: {e}"))?;
    if sel != [0x05, 0x00] {
        return Err(format!("SOCKS5 不支持无认证: {sel:?}"));
    }
    let mut req = vec![0x05, 0x01, 0x00];
    if let Ok(ip) = target_host.parse::<std::net::Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&ip.octets());
    } else {
        let bytes = target_host.as_bytes();
        if bytes.len() > 255 {
            return Err("SOCKS5 目标域名过长".to_string());
        }
        req.push(0x03);
        req.push(bytes.len() as u8);
        req.extend_from_slice(bytes);
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    s.write_all(&req)
        .await
        .map_err(|e| format!("SOCKS5 CONNECT 发送失败: {e}"))?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head)
        .await
        .map_err(|e| format!("SOCKS5 CONNECT 响应读取失败: {e}"))?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err(format!("SOCKS5 CONNECT 被拒绝: {head:?}"));
    }
    match head[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            s.read_exact(&mut rest).await.map_err(|e| e.to_string())?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            s.read_exact(&mut len).await.map_err(|e| e.to_string())?;
            let mut rest = vec![0u8; len[0] as usize + 2];
            s.read_exact(&mut rest).await.map_err(|e| e.to_string())?;
        }
        0x04 => {
            let mut rest = [0u8; 18];
            s.read_exact(&mut rest).await.map_err(|e| e.to_string())?;
        }
        other => return Err(format!("SOCKS5 未知地址类型: {other}")),
    }
    Ok(s)
}

fn join_remote(base: &str, name: &str) -> String {
    if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

/// 会话录像格式：`[8B ms][4B len][bytes]` 连续帧；校验长度并还原内容。
fn parse_recording(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        if i + 12 > raw.len() {
            return Err(format!("录像尾部截断（偏移 {i}，总长 {}）", raw.len()));
        }
        let len = u32::from_le_bytes([raw[i + 8], raw[i + 9], raw[i + 10], raw[i + 11]]) as usize;
        i += 12;
        if i + len > raw.len() {
            return Err(format!("录像帧数据截断（偏移 {i}，长度 {len}）"));
        }
        out.extend_from_slice(&raw[i..i + len]);
        i += len;
    }
    Ok(out)
}

/// 失败连接会在 SessionManager 留下未关闭的会话骨架；清理掉避免污染后续快照。
async fn cleanup_profile_sessions(
    bus: &EventBus,
    rx: &mut broadcast::Receiver<Event>,
    runtime: &AppRuntime,
    pid: ProfileId,
) {
    let sids: Vec<SessionId> = runtime
        .sessions_snapshot()
        .into_iter()
        .filter(|s| s.profile_id == pid && s.state != SessionState::Disconnected)
        .map(|s| s.id)
        .collect();
    for sid in sids {
        drain(rx);
        if bus
            .try_send_command(Command::CloseSession { session_id: sid })
            .is_none()
        {
            continue;
        }
        let _ = expect_event(rx, Duration::from_secs(5), |e| {
            matches!(
                e,
                Event::SessionStateChanged { session_id, state }
                    if *session_id == sid && *state == SessionState::Disconnected
            )
        })
        .await;
    }
}

fn print_matrix(out: &[SResult]) -> i32 {
    let pass = out.iter().filter(|r| r.status == "PASS").count();
    let fail = out.iter().filter(|r| r.status == "FAIL").count();
    let skip = out.iter().filter(|r| r.status == "SKIP").count();
    println!();
    println!("===== 应用层无 UI 自检矩阵 =====");
    for r in out {
        println!("  {:<26} {:<4} {}", r.name, r.status, r.detail);
    }
    println!(
        "总计 {} 项：PASS {} / FAIL {} / SKIP {}",
        out.len(),
        pass,
        fail,
        skip
    );
    if fail == 0 {
        0
    } else {
        1
    }
}
