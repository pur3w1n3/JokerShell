//! SMB2/3 会话接入（pass-the-hash）：不经过 SSH EventBus 的 OpenSession，
//! 直接建立 SmbSession，复用 SessionManager / SessionReady / DirListing 建模，
//! 与 FTP 会话模式保持一致。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;
use jsh_core::{
    ConnectionProfile, Credential, Secret, SessionEvent, SessionId, SessionState, TabId, TabKind,
};
use jsh_protocol::Event;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::commands::{check_edit_size, decode_file_content, FileContentDto};
use crate::state::AppState;
pub use crate::transfers::TreeTransferReportDto;
use crate::transfers::{file_name_of, TransferIssueDto, TransferOp};
use jsh_core::TransferId;

/// sid → SMB 会话。SmbSession 非 Clone，用 tokio Mutex 串行化同一会话的命令。
pub type SmbSessions = Arc<DashMap<SessionId, Arc<Mutex<jsh_smb::SmbSession>>>>;

fn parse_sid(sid: &str) -> Result<SessionId, String> {
    sid.parse::<u64>()
        .map(SessionId)
        .map_err(|_| format!("无效会话: {sid}"))
}

fn no_crlf(s: &str, label: &str) -> Result<(), String> {
    if s.contains('\r') || s.contains('\n') {
        Err(format!("{label}不能包含换行符"))
    } else {
        Ok(())
    }
}

/// 共享内路径归一化：`\` 与 `/` 都接受，去掉首尾分隔符与空段。
/// SMB 路径恒为共享根相对路径（根目录 = 空串）。
fn smb_path(path: &str) -> String {
    jsh_smb::normalize_share_path(path)
}

pub async fn smb_session(
    state: &AppState,
    sid: SessionId,
) -> Result<Arc<Mutex<jsh_smb::SmbSession>>, String> {
    state
        .smb_sessions
        .get(&sid)
        .map(|e| e.value().clone())
        .ok_or_else(|| "SMB 会话不存在或已关闭".to_string())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmbListingDto {
    pub share: String,
    pub path: String,
    pub shares: Vec<String>,
    pub entries: Vec<SmbEntryDto>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmbEntryDto {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

/// 流式下载结果：写入本地文件的分块累计。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmbDownloadDto {
    pub files: u32,
    pub bytes: u64,
    /// 目录下载时跳过的链接数（不跟随，避免循环 / 越界）。
    pub skipped: u32,
}

/// 连接 SMB 并建立文件会话。凭证支持密码或 NT hash。
pub async fn connect_smb(state: &AppState, profile: &ConnectionProfile) -> Result<(), String> {
    connect_smb_with_headless(state, profile, false).await.map(|_| ())
}

pub async fn connect_smb_with_headless(
    state: &AppState,
    profile: &ConnectionProfile,
    headless: bool,
) -> Result<SessionId, String> {
    let cred: Credential = state
        .store
        .as_ref()
        .and_then(|s| s.credential(&profile.credential_ref).ok())
        .ok_or_else(|| "未找到 SMB 凭证".to_string())?;
    no_crlf(&cred.username, "用户名")?;

    let secret = match &cred.secret {
        Secret::Password(p) => {
            no_crlf(p, "密码")?;
            jsh_smb::SmbSecret::Password(p.clone())
        }
        Secret::NtHash(h) => jsh_smb::SmbSecret::NtHash(h.clone()),
        _ => return Err("SMB 仅支持密码或 NT hash 凭证".to_string()),
    };
    let target = jsh_smb::SmbTarget {
        host: profile.host.trim().to_string(),
        port: profile.port,
        domain: profile.options.domain.clone(),
        username: cred.username.clone(),
        secret,
    };
    tracing::info!(
        "connect_smb: host={} port={} user={}",
        target.host,
        target.port,
        target.username
    );
    let mut session = jsh_smb::SmbSession::connect(&target)
        .await
        .map_err(|e| format!("SMB 连接失败: {e}"))?;

    // 选定共享：优先 profile.extra["smb_share"]，否则取第一个非 IPC$ 共享。
    let shares = session
        .list_shares()
        .await
        .map_err(|e| format!("列共享失败: {e}"))?;
    let configured = profile.options.extra.get("smb_share").cloned();
    let share = configured
        .as_deref()
        .and_then(|s| shares.iter().find(|x| x.eq_ignore_ascii_case(s)).cloned())
        .or_else(|| {
            shares
                .iter()
                .find(|s| !s.eq_ignore_ascii_case("IPC$"))
                .cloned()
        })
        .ok_or_else(|| "目标没有可用的 SMB 共享".to_string())?;
    session
        .connect_share(&share)
        .await
        .map_err(|e| format!("连接共享 {share} 失败: {e}"))?;
    // 把选定共享写回 profile.extra，后续 list/read/write 命令从 session 的 profile 读取。
    if let Some(store) = &state.store {
        if let Some(mut p) = store.profile(profile.id) {
            p.options
                .extra
                .insert("smb_share".to_string(), share.clone());
            let _ = store.upsert_profile(&p);
        }
    }

    let tab_id = TabId::next();
    let manager = state.runtime.session_manager();
    let sid = manager
        .begin_connect_with_tab(
            profile.id,
            tab_id,
            profile.name.clone(),
            TabKind::FileManager,
        )
        .map_err(|e| e.to_string())?;
    if headless {
        // 必须在任何事件发布前标记无头，避免 MCP 会话出现在操作员窗口。
        state.runtime.mark_headless_session(sid);
        state.runtime.set_mcp_active_session(Some(sid));
    }
    for ev in [
        SessionEvent::AuthOk,
        SessionEvent::Ready,
        SessionEvent::Activate,
    ] {
        if let Err(e) = manager.drive(sid, ev) {
            let _ = manager.close(sid);
            state.runtime.clear_mcp_active_if_match(sid);
            state.runtime.clear_headless_session(sid);
            return Err(e.to_string());
        }
    }
    let session_arc = Arc::new(Mutex::new(session));
    state.smb_sessions.insert(sid, session_arc.clone());
    // 注册审计标识：服务端修改（SERVER-CHANGE）与传输记录需要 host/ip 定位。
    state.audit.register_session(
        sid,
        profile.host.clone(),
        format!("{}:{}", profile.host, profile.port),
        false,
    );
    let smb_wmi = profile
        .options
        .extra
        .get("smb_wmi")
        .is_some_and(|v| v == "true");
    if smb_wmi {
        spawn_wmi_shell(
            state,
            sid,
            target.clone(),
            session_arc.clone(),
            share.clone(),
        );
    }
    state.bus.publish(Event::SessionStateChanged {
        session_id: sid,
        state: SessionState::Active,
    });
    state.bus.publish(Event::SessionReady {
        session_id: sid,
        tab_id,
    });

    // 初始目录事件（独立请求 id，避免与其它目录请求共用固定 0 而无法关联）。
    // 与 FTP 保持一致：会话已经 ready，列目录失败只报错误事件，不让整个 connect
    // 返回 Err（否则调用方以为连接失败，标签却已经建好，留下半连接状态）。
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    match guard.list_dir(&share, "").await {
        Ok(entries) => state.bus.publish(Event::DirListing {
            request_id: crate::commands::next_dir_request_id(&state.bus),
            session_id: Some(sid),
            entries: entries
                .iter()
                .map(|e| jsh_core::FileEntry {
                    name: e.name.clone(),
                    path: e.path.clone(),
                    is_dir: e.is_dir,
                    size: e.size,
                    permissions: None,
                    modified_at: None,
                })
                .collect(),
        }),
        Err(e) => {
            if headless {
                tracing::warn!("MCP 无头 SMB 会话初始列目录失败 sid={sid}: {e}");
            } else {
                state.bus.publish(Event::Error {
                    request_id: 0,
                    error: jsh_core::DomainError::protocol("smb", format!("列目录失败: {e}")),
                });
            }
        }
    }
    Ok(sid)
}

pub async fn close_smb(state: &AppState, sid: SessionId) -> Result<(), String> {
    // 与 FTP 对齐：先中止该会话的传输，再释放会话句柄。
    for id in state.runtime.transfers().cancel_session(sid) {
        state.runtime.cancel_queue(id);
    }
    let Some((_, session)) = state.smb_sessions.remove(&sid) else {
        return Err("SMB 会话不存在或已关闭".to_string());
    };
    // 与 close_ftp 对齐：释放会话句柄（底层共享树/连接随之关闭）、推进状态机、
    // 发布 Disconnected。此前只删 DashMap 条目会留下幽灵会话与永不关闭的前端标签。
    {
        let guard = session.lock().await;
        drop(guard);
    }
    // 关闭可能挂载的 WMI 交互式终端。
    state.runtime.detach_channel_shell(sid);
    let _ = state.runtime.session_manager().close(sid);
    state.audit.finish_session(sid);
    state.runtime.clear_active_if_match(sid).await;
    state.runtime.clear_mcp_active_if_match(sid);
    state.bus.publish(Event::SessionStateChanged {
        session_id: sid,
        state: SessionState::Disconnected,
    });
    state.runtime.clear_headless_session(sid);
    Ok(())
}

// ─── Tauri commands ──────────────────────────────────────────────────────

async fn smb_list_shares_inner(state: &AppState, sid: String) -> Result<Vec<String>, String> {
    let sid = parse_sid(&sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    guard.list_shares().await.map_err(|e| e.to_string())
}

pub(crate) async fn smb_list_dir_inner(
    state: &AppState,
    sid: String,
    path: String,
) -> Result<SmbListingDto, String> {
    let sid = parse_sid(&sid)?;
    let path = smb_path(&path);
    no_crlf(&path, "目录路径")?;
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    let entries = guard
        .list_dir(&share, &path)
        .await
        .map_err(|e| e.to_string())?;
    let shares = guard.list_shares().await.unwrap_or_default();
    Ok(SmbListingDto {
        share: share.clone(),
        path,
        shares,
        entries: entries
            .into_iter()
            .map(|e| SmbEntryDto {
                name: e.name,
                path: e.path,
                is_dir: e.is_dir,
                size: e.size,
            })
            .collect(),
    })
}

/// 把 SMB 路径（支持 `/` 与 `\`）拆成父目录 + 文件名。
fn smb_parent_and_name(path: &str) -> Option<(String, String)> {
    let normalized = path.replace('\\', "/");
    let (parent, name) = normalized.rsplit_once('/').unwrap_or(("", &normalized));
    if name.is_empty() {
        return None;
    }
    Some((parent.to_string(), name.to_string()))
}

/// 统一失败收尾：登记 transfers 失败终态并返回同一个错误文本。
fn fail_transfer(
    registry: &crate::transfers::TransferRegistry,
    id: TransferId,
    msg: String,
) -> String {
    registry.fail(id, msg.clone());
    msg
}

/// 本机编辑读取上限（与 commands::MAX_EDIT_BYTES 保持一致）。
const EDIT_READ_LIMIT_BYTES: u64 = 4 * 1024 * 1024;

fn smb_too_large_message(len: u64, max_bytes: u64) -> String {
    format!(
        "文件过大（{} MB），超过内置查看器上限（{} MB）",
        len / 1048576,
        max_bytes / 1048576
    )
}

/// 流式接收分块按上限累计，超出立即报错而不继续占用内存。
fn append_capped_smb(buf: &mut Vec<u8>, chunk: &[u8], max_bytes: u64) -> Result<(), String> {
    let total = (buf.len() as u64).saturating_add(chunk.len() as u64);
    if total > max_bytes {
        return Err(smb_too_large_message(total, max_bytes));
    }
    buf.extend_from_slice(chunk);
    Ok(())
}

/// 流式下载 SMB 文件并在接收循环中限长；超限立即中止并报错。
async fn read_smb_file_capped(
    guard: &mut jsh_smb::SmbSession,
    share: &str,
    path: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let mut dl = guard
        .open_download(share, path)
        .await
        .map_err(|e| e.to_string())?;
    let declared = dl.size();
    if declared > max_bytes {
        return Err(smb_too_large_message(declared, max_bytes));
    }
    let mut buf = Vec::with_capacity(declared.min(1024 * 1024) as usize);
    while let Some(chunk) = dl.next_chunk().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        append_capped_smb(&mut buf, &chunk, max_bytes)?;
    }
    Ok(buf)
}

/// 读取前用父目录列表做 SIZE 预检（jsh-smb 未暴露 stat API）。
/// 返回 None 表示无法确定大小；调用方必须拒绝读取，避免 read_file 无界下载。
async fn smb_file_size_hint(
    guard: &mut jsh_smb::SmbSession,
    share: &str,
    path: &str,
) -> Result<Option<u64>, String> {
    let Some((parent, name)) = smb_parent_and_name(path) else {
        return Ok(None);
    };
    let entries = guard
        .list_dir(share, &parent)
        .await
        .map_err(|e| format!("预检文件大小失败: {e}"))?;
    Ok(entries
        .into_iter()
        .find(|e| !e.is_dir && (e.name == name || e.name.eq_ignore_ascii_case(&name)))
        .map(|e| e.size))
}

/// 查询 SMB 路径属性（供 MCP/AI stat_path 复用）。
pub(crate) async fn smb_stat_inner(
    state: &AppState,
    sid: SessionId,
    path: &str,
) -> Result<jsh_smb::SmbStat, String> {
    let path = smb_path(path);
    no_crlf(&path, "路径")?;
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    guard.stat(&share, &path).await.map_err(|e| e.to_string())
}

pub(crate) async fn smb_read_raw_bytes(
    state: &AppState,
    sid: String,
    path: String,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let sid = parse_sid(&sid)?;
    let path = smb_path(&path);
    no_crlf(&path, "文件路径")?;
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    let size = smb_file_size_hint(&mut guard, &share, &path)
        .await?
        .ok_or_else(|| "无法确定 SMB 文件大小，拒绝读取以防无界下载".to_string())?;
    if size > max_bytes {
        return Err(smb_too_large_message(size, max_bytes));
    }
    // 预检通过后仍按上限流式接收，覆盖预检与读取之间文件被改大的竞态窗口。
    read_smb_file_capped(&mut guard, &share, &path, max_bytes).await
}

pub(crate) async fn smb_read_file_inner(
    state: &AppState,
    sid: String,
    path: String,
) -> Result<FileContentDto, String> {
    let sid = parse_sid(&sid)?;
    let path = smb_path(&path);
    no_crlf(&path, "文件路径")?;
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    // 先做大小预检，再决定是否下载；不能先 read_file 全量读入内存再校验。
    let size = smb_file_size_hint(&mut guard, &share, &path)
        .await?
        .ok_or_else(|| "无法确定 SMB 文件大小，拒绝读取以防无界下载".to_string())?;
    check_edit_size(size)?;
    // 二次流式限长读取：覆盖预检与读取之间文件被改大的竞态窗口。
    let bytes = read_smb_file_capped(&mut guard, &share, &path, EDIT_READ_LIMIT_BYTES).await?;
    check_edit_size(bytes.len() as u64)?;
    Ok(decode_file_content(&bytes))
}

pub(crate) async fn smb_write_file_inner(
    state: &AppState,
    sid: String,
    path: String,
    content: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    let path = smb_path(&path);
    no_crlf(&path, "文件路径")?;
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    guard
        .write_file(&share, &path, content.as_bytes())
        .await
        .map_err(|e| e.to_string())
}

/// 从会话对应 profile 的 extra["smb_share"] 取共享名。
fn smb_share_of(state: &AppState, sid: SessionId) -> Result<String, String> {
    state
        .store
        .as_ref()
        .and_then(|st| {
            state
                .runtime
                .session_manager()
                .sessions()
                .into_iter()
                .find(|x| x.id == sid)
                .and_then(|x| st.profile(x.profile_id))
        })
        .and_then(|p| p.options.extra.get("smb_share").cloned())
        .ok_or_else(|| "未指定 SMB 共享".to_string())
}

// ─── Tauri command wrappers ──────────────────────────────────────────────

pub async fn smb_list_shares(state: &AppState, sid: String) -> Result<Vec<String>, String> {
    smb_list_shares_inner(&state, sid).await
}

pub async fn smb_list_dir(
    state: &AppState,
    sid: String,
    path: String,
) -> Result<SmbListingDto, String> {
    smb_list_dir_inner(&state, sid, path).await
}

pub async fn smb_read_file(
    state: &AppState,
    sid: String,
    path: String,
) -> Result<FileContentDto, String> {
    smb_read_file_inner(&state, sid, path).await
}

pub async fn smb_write_file(
    state: &AppState,
    sid: String,
    path: String,
    content: String,
) -> Result<(), String> {
    smb_write_file_inner(&state, sid, path, content).await
}

// ─── 文件操作（mkdir / rename / remove）与流式下载 ──────────────────────

/// 新建 SMB 目录。
pub(crate) async fn smb_mkdir_impl(
    state: &AppState,
    sid: String,
    path: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    let path = smb_path(&path);
    no_crlf(&path, "目录路径")?;
    if path.is_empty() {
        return Err("目录路径不能为空".into());
    }
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    guard
        .create_dir(&share, &path)
        .await
        .map_err(|e| e.to_string())
}

/// 重命名 / 同共享内移动 SMB 文件或目录。
pub(crate) async fn smb_rename_impl(
    state: &AppState,
    sid: String,
    from: String,
    to: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    let from = smb_path(&from);
    let to = smb_path(&to);
    no_crlf(&from, "源路径")?;
    no_crlf(&to, "目标路径")?;
    if from.is_empty() || to.is_empty() {
        return Err("源路径与目标路径不能为空".into());
    }
    if from == to {
        return Ok(());
    }
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    guard
        .rename(&share, &from, &to)
        .await
        .map_err(|e| e.to_string())
}

/// 删除 SMB 文件 / 空目录 / 目录（递归）；链接只删链接本身。
pub(crate) async fn smb_remove_impl(
    state: &AppState,
    sid: String,
    path: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    let path = smb_path(&path);
    no_crlf(&path, "路径")?;
    if path.is_empty() {
        return Err("不能删除共享根目录".into());
    }
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    guard.remove(&share, &path).await.map_err(|e| e.to_string())
}

/// 登记 SMB 任务：新任务由注册表分配 id，重跑沿用原 id（保留历史与中止意图）。
#[allow(clippy::too_many_arguments)]
fn begin_download(
    state: &AppState,
    existing: Option<TransferId>,
    op: TransferOp,
    sid: SessionId,
    name: String,
    local: String,
    remote: String,
    total: u64,
) -> TransferId {
    let registry = state.runtime.transfers();
    let id = existing.unwrap_or_else(|| {
        registry.begin_new(
            op,
            sid,
            "smb",
            jsh_core::TransferDirection::Download,
            name,
            local,
            remote,
            total,
            // SMB 下载当前不可按偏移续读：恢复/重试都从头开始（明确标记，不假装续传）。
            false,
        )
    });
    registry.begin_existing(id);
    id
}

/// 中止收尾：按意图落成 paused/cancelled，返回给前端的中性提示。
fn settle_abort(state: &AppState, id: TransferId) -> String {
    let registry = state.runtime.transfers();
    let msg = match registry.abort_handle(id).and_then(|a| a.intent()) {
        Some(crate::transfers::AbortIntent::Pause) => "传输已暂停（SMB 不可续传，恢复将从头开始）",
        _ => "传输已取消",
    };
    registry.finish_aborted(id);
    msg.to_string()
}

/// 单文件流式下载：SMB 分块读取 → 本地文件分块写入，内存占用与文件大小无关。
pub(crate) async fn smb_download_file_impl(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_path: String,
    existing: Option<TransferId>,
) -> Result<SmbDownloadDto, String> {
    let sid = parse_sid(&sid)?;
    let remote = smb_path(&remote_path);
    no_crlf(&remote, "远端文件路径")?;
    if remote.is_empty() {
        return Err("远端文件路径不能为空".into());
    }
    crate::commands::validate_local_path(&local_path)?;
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;
    // 打开前先查大小用于显示总进度；查询失败不影响下载（total 随写入增长）。
    let total = guard
        .stat(&share, &remote)
        .await
        .map(|st| st.size)
        .unwrap_or(0);
    let id = begin_download(
        state,
        existing,
        TransferOp::SmbDownload {
            sid,
            remote: remote.clone(),
            local: local_path.clone().into(),
        },
        sid,
        file_name_of(&remote),
        local_path.clone(),
        remote.clone(),
        total,
    );
    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        return Err(settle_abort(state, id));
    }
    let mut written = 0u64;
    let result = download_one(
        &mut guard,
        &share,
        &remote,
        Path::new(&local_path),
        &mut |done| {
            written = done;
            registry.progress(id, done, total.max(done));
        },
        &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
    )
    .await;
    match result {
        Ok(bytes) => {
            registry.complete(id);
            tracing::info!("smb_download_file: {remote} -> {local_path} ({bytes} bytes)");
            Ok(SmbDownloadDto {
                files: 1,
                bytes,
                skipped: 0,
            })
        }
        Err(DownloadError::Aborted) => {
            let _ = written;
            Err(settle_abort(state, id))
        }
        Err(DownloadError::Failed(e)) => {
            registry.fail(id, e.clone());
            Err(e)
        }
    }
}

/// 目录递归下载：逐层列目录、逐文件流式写盘；目录链接跳过并计数。
pub(crate) async fn smb_download_dir_impl(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_dir: String,
    existing: Option<TransferId>,
) -> Result<SmbDownloadDto, String> {
    let sid = parse_sid(&sid)?;
    let remote_root = smb_path(&remote_path);
    no_crlf(&remote_root, "远端目录路径")?;
    crate::commands::validate_local_path(&local_dir)?;
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;

    let id = begin_download(
        state,
        existing,
        TransferOp::SmbDownloadDir {
            sid,
            remote: remote_root.clone(),
            local: local_dir.clone().into(),
        },
        sid,
        file_name_of(&remote_root),
        local_dir.clone(),
        remote_root.clone(),
        0,
    );
    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);

    let mut out = SmbDownloadDto {
        files: 0,
        bytes: 0,
        skipped: 0,
    };
    // 聚合进度：文件大小在列目录时已知，done/total 跨文件累计。
    let mut total = 0u64;
    let mut done = 0u64;
    let mut stack = vec![(remote_root.clone(), PathBuf::from(&local_dir))];
    while let Some((remote, local)) = stack.pop() {
        if abort.as_ref().is_some_and(|a| a.is_aborted()) {
            return Err(settle_abort(state, id));
        }
        if let Err(e) = tokio::fs::create_dir_all(&local).await {
            let msg = format!("创建本地目录失败（{}）: {e}", local.display());
            return Err(fail_transfer(registry.as_ref(), id, msg));
        }
        let entries = match guard.list_dir(&share, &remote).await {
            Ok(e) => e,
            Err(e) => {
                let msg = format!("列目录失败（{remote}）: {e}");
                return Err(fail_transfer(registry.as_ref(), id, msg));
            }
        };
        for e in entries {
            if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                return Err(settle_abort(state, id));
            }
            let child = match local_child_path(&local, &e.name) {
                Ok(p) => p,
                Err(msg) => return Err(fail_transfer(registry.as_ref(), id, msg)),
            };
            if e.is_dir {
                if e.is_link {
                    // 不跟随目录链接：可能指向共享外或形成环，整棵下载会失控。
                    out.skipped += 1;
                    tracing::warn!("smb_download_dir: 跳过目录链接 {}", e.path);
                } else {
                    stack.push((e.path, child));
                }
            } else {
                total = total.saturating_add(e.size);
                let base = done;
                let result = download_one(
                    &mut guard,
                    &share,
                    &e.path,
                    &child,
                    &mut |file_done| {
                        registry.progress(id, base + file_done, total.max(base + file_done));
                    },
                    &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
                )
                .await;
                match result {
                    Ok(bytes) => {
                        done += bytes;
                        out.bytes += bytes;
                        out.files += 1;
                        registry.progress(id, done, total.max(done));
                    }
                    Err(DownloadError::Aborted) => return Err(settle_abort(state, id)),
                    Err(DownloadError::Failed(e)) => {
                        return Err(fail_transfer(registry.as_ref(), id, e));
                    }
                }
            }
        }
    }
    registry.complete(id);
    tracing::info!(
        "smb_download_dir: {remote_root} -> {local_dir} (files={} bytes={} skipped={})",
        out.files,
        out.bytes,
        out.skipped
    );
    Ok(out)
}

/// 单个文件下载中止/失败的区分：两者都清理临时文件并保留已有目标。
#[derive(Debug)]
enum DownloadError {
    Aborted,
    Failed(String),
}

/// 与目标同目录的短随机临时文件名（固定 26 字节，避免长文件名触发 ENAMETOOLONG）。
fn download_part_path(local: &Path) -> PathBuf {
    let parent = local
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!(".jsh-{:016x}.part", rand::random::<u64>()))
}

async fn create_download_part(local: &Path) -> std::io::Result<(PathBuf, tokio::fs::File)> {
    for _ in 0..8 {
        let temp = download_part_path(local);
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .await
        {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "随机临时文件名冲突",
    ))
}

/// 原子替换目标文件：
/// - Unix: `rename` 原子覆盖；
/// - Windows: 先尝试 `rename`（MoveFileEx 替换），目标存在但被占用等情况回退为
///   “目标→同目录随机备份→临时→目标”，成功后删备份、失败恢复备份。
async fn replace_file_atomic(temp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        tokio::fs::rename(temp, dest).await
    }
    #[cfg(windows)]
    {
        match tokio::fs::rename(temp, dest).await {
            Ok(()) => Ok(()),
            Err(first_err) => {
                let is_file = tokio::fs::symlink_metadata(dest)
                    .await
                    .map(|m| m.is_file())
                    .unwrap_or(false);
                if !is_file {
                    return Err(first_err);
                }
                let parent = dest
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let mut backup =
                    parent.join(format!(".jsh-bak-{:016x}.tmp", rand::random::<u64>()));
                for _ in 0..8 {
                    if !tokio::fs::try_exists(&backup).await.unwrap_or(false) {
                        break;
                    }
                    backup = parent.join(format!(".jsh-bak-{:016x}.tmp", rand::random::<u64>()));
                }
                tokio::fs::rename(dest, &backup).await?;
                match tokio::fs::rename(temp, dest).await {
                    Ok(()) => {
                        let _ = tokio::fs::remove_file(&backup).await;
                        Ok(())
                    }
                    Err(second_err) => {
                        let _ = tokio::fs::rename(&backup, dest).await;
                        Err(second_err)
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
trait DownloadChunkSource: Send {
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, String>>;
}

#[async_trait::async_trait]
impl DownloadChunkSource for jsh_smb::SmbDownload {
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, String>> {
        jsh_smb::SmbDownload::next_chunk(self)
            .await
            .map(|r| r.map_err(|e| e.to_string()))
    }
}

/// 从分块源流式写入同目录临时文件，成功后才原子替换目标；
/// 失败/取消都会清理临时文件并保持目标原样。
async fn download_from_source(
    remote: &str,
    source: &mut dyn DownloadChunkSource,
    local: &Path,
    on_progress: &mut (dyn FnMut(u64) + Send),
    cancel: &(dyn Fn() -> bool + Send + Sync),
) -> Result<u64, DownloadError> {
    if cancel() {
        return Err(DownloadError::Aborted);
    }
    let (temp_path, mut file) = create_download_part(local).await.map_err(|e| {
        DownloadError::Failed(format!("创建本地临时文件失败（{}）: {e}", local.display()))
    })?;
    let result: Result<u64, DownloadError> = async {
        let mut written = 0u64;
        while let Some(chunk) = source.next_chunk().await {
            if cancel() {
                return Err(DownloadError::Aborted);
            }
            let chunk = chunk
                .map_err(|e| DownloadError::Failed(format!("读取远端文件失败（{remote}）: {e}")))?;
            if let Err(e) = file.write_all(&chunk).await {
                return Err(DownloadError::Failed(format!(
                    "写入本地文件失败（{}）: {e}",
                    local.display()
                )));
            }
            written += chunk.len() as u64;
            on_progress(written);
        }
        if cancel() {
            return Err(DownloadError::Aborted);
        }
        if let Err(e) = file.flush().await {
            return Err(DownloadError::Failed(format!(
                "写入本地文件失败（{}）: {e}",
                local.display()
            )));
        }
        if let Err(e) = file.sync_all().await {
            return Err(DownloadError::Failed(format!(
                "写入本地文件失败（{}）: {e}",
                local.display()
            )));
        }
        Ok(written)
    }
    .await;

    // Windows 下必须先关闭临时文件句柄再删除/替换。
    drop(file);
    match result {
        Ok(written) => match replace_file_atomic(&temp_path, local).await {
            Ok(()) => Ok(written),
            Err(e) => {
                let _ = tokio::fs::remove_file(&temp_path).await;
                Err(DownloadError::Failed(format!(
                    "替换本地文件失败（{}）: {e}",
                    local.display()
                )))
            }
        },
        Err(e) => {
            let _ = tokio::fs::remove_file(&temp_path).await;
            Err(e)
        }
    }
}

/// 流式写单个 SMB 文件到本地临时文件，成功后再原子替换目标。
async fn download_one(
    guard: &mut jsh_smb::SmbSession,
    share: &str,
    remote: &str,
    local: &Path,
    on_progress: &mut (dyn FnMut(u64) + Send),
    cancel: &(dyn Fn() -> bool + Send + Sync),
) -> Result<u64, DownloadError> {
    if cancel() {
        // 取消/暂停必须先于创建临时文件，避免已取消任务破坏目标。
        return Err(DownloadError::Aborted);
    }
    let mut dl = guard
        .open_download(share, remote)
        .await
        .map_err(|e| DownloadError::Failed(format!("打开远端文件失败（{remote}）: {e}")))?;
    if cancel() {
        drop(dl);
        return Err(DownloadError::Aborted);
    }
    download_from_source(remote, &mut dl, local, on_progress, cancel).await
}

/// 远端条目名 → 本地文件名前的安全校验：拒绝路径穿越与本地文件系统非法名。
fn local_entry_name(name: &str) -> Result<&str, String> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(format!("远端条目名为空或非法: {name:?}"));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(format!("远端条目名含路径分隔符，已中止: {name}"));
    }
    if name.chars().any(char::is_control) {
        return Err(format!("远端条目名含控制字符，已中止: {name:?}"));
    }
    #[cfg(windows)]
    {
        if name
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return Err(format!("远端条目名含 Windows 非法字符，已中止: {name}"));
        }
        if name.ends_with('.') || name.ends_with(' ') {
            return Err(format!(
                "远端条目名以点或空格结尾，Windows 无法保存: {name:?}"
            ));
        }
        let stem = name
            .split('.')
            .next()
            .unwrap_or(name)
            .trim_end()
            .to_ascii_uppercase();
        const RESERVED: [&str; 22] = [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];
        if RESERVED.contains(&stem.as_str()) {
            return Err(format!("远端条目名是 Windows 保留设备名，已中止: {name}"));
        }
    }
    Ok(name)
}

/// 组合本地子路径并执行远端条目名校验；错误由调用方登记失败终态。
fn local_child_path(local: &Path, name: &str) -> Result<PathBuf, String> {
    local_entry_name(name).map(|n| local.join(n))
}

pub async fn smb_mkdir(state: &AppState, sid: String, path: String) -> Result<(), String> {
    smb_mkdir_impl(&state, sid, path).await
}

pub async fn smb_rename(
    state: &AppState,
    sid: String,
    from: String,
    to: String,
) -> Result<(), String> {
    smb_rename_impl(&state, sid, from, to).await
}

pub async fn smb_remove(state: &AppState, sid: String, path: String) -> Result<(), String> {
    smb_remove_impl(&state, sid, path).await
}

pub async fn smb_download_file(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_path: String,
) -> Result<SmbDownloadDto, String> {
    smb_download_file_impl(&state, sid, remote_path, local_path, None).await
}

pub async fn smb_download_dir(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_dir: String,
) -> Result<SmbDownloadDto, String> {
    smb_download_dir_impl(&state, sid, remote_path, local_dir, None).await
}

/// 登记一条 SMB 上传任务到统一传输中心。
#[allow(clippy::too_many_arguments)]
fn begin_upload(
    state: &AppState,
    existing: Option<TransferId>,
    op: TransferOp,
    sid: SessionId,
    name: String,
    local: String,
    remote: String,
    total: u64,
) -> TransferId {
    let registry = state.runtime.transfers();
    let id = existing.unwrap_or_else(|| {
        registry.begin_new(
            op,
            sid,
            "smb",
            jsh_core::TransferDirection::Upload,
            name,
            local,
            remote,
            total,
            false,
        )
    });
    registry.begin_existing(id);
    id
}

/// 单个文件上传中止/失败的区分。
enum UploadError {
    Aborted,
    Failed(String),
}

/// 流式上传分块大小：每次只读一块，内存占用与文件大小无关。
const UPLOAD_CHUNK_SIZE: usize = 64 * 1024;

/// 目录上传边界：默认值远高于常见目录，同时保留防失控递归的上限；可用环境变量覆盖。
const DEFAULT_UPLOAD_MAX_DEPTH: usize = 256;
const DEFAULT_UPLOAD_MAX_FILES: u64 = 1_000_000;
const ENV_UPLOAD_MAX_DEPTH: &str = "JSH_SMB_UPLOAD_MAX_DEPTH";
const ENV_UPLOAD_MAX_FILES: &str = "JSH_SMB_UPLOAD_MAX_FILES";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UploadLimits {
    max_depth: usize,
    max_files: u64,
}

impl UploadLimits {
    fn from_env() -> Self {
        Self::from_getter(|key| std::env::var(key).ok())
    }

    fn from_getter(get: impl Fn(&str) -> Option<String>) -> Self {
        let max_depth = get(ENV_UPLOAD_MAX_DEPTH)
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_UPLOAD_MAX_DEPTH);
        let max_files = get(ENV_UPLOAD_MAX_FILES)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_UPLOAD_MAX_FILES);
        Self {
            max_depth,
            max_files,
        }
    }
}

/// 流式上传单个本地文件到 SMB：按 64KB 分块读取并写入，不把整文件读入内存。
/// 取消/失败时中止远端写句柄。
async fn upload_file_streaming(
    guard: &mut jsh_smb::SmbSession,
    share: &str,
    local: &Path,
    remote: &str,
    on_progress: &mut (dyn FnMut(u64) + Send),
    cancel: &(dyn Fn() -> bool + Send + Sync),
) -> Result<u64, UploadError> {
    if cancel() {
        return Err(UploadError::Aborted);
    }
    let mut file = tokio::fs::File::open(local)
        .await
        .map_err(|e| UploadError::Failed(format!("读取本地文件失败 {}: {e}", local.display())))?;
    let meta = file
        .metadata()
        .await
        .map_err(|e| UploadError::Failed(format!("读取本地文件失败 {}: {e}", local.display())))?;
    if !meta.is_file() {
        return Err(UploadError::Failed(format!(
            "上传源不是普通文件: {}",
            local.display()
        )));
    }
    let mut upload = guard
        .open_upload(share, remote)
        .await
        .map_err(|e| UploadError::Failed(format!("上传 {remote} 失败: {e}")))?;
    let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
    let mut written = 0u64;
    loop {
        if cancel() {
            let _ = upload.abort().await;
            return Err(UploadError::Aborted);
        }
        let n = match file.read(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                let _ = upload.abort().await;
                return Err(UploadError::Failed(format!(
                    "读取本地文件失败 {}: {e}",
                    local.display()
                )));
            }
        };
        if n == 0 {
            break;
        }
        if let Err(e) = upload.write_chunk(&buf[..n]).await {
            let _ = upload.abort().await;
            return Err(UploadError::Failed(format!("上传 {remote} 失败: {e}")));
        }
        written += n as u64;
        on_progress(written);
    }
    if cancel() {
        let _ = upload.abort().await;
        return Err(UploadError::Aborted);
    }
    upload
        .finish()
        .await
        .map_err(|e| UploadError::Failed(format!("上传 {remote} 失败: {e}")))
}

/// 单文件上传：流式读取本地文件并写入 SMB 共享（不整文件入内存）。
pub(crate) async fn smb_upload_file_impl(
    state: &AppState,
    sid: String,
    local_path: String,
    remote_path: String,
    existing: Option<TransferId>,
) -> Result<SmbDownloadDto, String> {
    let sid = parse_sid(&sid)?;
    crate::commands::validate_local_path(&local_path)?;
    let remote = smb_path(&remote_path);
    no_crlf(&remote, "远端文件路径")?;
    if remote.is_empty() {
        return Err("远端文件路径不能为空".into());
    }
    let meta = tokio::fs::symlink_metadata(&local_path)
        .await
        .map_err(|e| format!("读取本地文件失败: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err("拒绝上传符号链接".into());
    }
    if !meta.is_file() {
        return Err("请选择普通文件上传".into());
    }
    let total = meta.len();
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let id = begin_upload(
        state,
        existing,
        TransferOp::SmbUpload {
            sid,
            local: local_path.clone().into(),
            remote: remote.clone(),
        },
        sid,
        file_name_of(&remote),
        local_path.clone(),
        remote.clone(),
        total,
    );
    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        return Err(settle_abort(state, id));
    }
    let mut guard = s.lock().await;
    let result = upload_file_streaming(
        &mut guard,
        &share,
        Path::new(&local_path),
        &remote,
        &mut |done| {
            registry.progress(id, done, total.max(done));
        },
        &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
    )
    .await;
    match result {
        Ok(bytes) => {
            registry.progress(id, bytes, total.max(bytes));
            registry.complete(id);
            tracing::info!("smb_upload_file: {local_path} -> {remote} ({bytes} bytes)");
            Ok(SmbDownloadDto {
                files: 1,
                bytes,
                skipped: 0,
            })
        }
        Err(UploadError::Aborted) => Err(settle_abort(state, id)),
        Err(UploadError::Failed(msg)) => {
            registry.fail(id, msg.clone());
            Err(msg)
        }
    }
}

/// 目录上传文件数超限时统一使用明确原因，记录到报告而不是中止整棵目录树。
fn upload_entry_limit_error(max_files: u64) -> String {
    format!("目录文件数超过上限（最多 {max_files} 个），已跳过后续文件")
}

/// 目录条目读取错误映射：ReadDir::next_entry 的错误必须返回给调用方，不能当作读到末尾。
fn map_dir_entry_error(e: std::io::Error) -> String {
    format!("读取本地目录条目失败: {e}")
}

/// 目录递归上传：本地目录树逐项建远端目录并写入文件（跳过符号链接，防越界与循环）。
pub(crate) async fn smb_upload_dir_impl(
    state: &AppState,
    sid: String,
    local_dir: String,
    remote_parent: String,
    existing: Option<TransferId>,
) -> Result<SmbDownloadDto, String> {
    let limits = UploadLimits::from_env();
    let sid = parse_sid(&sid)?;
    crate::commands::validate_local_path(&local_dir)?;
    let root_path = PathBuf::from(&local_dir);
    let root_meta = tokio::fs::symlink_metadata(&root_path)
        .await
        .map_err(|e| format!("读取本地目录失败: {e}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("请选择普通本地目录上传".into());
    }
    let dir_name = root_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| "无法识别目录名".to_string())?;
    let parent_norm = smb_path(&remote_parent);
    no_crlf(&parent_norm, "远端目标目录")?;
    let remote_root = if parent_norm.is_empty() {
        dir_name.clone()
    } else {
        format!("{parent_norm}/{dir_name}")
    };

    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let id = begin_upload(
        state,
        existing,
        TransferOp::SmbUploadDir {
            sid,
            local: root_path.clone(),
            remote: remote_root.clone(),
        },
        sid,
        dir_name,
        local_dir.clone(),
        remote_root.clone(),
        0,
    );
    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);

    let mut out = SmbDownloadDto {
        files: 0,
        bytes: 0,
        skipped: 0,
    };
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root_path, remote_root.clone(), 0)];
    let mut guard = s.lock().await;
    let mut files_seen = 0u64;

    while let Some((cur_local, cur_remote, depth)) = stack.pop() {
        if abort.as_ref().is_some_and(|a| a.is_aborted()) {
            return Err(settle_abort(state, id));
        }
        if depth > limits.max_depth {
            out.skipped += 1;
            tracing::warn!(
                "smb_upload_dir: 跳过超深目录 {}（depth={} > {}）",
                cur_remote,
                depth,
                limits.max_depth
            );
            continue;
        }
        // 目标目录不存在则创建；已存在忽略错误继续写入子项。
        let _ = guard.create_dir(&share, &cur_remote).await;
        let mut rd = match tokio::fs::read_dir(&cur_local).await {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("读取本地目录失败 {}: {e}", cur_local.display());
                return Err(fail_transfer(registry.as_ref(), id, msg));
            }
        };
        loop {
            let entry = match rd.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(e) => {
                    let msg = map_dir_entry_error(e);
                    return Err(fail_transfer(registry.as_ref(), id, msg));
                }
            };
            if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                return Err(settle_abort(state, id));
            }
            let ft = match entry.file_type().await {
                Ok(ft) => ft,
                Err(e) => {
                    let msg = format!("读取本地目录项类型失败: {e}");
                    return Err(fail_transfer(registry.as_ref(), id, msg));
                }
            };
            if ft.is_symlink() {
                out.skipped += 1;
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.is_empty() {
                continue;
            }
            let child_remote = format!("{cur_remote}/{name}");
            if ft.is_dir() {
                stack.push((entry.path(), child_remote, depth + 1));
            } else if ft.is_file() {
                if files_seen >= limits.max_files {
                    out.skipped += 1;
                    continue;
                }
                files_seen += 1;
                let base = out.bytes;
                let result = upload_file_streaming(
                    &mut guard,
                    &share,
                    &entry.path(),
                    &child_remote,
                    &mut |done| {
                        let total = base + done;
                        registry.progress(id, total, total);
                    },
                    &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
                )
                .await;
                match result {
                    Ok(bytes) => {
                        out.files += 1;
                        out.bytes += bytes;
                        registry.progress(id, out.bytes, out.bytes);
                    }
                    Err(UploadError::Aborted) => return Err(settle_abort(state, id)),
                    Err(UploadError::Failed(msg)) => {
                        return Err(fail_transfer(registry.as_ref(), id, msg));
                    }
                }
            }
        }
    }

    registry.complete(id);
    tracing::info!(
        "smb_upload_dir: {local_dir} -> {remote_root} ({} files, {} bytes, {} skipped)",
        out.files,
        out.bytes,
        out.skipped
    );
    Ok(out)
}

pub async fn smb_upload_file(
    state: &AppState,
    sid: String,
    local_path: String,
    remote_path: String,
) -> Result<SmbDownloadDto, String> {
    smb_upload_file_impl(&state, sid, local_path, remote_path, None).await
}

pub async fn smb_upload_dir(
    state: &AppState,
    sid: String,
    local_dir: String,
    remote_parent: String,
) -> Result<SmbDownloadDto, String> {
    smb_upload_dir_impl(&state, sid, local_dir, remote_parent, None).await
}

// ─── SMB 目录递归传输（完整成功/跳过/失败统计）────────────────────────────

fn smb_issue(path: impl Into<String>, kind: &str, reason: impl Into<String>) -> TransferIssueDto {
    TransferIssueDto {
        path: path.into(),
        kind: kind.to_string(),
        reason: reason.into(),
    }
}

/// SMB 目录传输收尾：有失败项时返回完整报告，同时把任务终态标记为 failed。
fn settle_smb_tree(
    state: &AppState,
    id: TransferId,
    result: Result<TreeTransferReportDto, String>,
) -> Result<TreeTransferReportDto, String> {
    match result {
        Ok(report) => {
            let registry = state.runtime.transfers();
            match report.failure_summary() {
                Some(summary) => registry.fail(id, summary),
                None => registry.complete(id),
            }
            Ok(report)
        }
        Err(e) => Err(e),
    }
}

/// SMB 目录递归下载（完整统计；单项失败记录后继续，符号链接跳过不跟随）。
pub async fn smb_download_tree(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_dir: String,
) -> Result<TreeTransferReportDto, String> {
    smb_download_tree_impl(&state, sid, remote_path, local_dir, None).await
}

pub(crate) async fn smb_download_tree_impl(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_dir: String,
    existing: Option<TransferId>,
) -> Result<TreeTransferReportDto, String> {
    let sid = parse_sid(&sid)?;
    let remote_root = smb_path(&remote_path);
    no_crlf(&remote_root, "远端目录路径")?;
    crate::commands::validate_local_path(&local_dir)?;
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let mut guard = s.lock().await;

    let id = begin_download(
        state,
        existing,
        TransferOp::SmbDownloadTree {
            sid,
            remote: remote_root.clone(),
            local: local_dir.clone().into(),
        },
        sid,
        file_name_of(&remote_root),
        local_dir.clone(),
        remote_root.clone(),
        0,
    );
    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);

    let run: Result<TreeTransferReportDto, String> = async {
        let mut report = TreeTransferReportDto::default();
        if abort.as_ref().is_some_and(|a| a.is_aborted()) {
            let msg = settle_abort(state, id);
            return Err(msg);
        }
        let mut total = 0u64;
        let mut done = 0u64;
        let mut stack = vec![(remote_root.clone(), PathBuf::from(&local_dir), 0usize)];
        const MAX_DEPTH: usize = 64;
        while let Some((remote, local, depth)) = stack.pop() {
            if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                let msg = settle_abort(state, id);
                return Err(msg);
            }
            if depth > MAX_DEPTH {
                report.skipped_other += 1;
                report.skipped.push(smb_issue(
                    remote.clone(),
                    "directory",
                    format!("目录层级超过上限（{MAX_DEPTH}）"),
                ));
                continue;
            }
            if let Err(e) = tokio::fs::create_dir_all(&local).await {
                let msg = format!("创建本地目录失败（{}）: {e}", local.display());
                if depth == 0 {
                    return Err(fail_transfer(registry.as_ref(), id, msg));
                }
                report
                    .failed
                    .push(smb_issue(remote.clone(), "directory", msg));
                continue;
            }
            let entries = match guard.list_dir(&share, &remote).await {
                Ok(e) => e,
                Err(e) => {
                    let msg = format!("列目录失败（{remote}）: {e}");
                    if depth == 0 {
                        return Err(fail_transfer(registry.as_ref(), id, msg));
                    }
                    report
                        .failed
                        .push(smb_issue(remote.clone(), "directory", msg));
                    continue;
                }
            };
            for e in entries {
                if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                    let msg = settle_abort(state, id);
                    return Err(msg);
                }
                if e.name == "." || e.name == ".." {
                    continue;
                }
                let child = match local_child_path(&local, &e.name) {
                    Ok(p) => p,
                    Err(reason) => {
                        report.skipped_other += 1;
                        report.skipped.push(smb_issue(e.path, "other", reason));
                        continue;
                    }
                };
                if e.is_dir {
                    if e.is_link {
                        report.skipped_links += 1;
                        report
                            .skipped
                            .push(smb_issue(e.path, "link", "符号链接不跟随"));
                    } else {
                        report.directories += 1;
                        stack.push((e.path, child, depth + 1));
                    }
                } else {
                    total = total.saturating_add(e.size);
                    let base = done;
                    let entry_path = e.path.clone();
                    let result = download_one(
                        &mut guard,
                        &share,
                        &entry_path,
                        &child,
                        &mut |file_done| {
                            registry.progress(id, base + file_done, total.max(base + file_done));
                        },
                        &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
                    )
                    .await;
                    match result {
                        Ok(bytes) => {
                            done += bytes;
                            report.bytes += bytes;
                            report.files += 1;
                            registry.progress(id, done, total.max(done));
                        }
                        Err(DownloadError::Aborted) => {
                            let msg = settle_abort(state, id);
                            return Err(msg);
                        }
                        Err(DownloadError::Failed(e)) => {
                            report.failed.push(smb_issue(entry_path, "file", e));
                        }
                    }
                }
            }
        }
        Ok(report)
    }
    .await;
    let result = settle_smb_tree(state, id, run);
    if let Ok(r) = &result {
        tracing::info!(
            "smb_download_tree: {remote_root} -> {local_dir} (files={} failed={} skipped={})",
            r.files,
            r.failed.len(),
            r.skipped.len()
        );
    }
    result.map_err(|e| {
        // 未由协议层落终态的错误（如根目录列失败）统一标记 failed。
        let active = registry
            .get(id)
            .map(|r| matches!(r.state.as_str(), "running" | "queued"))
            .unwrap_or(false);
        if active {
            registry.fail(id, e.clone());
        }
        e
    })
}

/// SMB 目录递归上传（完整统计；单项失败记录后继续）。
pub async fn smb_upload_tree(
    state: &AppState,
    sid: String,
    local_dir: String,
    remote_parent: String,
) -> Result<TreeTransferReportDto, String> {
    smb_upload_tree_impl(&state, sid, local_dir, remote_parent, None).await
}

pub(crate) async fn smb_upload_tree_impl(
    state: &AppState,
    sid: String,
    local_dir: String,
    remote_parent: String,
    existing: Option<TransferId>,
) -> Result<TreeTransferReportDto, String> {
    let limits = UploadLimits::from_env();
    let sid = parse_sid(&sid)?;
    crate::commands::validate_local_path(&local_dir)?;
    let root_path = PathBuf::from(&local_dir);
    let root_meta = tokio::fs::symlink_metadata(&root_path)
        .await
        .map_err(|e| format!("读取本地目录失败: {e}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("请选择普通本地目录上传".into());
    }
    let dir_name = root_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| "无法识别目录名".to_string())?;
    let parent_norm = smb_path(&remote_parent);
    no_crlf(&parent_norm, "远端目标目录")?;
    let remote_root = if parent_norm.is_empty() {
        dir_name.clone()
    } else {
        format!("{parent_norm}/{dir_name}")
    };
    let share = smb_share_of(state, sid)?;
    let s = smb_session(state, sid).await?;
    let id = begin_upload(
        state,
        existing,
        TransferOp::SmbUploadTree {
            sid,
            local: root_path.clone(),
            remote: remote_root.clone(),
        },
        sid,
        dir_name,
        local_dir.clone(),
        remote_root.clone(),
        0,
    );
    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);
    let mut guard = s.lock().await;

    let run: Result<TreeTransferReportDto, String> = async {
        let mut report = TreeTransferReportDto::default();
        let mut stack: Vec<(PathBuf, String, usize)> = vec![(root_path, remote_root.clone(), 0)];
        let mut files_seen = 0u64;
        while let Some((cur_local, cur_remote, depth)) = stack.pop() {
            if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                let msg = settle_abort(state, id);
                return Err(msg);
            }
            if depth > limits.max_depth {
                let reason = format!("目录层级超过上限（{}）", limits.max_depth);
                report.skipped_other += 1;
                report
                    .skipped
                    .push(smb_issue(cur_remote, "directory", reason));
                continue;
            }
            if let Err(create_err) = guard.create_dir(&share, &cur_remote).await {
                // MKD 对已存在目录会失败：列目录确认存在即可继续，否则记录失败并跳过子树。
                if guard.list_dir(&share, &cur_remote).await.is_err() {
                    let msg = format!("创建远端目录失败（{cur_remote}）: {create_err}");
                    if depth == 0 {
                        return Err(fail_transfer(registry.as_ref(), id, msg));
                    }
                    report.failed.push(smb_issue(cur_remote, "directory", msg));
                    continue;
                }
            }
            let mut rd = match tokio::fs::read_dir(&cur_local).await {
                Ok(r) => r,
                Err(e) => {
                    let msg = format!("读取本地目录失败 {}: {e}", cur_local.display());
                    if depth == 0 {
                        return Err(fail_transfer(registry.as_ref(), id, msg));
                    }
                    report.failed.push(smb_issue(cur_remote, "directory", msg));
                    continue;
                }
            };
            loop {
                if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                    let msg = settle_abort(state, id);
                    return Err(msg);
                }
                let entry = match rd.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(e) => {
                        report.failed.push(smb_issue(
                            cur_remote.clone(),
                            "directory",
                            map_dir_entry_error(e),
                        ));
                        break;
                    }
                };
                let ft = match entry.file_type().await {
                    Ok(ft) => ft,
                    Err(e) => {
                        report.failed.push(smb_issue(
                            entry.path().to_string_lossy().to_string(),
                            "entry",
                            format!("读取本地目录项类型失败: {e}"),
                        ));
                        continue;
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if ft.is_symlink() {
                    report.skipped_links += 1;
                    report.skipped.push(smb_issue(
                        entry.path().to_string_lossy().to_string(),
                        "link",
                        "符号链接不跟随",
                    ));
                    continue;
                }
                if name.is_empty() || name.contains(['\r', '\n', '\0']) {
                    report.skipped_other += 1;
                    report.skipped.push(smb_issue(
                        entry.path().to_string_lossy().to_string(),
                        "other",
                        "文件名非法",
                    ));
                    continue;
                }
                let child_remote = format!("{cur_remote}/{name}");
                if ft.is_dir() {
                    report.directories += 1;
                    stack.push((entry.path(), child_remote, depth + 1));
                } else if ft.is_file() {
                    if files_seen >= limits.max_files {
                        report.skipped_other += 1;
                        report.skipped.push(smb_issue(
                            child_remote,
                            "file",
                            upload_entry_limit_error(limits.max_files),
                        ));
                        continue;
                    }
                    files_seen += 1;
                    let base = report.bytes;
                    let result = upload_file_streaming(
                        &mut guard,
                        &share,
                        &entry.path(),
                        &child_remote,
                        &mut |done| {
                            let total = base + done;
                            registry.progress(id, total, total);
                        },
                        &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
                    )
                    .await;
                    match result {
                        Ok(bytes) => {
                            report.files += 1;
                            report.bytes += bytes;
                            registry.progress(id, report.bytes, report.bytes);
                        }
                        Err(UploadError::Aborted) => {
                            let msg = settle_abort(state, id);
                            return Err(msg);
                        }
                        Err(UploadError::Failed(msg)) => {
                            report.failed.push(smb_issue(child_remote, "file", msg));
                        }
                    }
                } else {
                    report.skipped_other += 1;
                    report.skipped.push(smb_issue(
                        entry.path().to_string_lossy().to_string(),
                        "other",
                        "不是普通文件或目录",
                    ));
                }
            }
        }
        Ok(report)
    }
    .await;
    let result = settle_smb_tree(state, id, run);
    if let Ok(r) = &result {
        tracing::info!(
            "smb_upload_tree: {local_dir} -> {remote_root} (files={} failed={} skipped={})",
            r.files,
            r.failed.len(),
            r.skipped.len()
        );
    }
    result.map_err(|e| {
        let active = registry
            .get(id)
            .map(|r| matches!(r.state.as_str(), "running" | "queued"))
            .unwrap_or(false);
        if active {
            registry.fail(id, e.clone());
        }
        e
    })
}

// ─── SMB WMI 交互式终端（DCOM/WMI 命令执行 + SMB 临时输出回读） ────────────

/// 挂载并启动 WMI 交互式终端任务：消费前端键盘输入，行提交后经 DCOM/WMI 执行并回显结果。
fn spawn_wmi_shell(
    state: &AppState,
    sid: SessionId,
    target: jsh_smb::SmbTarget,
    session: Arc<Mutex<jsh_smb::SmbSession>>,
    fallback_share: String,
) {
    let (mut rx, alive, grid) = state.runtime.attach_channel_shell(sid);
    let bus = state.bus.clone();
    tokio::spawn(async move {
        let emit = |bus: &Arc<jsh_protocol::EventBus>,
                    grid: &Arc<Mutex<jsh_pty::TerminalGrid>>,
                    text: &str| {
            let bytes = text.as_bytes().to_vec();
            let bus_c = bus.clone();
            let grid_c = grid.clone();
            async move {
                grid_c.lock().await.advance(&bytes);
                bus_c.publish(Event::TerminalOutput {
                    session_id: sid,
                    chunk: bytes,
                });
            }
        };

        let mut cwd = String::from("C:\\");
        let banner = format!(
            "\x1b[36m[WMI Shell]\x1b[0m 已连接 {}@{} (DCOM/WMI 命令执行，输出经 SMB 回读)\r\n\
             提示：支持常规 cmd 命令与 cd 切换目录；输入 cls 清屏。\r\n\r\n{}> ",
            target.username, target.host, cwd
        );
        // 稍作等待，确保前端 TerminalView 已挂载并订阅 term:out，避免首屏提示符丢失。
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        emit(&bus, &grid, &banner).await;

        let mut line = String::new();
        let mut seq: u64 = 1;
        let mut in_esc = false;

        while alive.load(std::sync::atomic::Ordering::Relaxed) {
            let Some(chunk) = rx.recv().await else {
                break;
            };
            let text = String::from_utf8_lossy(&chunk);
            for ch in text.chars() {
                if in_esc {
                    // 跳过方向键等 CSI/ESC 转义序列，避免残留在命令行里。
                    if ch.is_ascii_alphabetic() || ch == '~' {
                        in_esc = false;
                    }
                    continue;
                }
                match ch {
                    '\x1b' => {
                        in_esc = true;
                    }
                    '\x03' => {
                        // Ctrl+C：清空当前行并重打提示符。
                        line.clear();
                        emit(&bus, &grid, &format!("^C\r\n{cwd}> ")).await;
                    }
                    '\x08' | '\x7f' => {
                        if line.pop().is_some() {
                            emit(&bus, &grid, "\x08 \x08").await;
                        }
                    }
                    '\r' | '\n' => {
                        let cmd = line.trim().to_string();
                        line.clear();
                        emit(&bus, &grid, "\r\n").await;
                        if cmd.is_empty() {
                            emit(&bus, &grid, &format!("{cwd}> ")).await;
                            continue;
                        }
                        if cmd.eq_ignore_ascii_case("cls") || cmd.eq_ignore_ascii_case("clear") {
                            emit(&bus, &grid, &format!("\x1b[2J\x1b[H{cwd}> ")).await;
                            continue;
                        }
                        if cmd.eq_ignore_ascii_case("exit") || cmd.eq_ignore_ascii_case("quit") {
                            emit(
                                &bus,
                                &grid,
                                "\x1b[33m[WMI]\x1b[0m 文件会话保持连接；如需断开请关闭标签。\r\n",
                            )
                            .await;
                            emit(&bus, &grid, &format!("{cwd}> ")).await;
                            continue;
                        }

                        // 检测 cd 切换目录：执行后通过 `&& cd` 拿回真实新路径。
                        let is_cd = cmd.eq_ignore_ascii_case("cd")
                            || cmd.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("cd "));
                        let tmp_name = format!("__jsh_wmi_{}_{}.txt", std::process::id(), seq);
                        seq += 1;

                        let output = run_wmi_command(
                            &target,
                            &session,
                            &fallback_share,
                            &cwd,
                            &cmd,
                            is_cd,
                            &tmp_name,
                        )
                        .await;
                        match output {
                            Ok(out_text) => {
                                if is_cd {
                                    let trimmed = out_text.trim();
                                    if trimmed.len() >= 2
                                        && trimmed.as_bytes()[1] == b':'
                                        && !trimmed.contains('\n')
                                    {
                                        cwd = trimmed.to_string();
                                    } else if !trimmed.is_empty() {
                                        let formatted =
                                            out_text.replace("\r\n", "\n").replace('\n', "\r\n");
                                        emit(&bus, &grid, &formatted).await;
                                        if !formatted.ends_with("\r\n") {
                                            emit(&bus, &grid, "\r\n").await;
                                        }
                                    }
                                } else if !out_text.is_empty() {
                                    let formatted =
                                        out_text.replace("\r\n", "\n").replace('\n', "\r\n");
                                    emit(&bus, &grid, &formatted).await;
                                    if !formatted.ends_with("\r\n") {
                                        emit(&bus, &grid, "\r\n").await;
                                    }
                                }
                            }
                            Err(e) => {
                                emit(&bus, &grid, &format!("\x1b[31m[WMI 错误]\x1b[0m {e}\r\n"))
                                    .await;
                            }
                        }
                        emit(&bus, &grid, &format!("{cwd}> ")).await;
                    }
                    c if !c.is_control() => {
                        line.push(c);
                        let mut buf = [0u8; 4];
                        let s = c.encode_utf8(&mut buf);
                        emit(&bus, &grid, s).await;
                    }
                    _ => {}
                }
            }
        }
    });
}

/// 生成每次 WMI 命令唯一的结束哨兵，避免命令输出与“稳定即完成”误判混淆。
fn wmi_end_marker() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("__JSH_WMI_END_{}_{}__", std::process::id(), seq)
}

/// 解析 WMI 输出：只有看到完整结束哨兵行才返回正文，否则视为仍在写入/未完成。
fn parse_wmi_output(bytes: &[u8], marker: &str) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let crlf = format!("{marker}\r\n");
    if let Some(pos) = text.rfind(&crlf) {
        return Some(text[..pos].to_string());
    }
    let lf = format!("{marker}\n");
    text.rfind(&lf).map(|pos| text[..pos].to_string())
}

/// WMI 交互命令默认等待上限（秒），可用环境变量覆盖；避免慢命令被短固定超时误判。
const DEFAULT_WMI_TIMEOUT_SECS: u64 = 300;
const ENV_WMI_TIMEOUT_SECS: &str = "JSH_SMB_WMI_TIMEOUT_SECS";

fn wmi_timeout_secs_from(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_WMI_TIMEOUT_SECS)
}

/// 去掉 cd 参数前导 `/d` 开关（大小写不敏感，可重复），避免生成 `cd /d /d ...`。
fn strip_cd_drive_switch(arg: &str) -> &str {
    let mut arg = arg.trim();
    loop {
        if arg.len() >= 2 && arg.as_bytes()[..2].eq_ignore_ascii_case(b"/d") {
            let rest = &arg[2..];
            if rest.is_empty() {
                return "";
            }
            if rest.chars().next().is_some_and(char::is_whitespace) {
                arg = rest.trim_start();
                continue;
            }
        }
        return arg;
    }
}

/// 构造 WMI 单条命令的 cmd 内层语句（供测试直接验证）。
fn wmi_inner_command(cwd: &str, cmd: &str, is_cd: bool) -> String {
    if is_cd {
        let arg = strip_cd_drive_switch(cmd.get(2..).unwrap_or(""));
        if arg.is_empty() {
            format!("cd /d \"{cwd}\" && cd")
        } else {
            format!("cd /d \"{cwd}\" && cd /d {arg} && cd")
        }
    } else {
        format!("cd /d \"{cwd}\" && ({cmd})")
    }
}

/// 通过 DCOM/WMI 执行单条 cmd 命令，并经 SMB 回读并清理临时输出文件。
async fn run_wmi_command(
    target: &jsh_smb::SmbTarget,
    session: &Arc<Mutex<jsh_smb::SmbSession>>,
    fallback_share: &str,
    cwd: &str,
    cmd: &str,
    is_cd: bool,
    tmp_name: &str,
) -> Result<String, String> {
    // 输出文件固定写 C:\Windows\Temp，回读必须使用映射到 C:\Windows 的 ADMIN$ 或 C$；
    // 普通共享无法映射该本地路径，宁可提前明确报错也不从错误共享读文件。
    let (read_share, read_rel, remote_win_path) = {
        let mut guard = session.lock().await;
        if guard.connect_share("ADMIN$").await.is_ok() {
            (
                "ADMIN$".to_string(),
                format!("Temp/{tmp_name}"),
                format!("C:\\Windows\\Temp\\{tmp_name}"),
            )
        } else if guard.connect_share("C$").await.is_ok() {
            (
                "C$".to_string(),
                format!("Windows/Temp/{tmp_name}"),
                format!("C:\\Windows\\Temp\\{tmp_name}"),
            )
        } else {
            return Err(format!(
                "WMI 输出回读需要可访问的 ADMIN$ 或 C$ 管理共享；当前会话无法连接两者（备用共享 {fallback_share} 无法映射到 C:\\Windows\\Temp）"
            ));
        }
    };

    // chcp 65001 切 UTF-8，确保中文 Windows 命令输出无乱码。
    let inner = wmi_inner_command(cwd, cmd, is_cd);
    let marker = wmi_end_marker();
    // 命令结束后追加唯一哨兵行并重定向到输出文件；轮询必须看到该哨兵才算完成，
    // 不能因输出 440ms 无增长就误判结束（长时间静默的命令会被截断）。
    let full_cmd = format!(
        "cmd.exe /Q /c chcp 65001 >nul & (({inner}) & echo {marker}) > \"{remote_win_path}\" 2>&1"
    );

    let hr = jsh_smb::exec_wmi(target, &full_cmd)
        .await
        .map_err(|e| e.to_string())?;
    if hr != 0 {
        return Err(format!(
            "WMI Win32_Process.Create 返回错误码 HRESULT=0x{:08x}",
            hr as u32
        ));
    }

    let timeout_secs = wmi_timeout_secs_from(std::env::var(ENV_WMI_TIMEOUT_SECS).ok().as_deref());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let mut content: Option<String> = None;

    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    while tokio::time::Instant::now() < deadline {
        let read_res = {
            let mut guard = session.lock().await;
            guard.read_file(&read_share, &read_rel).await
        };
        if let Ok(bytes) = read_res {
            if let Some(text) = parse_wmi_output(&bytes, &marker) {
                content = Some(text);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(220)).await;
    }

    let Some(text) = content else {
        // 超时不能确定远端命令已结束：不提前删除可能仍被写入的临时文件。
        return Err(format!(
            "命令已投递，但在 {timeout_secs} 秒内未从 {read_share}\\{read_rel} 读到结束哨兵（命令可能仍在执行；临时输出文件 {remote_win_path} 未删除，可设置 {ENV_WMI_TIMEOUT_SECS} 增大等待时间或稍后手动清理）"
        ));
    };

    // 已完成并读到哨兵：清理临时文件，避免目标磁盘残留。
    {
        let mut guard = session.lock().await;
        let _ = guard.delete_file(&read_share, &read_rel).await;
    }
    Ok(text)
}

// ─── 服务端修改：RDP 受限管理员开关（直接经 MS-RRP 写远端注册表） ──────────

/// 受限管理员开关状态 DTO。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmbRamStatusDto {
    pub status: String,
    pub label: String,
}

fn ram_status_dto(s: jsh_smb::RamStatus) -> SmbRamStatusDto {
    SmbRamStatusDto {
        status: format!("{s:?}"),
        label: s.label().to_string(),
    }
}

/// 服务端修改结果 DTO。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmbRamOutcomeDto {
    pub before: String,
    pub before_label: String,
    pub after: String,
    pub after_label: String,
    pub changed: bool,
}

/// 从会话反查 profile 与凭证，重建 `jsh_smb::SmbTarget`（供服务端修改命令使用）。
async fn smb_target_of(state: &AppState, sid: SessionId) -> Result<jsh_smb::SmbTarget, String> {
    let profile = state
        .store
        .as_ref()
        .and_then(|st| {
            state
                .runtime
                .session_manager()
                .sessions()
                .into_iter()
                .find(|x| x.id == sid)
                .and_then(|x| st.profile(x.profile_id))
        })
        .ok_or_else(|| "SMB 会话不存在或已关闭".to_string())?;
    let cred: Credential = state
        .store
        .as_ref()
        .and_then(|s| s.credential(&profile.credential_ref).ok())
        .ok_or_else(|| "未找到 SMB 凭证".to_string())?;
    let secret = match &cred.secret {
        Secret::Password(p) => {
            no_crlf(p, "密码")?;
            jsh_smb::SmbSecret::Password(p.clone())
        }
        Secret::NtHash(h) => jsh_smb::SmbSecret::NtHash(h.clone()),
        _ => return Err("SMB 仅支持密码或 NT hash 凭证".to_string()),
    };
    Ok(jsh_smb::SmbTarget {
        host: profile.host.trim().to_string(),
        port: profile.port,
        domain: profile.options.domain.clone(),
        username: cred.username.clone(),
        secret,
    })
}

/// 查询目标侧受限管理员开关（只读，不修改）。
pub async fn smb_restricted_admin_status(
    state: &AppState,
    sid: String,
) -> Result<SmbRamStatusDto, String> {
    smb_restricted_admin_status_impl(&state, &sid).await
}

/// 无 UI 可调用的受限管理员状态查询实现（MCP 服务端复用）。
pub async fn smb_restricted_admin_status_impl(
    state: &AppState,
    sid: &str,
) -> Result<SmbRamStatusDto, String> {
    let sid = parse_sid(sid)?;
    let target = smb_target_of(state, sid).await?;
    let status = jsh_smb::restricted_admin_status(&target)
        .await
        .map_err(|e| e.to_string())?;
    tracing::info!(
        "smb_restricted_admin_status: host={} -> {}",
        target.host,
        status.label()
    );
    Ok(ram_status_dto(status))
}

/// **直接修改服务端**：把受限管理员开关写为启用（`DisableRestrictedAdmin=0`），
/// 经 SMB `\PIPE\winreg` 的 MS-RRP `BaseRegSetValue` 直写注册表并回读验证。
/// 修改动作记入本机 `commands.log`（SERVER-CHANGE），演练后随 deconfliction 清单对账。
pub async fn smb_enable_restricted_admin(
    state: &AppState,
    sid: String,
) -> Result<SmbRamOutcomeDto, String> {
    smb_enable_restricted_admin_impl(&state, &sid).await
}

/// 无 UI 可调用的受限管理员启用实现（MCP 服务端复用）。
pub async fn smb_enable_restricted_admin_impl(
    state: &AppState,
    sid: &str,
) -> Result<SmbRamOutcomeDto, String> {
    let sid = parse_sid(sid)?;
    let target = smb_target_of(state, sid).await?;
    let outcome = jsh_smb::enable_restricted_admin(&target)
        .await
        .map_err(|e| e.to_string())?;
    let detail = if outcome.changed {
        format!(
            "{}\\{}: {} -> {}（写入后回读验证通过）",
            jsh_smb::LSA_SUBKEY,
            jsh_smb::VALUE_NAME,
            outcome.before.label(),
            outcome.after.label()
        )
    } else {
        format!("{} 已处于启用状态，零改动", jsh_smb::VALUE_NAME)
    };
    state
        .audit
        .log_server_change(sid, "enable-restricted-admin", &detail);
    tracing::info!(
        "smb_enable_restricted_admin: host={} changed={}",
        target.host,
        outcome.changed
    );
    Ok(SmbRamOutcomeDto {
        before: format!("{:?}", outcome.before),
        before_label: outcome.before.label().to_string(),
        after: format!("{:?}", outcome.after),
        after_label: outcome.after.label().to_string(),
        changed: outcome.changed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smb_parent_and_name_accepts_both_separators() {
        assert_eq!(
            smb_parent_and_name("dir\\sub\\a.txt"),
            Some(("dir/sub".into(), "a.txt".into()))
        );
        assert_eq!(
            smb_parent_and_name("/dir/a.txt"),
            Some(("/dir".into(), "a.txt".into()))
        );
        assert_eq!(
            smb_parent_and_name("a.txt"),
            Some(("".into(), "a.txt".into()))
        );
        assert_eq!(smb_parent_and_name("dir/"), None);
    }

    #[test]
    fn smb_path_is_normalized_before_use() {
        assert_eq!(smb_path("\\dir//sub\\"), "dir/sub");
        assert_eq!(smb_path("/"), "");
        assert_eq!(smb_path(""), "");
    }

    #[test]
    fn local_entry_name_rejects_traversal_and_separators() {
        for bad in ["", ".", "..", "a/b", "a\\b"] {
            assert!(local_entry_name(bad).is_err(), "{bad:?}");
        }
        assert!(local_entry_name("a.txt").is_ok());
        assert!(local_entry_name("目录名").is_ok());
    }

    #[test]
    fn local_child_path_rejects_bad_entry_names() {
        let base = Path::new("/tmp/download");
        assert_eq!(
            local_child_path(base, "ok.txt").unwrap(),
            base.join("ok.txt")
        );
        for bad in ["", ".", "..", "a/b", "a\\b"] {
            assert!(local_child_path(base, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn upload_limits_and_dir_errors_are_explicit() {
        let limit = upload_entry_limit_error(2000);
        assert!(limit.contains("上限") && limit.contains("2000"), "{limit}");
        let mapped = map_dir_entry_error(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        assert!(mapped.contains("读取本地目录条目失败"), "{mapped}");
        assert!(mapped.contains("denied"), "{mapped}");
    }

    #[test]
    fn smb_capped_append_rejects_oversize_chunk() {
        let mut buf = Vec::new();
        append_capped_smb(&mut buf, b"12345", 8).unwrap();
        assert_eq!(buf, b"12345");
        let err = append_capped_smb(&mut buf, b"6789", 8).unwrap_err();
        assert!(err.contains("文件过大"), "{err}");
        assert_eq!(buf, b"12345");
    }

    #[test]
    fn fail_transfer_marks_registry_failed() {
        let bus = Arc::new(jsh_protocol::EventBus::new(8));
        let reg = crate::transfers::TransferRegistry::new(bus);
        let id = reg.begin_new(
            TransferOp::LocalCopy {
                from: PathBuf::from("a"),
                to: PathBuf::from("b"),
            },
            SessionId(1),
            "local",
            jsh_core::TransferDirection::Download,
            "a".into(),
            "a".into(),
            "a".into(),
            10,
            false,
        );
        let msg = fail_transfer(&reg, id, "boom".into());
        assert_eq!(msg, "boom");
        let record = reg.get(id).unwrap();
        assert_eq!(record.state, "failed");
        assert_eq!(record.error.as_deref(), Some("boom"));
    }

    #[test]
    fn wmi_output_requires_complete_end_marker_line() {
        let marker = wmi_end_marker();
        assert_ne!(marker, wmi_end_marker(), "每次命令哨兵必须唯一");
        let body = "第一行\r\n第二行\r\n";
        let data = format!("{body}{marker}\r\n");
        assert_eq!(
            parse_wmi_output(data.as_bytes(), &marker).as_deref(),
            Some(body),
            "看到结束哨兵后应返回之前完整输出"
        );
        // 只有正文、哨兵不完整或还缺换行时都视为未完成，不能按“稳定”提前返回。
        assert!(parse_wmi_output(body.as_bytes(), &marker).is_none());
        assert!(parse_wmi_output(format!("{body}{marker}").as_bytes(), &marker).is_none());
        assert!(parse_wmi_output(format!("{body}__JSH_WMI_END_").as_bytes(), &marker).is_none());
        // 正文中恰巧出现过相似文字时，以最后一个真正哨兵为准。
        let tricky = format!("echo {marker}\r\nreal-output\r\n{marker}\r\n");
        assert_eq!(
            parse_wmi_output(tricky.as_bytes(), &marker).as_deref(),
            Some(format!("echo {marker}\r\nreal-output\r\n").as_str())
        );
    }

    #[test]
    fn upload_limits_defaults_are_generous_and_configurable() {
        assert!(DEFAULT_UPLOAD_MAX_DEPTH >= 128);
        assert!(DEFAULT_UPLOAD_MAX_FILES >= 100_000);
        let defaults = UploadLimits::from_getter(|_| None);
        assert_eq!(
            defaults,
            UploadLimits {
                max_depth: DEFAULT_UPLOAD_MAX_DEPTH,
                max_files: DEFAULT_UPLOAD_MAX_FILES,
            }
        );
        let custom = UploadLimits::from_getter(|key| match key {
            ENV_UPLOAD_MAX_DEPTH => Some(" 512 ".into()),
            ENV_UPLOAD_MAX_FILES => Some(" 50000 ".into()),
            _ => None,
        });
        assert_eq!(
            custom,
            UploadLimits {
                max_depth: 512,
                max_files: 50_000,
            }
        );
        let invalid = UploadLimits::from_getter(|key| match key {
            ENV_UPLOAD_MAX_DEPTH => Some("0".into()),
            ENV_UPLOAD_MAX_FILES => Some("not-a-number".into()),
            _ => None,
        });
        assert_eq!(invalid, defaults);
        let skipped = upload_entry_limit_error(123);
        assert!(
            skipped.contains("123") && skipped.contains("跳过"),
            "{skipped}"
        );
    }

    #[test]
    fn wmi_cd_switch_is_stripped_when_building_command() {
        assert_eq!(strip_cd_drive_switch("/d D:\\tmp"), "D:\\tmp");
        assert_eq!(strip_cd_drive_switch("/D /d D:\\tmp "), "D:\\tmp");
        assert_eq!(strip_cd_drive_switch("/d"), "");
        assert_eq!(strip_cd_drive_switch("D:\\tmp"), "D:\\tmp");
        assert_eq!(
            strip_cd_drive_switch("\"D:\\Program Files\""),
            "\"D:\\Program Files\""
        );
        assert_eq!(
            wmi_inner_command("C:\\", "cd /d D:\\tmp", true),
            "cd /d \"C:\\\" && cd /d D:\\tmp && cd"
        );
        assert_eq!(
            wmi_inner_command("C:\\", "CD /D /d D:\\tmp", true),
            "cd /d \"C:\\\" && cd /d D:\\tmp && cd"
        );
        assert_eq!(
            wmi_inner_command("C:\\", "cd", true),
            "cd /d \"C:\\\" && cd"
        );
        assert_eq!(
            wmi_inner_command("C:\\", "dir", false),
            "cd /d \"C:\\\" && (dir)"
        );
    }

    #[test]
    fn wmi_timeout_is_longer_and_configurable() {
        assert!(DEFAULT_WMI_TIMEOUT_SECS >= 120);
        assert_eq!(wmi_timeout_secs_from(None), DEFAULT_WMI_TIMEOUT_SECS);
        assert_eq!(wmi_timeout_secs_from(Some("45")), 45);
        assert_eq!(wmi_timeout_secs_from(Some(" 0 ")), DEFAULT_WMI_TIMEOUT_SECS);
        assert_eq!(
            wmi_timeout_secs_from(Some("invalid")),
            DEFAULT_WMI_TIMEOUT_SECS
        );
    }

    struct FakeDownloadSource {
        chunks: std::collections::VecDeque<Result<Vec<u8>, String>>,
    }

    impl FakeDownloadSource {
        fn new(chunks: Vec<Result<Vec<u8>, String>>) -> Self {
            Self {
                chunks: chunks.into(),
            }
        }
    }

    #[async_trait::async_trait]
    impl DownloadChunkSource for FakeDownloadSource {
        async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, String>> {
            self.chunks.pop_front()
        }
    }

    fn unique_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "jsh-smb-test-{tag}-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn dir_entry_names(dir: &Path) -> Vec<String> {
        let mut rd = tokio::fs::read_dir(dir).await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = rd.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        names
    }

    #[tokio::test]
    async fn smb_download_preserves_existing_target_on_failure_and_cancel() {
        let dir = unique_test_dir("download");
        let dest = dir.join("target.bin");
        tokio::fs::write(&dest, b"ORIGINAL").await.unwrap();

        // 模拟远端读取失败：已有目标必须原样保留，临时文件清理。
        let mut src = FakeDownloadSource::new(vec![
            Ok(b"PARTIAL".to_vec()),
            Err("simulated read failure".into()),
        ]);
        let r = download_from_source("remote.bin", &mut src, &dest, &mut |_| {}, &|| false).await;
        assert!(matches!(r, Err(DownloadError::Failed(_))), "{r:?}");
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"ORIGINAL");
        assert_eq!(dir_entry_names(&dir).await, vec!["target.bin"]);

        // 模拟取消：写入若干块后取消，已有目标不受影响，临时文件清理。
        let flag = std::sync::atomic::AtomicBool::new(false);
        let mut src =
            FakeDownloadSource::new(vec![Ok(b"PARTIAL".to_vec()), Ok(b"NEVER-WRITTEN".to_vec())]);
        let r = download_from_source(
            "remote.bin",
            &mut src,
            &dest,
            &mut |_| flag.store(true, std::sync::atomic::Ordering::SeqCst),
            &|| flag.load(std::sync::atomic::Ordering::SeqCst),
        )
        .await;
        assert!(matches!(r, Err(DownloadError::Aborted)), "{r:?}");
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"ORIGINAL");
        assert_eq!(dir_entry_names(&dir).await, vec!["target.bin"]);

        // 成功：原子替换已有目标，无残留临时文件。
        let mut src = FakeDownloadSource::new(vec![Ok(b"NEW".to_vec()), Ok(b"CONTENT".to_vec())]);
        let bytes = download_from_source("remote.bin", &mut src, &dest, &mut |_| {}, &|| false)
            .await
            .unwrap();
        assert_eq!(bytes, 10);
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"NEWCONTENT");
        assert_eq!(dir_entry_names(&dir).await, vec!["target.bin"]);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn smb_download_replace_failure_keeps_existing_and_cleans_temp() {
        let dir = unique_test_dir("replace-fail");
        // 目标是目录，替换必然失败：目录必须保留，临时文件必须清理。
        let dest = dir.join("target");
        tokio::fs::create_dir(&dest).await.unwrap();
        let mut src = FakeDownloadSource::new(vec![Ok(b"data".to_vec())]);
        let r = download_from_source("remote.bin", &mut src, &dest, &mut |_| {}, &|| false).await;
        assert!(matches!(r, Err(DownloadError::Failed(_))), "{r:?}");
        assert!(dest.is_dir());
        assert_eq!(dir_entry_names(&dir).await, vec!["target"]);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn download_part_path_is_short_and_sibling() {
        let local = Path::new("/tmp/out/file.bin");
        let temp = download_part_path(local);
        assert_eq!(temp.parent(), local.parent());
        let name = temp.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with(".jsh-") && name.ends_with(".part"),
            "{name}"
        );
        assert!(name.len() <= 32, "临时文件名必须短且有界: {name}");
        assert_ne!(temp, download_part_path(local));
        let long = Path::new("/tmp/out").join("a".repeat(250));
        let long_temp = download_part_path(&long);
        assert!(long_temp.file_name().unwrap().to_string_lossy().len() <= 32);
    }

    #[cfg(windows)]
    #[test]
    fn local_entry_name_rejects_windows_invalid_names() {
        for bad in ["CON", "con.txt", "a:b", "a*b", "trail.", "trail "] {
            assert!(local_entry_name(bad).is_err(), "{bad:?}");
        }
        assert!(local_entry_name("CONSOLE.txt").is_ok());
    }
}

#[cfg(test)]
mod dto_wire_tests {
    use crate::smb::{SmbDownloadDto, SmbRamOutcomeDto, SmbRamStatusDto};

    /// 前端 bridge.ts 的类型约定：SmbRamStatusDto（status/label）。
    #[test]
    fn smb_ram_status_dto_wire_fields() {
        let json = serde_json::to_string(&SmbRamStatusDto {
            status: "Enabled".into(),
            label: "已启用".into(),
        })
        .expect("serialize");
        assert!(json.contains("\"status\""));
        assert!(json.contains("\"label\""));
    }

    /// 前端 bridge.ts 的类型约定：SmbRamOutcomeDto（beforeLabel/afterLabel/changed）。
    #[test]
    fn smb_ram_outcome_dto_wire_fields() {
        let json = serde_json::to_string(&SmbRamOutcomeDto {
            before: "NotSet".into(),
            before_label: "未设置（系统默认）".into(),
            after: "Enabled".into(),
            after_label: "已启用".into(),
            changed: true,
        })
        .expect("serialize");
        for field in ["before", "beforeLabel", "after", "afterLabel", "changed"] {
            assert!(
                json.contains(&format!("\"{field}\"")),
                "缺少 wire 字段 {field}（前端将显示 undefined）"
            );
        }
        assert!(!json.contains("before_label"));
    }

    /// 前端 bridge.ts 的类型约定：SmbDownloadDto（files/bytes/skipped）。
    #[test]
    fn smb_download_dto_wire_fields() {
        let json = serde_json::to_string(&SmbDownloadDto {
            files: 2,
            bytes: 1024,
            skipped: 1,
        })
        .expect("serialize");
        for field in ["files", "bytes", "skipped"] {
            assert!(
                json.contains(&format!("\"{field}\"")),
                "缺少 wire 字段 {field}"
            );
        }
    }
}
