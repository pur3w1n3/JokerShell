//! FTP/FTPS 会话接入：不经过 SSH EventBus 的 OpenSession，
//! 直接建立 FtpSession，复用 SessionManager / SessionReady / DirListing 建模。

use std::sync::Arc;

use dashmap::DashMap;
use jsh_core::{
    ConnectionProfile, Protocol, Secret, SessionEvent, SessionId, SessionState, TabId, TabKind,
    TransferId,
};
use jsh_ftp::{FtpConfig, FtpEntry, FtpEntryType, FtpSession};
use jsh_protocol::Event;
use tokio::sync::Mutex;

use crate::commands::{check_edit_size, decode_file_content, FileContentDto};
use crate::state::AppState;
use crate::transfers::{
    file_name_of, safe_local_entry_name, TransferIssueDto, TransferOp, TreeTransferReportDto,
};

/// sid → FTP 会话。FtpSession 非 Clone，用 tokio Mutex 串行化同一会话的命令。
pub type FtpSessions = Arc<DashMap<SessionId, Arc<Mutex<FtpSession>>>>;

/// FTP 协议参数（路径 / 用户名 / 密码）禁止 CRLF，防止注入额外控制命令。
fn no_crlf(s: &str, label: &str) -> Result<(), String> {
    if s.contains('\r') || s.contains('\n') {
        Err(format!("{label}不能包含换行符"))
    } else {
        Ok(())
    }
}

fn parse_sid(sid: &str) -> Result<SessionId, String> {
    sid.parse::<u64>()
        .map(SessionId)
        .map_err(|_| format!("无效会话: {sid}"))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpEntryDto {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// 远端绝对路径（当前目录 + 名称）。
    pub path: String,
    pub permissions: Option<String>,
    pub modified: Option<String>,
    pub link_target: Option<String>,
}

#[derive(serde::Serialize)]
pub struct FtpListingDto {
    pub cwd: String,
    pub entries: Vec<FtpEntryDto>,
}

fn entry_dto(cwd: &str, e: &FtpEntry) -> FtpEntryDto {
    let path = if cwd.ends_with('/') {
        format!("{cwd}{}", e.name)
    } else {
        format!("{cwd}/{}", e.name)
    };
    FtpEntryDto {
        name: e.name.clone(),
        is_dir: e.kind == FtpEntryType::Dir,
        size: e.size.unwrap_or(0),
        path,
        permissions: e.raw.split_whitespace().next().map(str::to_string),
        modified: e.modified.clone(),
        link_target: e.link_target.clone(),
    }
}

pub async fn ftp_session(
    state: &AppState,
    sid: SessionId,
) -> Result<Arc<Mutex<FtpSession>>, String> {
    state
        .ftp_sessions
        .get(&sid)
        .map(|e| e.value().clone())
        .ok_or_else(|| "FTP 会话不存在或已关闭".to_string())
}

/// 建立 FTP 会话并注册到 SessionManager，随后发出 SessionReady / 目录事件。
pub async fn connect_ftp(state: &AppState, profile: &ConnectionProfile) -> Result<(), String> {
    connect_ftp_with_headless(state, profile, false).await.map(|_| ())
}

pub async fn connect_ftp_with_headless(
    state: &AppState,
    profile: &ConnectionProfile,
    headless: bool,
) -> Result<SessionId, String> {
    if profile.protocol != Protocol::Ftp {
        return Err("该连接不是 FTP 协议".to_string());
    }
    if profile.host.trim().is_empty() {
        return Err("FTP 主机名不能为空".to_string());
    }

    let store = state
        .store
        .as_ref()
        .ok_or_else(|| "未启用持久化存储".to_string())?;
    let cred = store
        .credential(&profile.credential_ref)
        .map_err(|e| e.to_string())?;
    no_crlf(&cred.username, "用户名")?;
    let mut username = cred.username.trim().to_string();
    let mut password = match &cred.secret {
        Secret::Password(p) => {
            no_crlf(p, "密码")?;
            p.clone()
        }
        _ => return Err("FTP 需要密码凭证".to_string()),
    };
    // 匿名 FTP 兼容：留空用户名时自动按 anonymous 登录。
    if username.is_empty() {
        username = "anonymous".to_string();
        if password.is_empty() {
            password = "anonymous@".to_string();
        }
    }

    let mut config = FtpConfig::new(profile.host.trim(), profile.port, username, password);
    config.ftps = profile.options.ftps;
    // 证书策略默认严格；只有显式勾选才放宽（且只在 FTPS 下生效）。
    config.tls_accept_invalid_certs =
        profile.options.ftps && profile.options.ftp_accept_invalid_certs;
    config.initial_dir = profile.options.extra.get("ftp_initial_dir").cloned();
    tracing::info!(
        "connect_ftp: host={} port={} ftps={}",
        profile.host.trim(),
        profile.port,
        profile.options.ftps
    );
    let session = FtpSession::open(config).await.map_err(|e| {
        tracing::error!("FTP 连接失败: host={} error={e}", profile.host.trim());
        e.to_string()
    })?;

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
    state
        .ftp_sessions
        .insert(sid, Arc::new(Mutex::new(session)));
    // 与 SMB 一致：登记审计会话标识（hostname=连接名，IP=endpoint）。
    state.audit.register_session(
        sid,
        profile.name.clone(),
        format!("{}:{}", profile.host.trim(), profile.port),
        false,
    );

    state.bus.publish(Event::SessionStateChanged {
        session_id: sid,
        state: SessionState::Active,
    });
    state.bus.publish(Event::SessionReady {
        session_id: sid,
        tab_id,
    });

    // 初始目录事件：登录后的当前目录（PWD + LIST）。失败只报 toast，不影响会话可用。
    {
        let session = ftp_session(state, sid).await?;
        let mut s = session.lock().await;
        match s.pwd().await {
            Ok(cwd) => match s.list_dir(None).await {
                Ok(entries) => state.bus.publish(Event::DirListing {
                    request_id: crate::commands::next_dir_request_id(&state.bus),
                    session_id: Some(sid),
                    entries: entries
                        .iter()
                        .map(|e| to_core_file_entry(&cwd, e))
                        .collect(),
                }),
                Err(e) => {
                    if headless {
                        tracing::warn!("MCP 无头 FTP 会话初始列目录失败 sid={sid}: {e}");
                    } else {
                        state.bus.publish(Event::Error {
                            request_id: 0,
                            error: e,
                        });
                    }
                }
            },
            Err(e) => {
                if headless {
                    tracing::warn!("MCP 无头 FTP 会话初始目录查询失败 sid={sid}: {e}");
                } else {
                    state.bus.publish(Event::Error {
                        request_id: 0,
                        error: e,
                    });
                }
            }
        }
    }
    Ok(sid)
}

/// 关闭 FTP 会话（QUIT）并同步会话状态。
pub async fn close_ftp(state: &AppState, sid: SessionId) -> Result<(), String> {
    // 先中止该会话的传输（暂停中的任务也一并取消），再关闭会话句柄。
    for id in state.runtime.transfers().cancel_session(sid) {
        state.runtime.cancel_queue(id);
    }
    let Some((_, session)) = state.ftp_sessions.remove(&sid) else {
        return Err("FTP 会话不存在或已关闭".to_string());
    };
    {
        let mut s = session.lock().await;
        if let Err(e) = s.close().await {
            tracing::warn!("FTP QUIT 失败: {e}");
        }
    }
    let _ = state.runtime.session_manager().close(sid);
    // 与 SMB 对齐：在注销前完成强制退出留痕 + 审计清理（避免丢 files 索引）。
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

/// FtpEntry → core FileEntry（供 Event::DirListing 复用）。
pub(crate) fn to_core_file_entry(cwd: &str, e: &FtpEntry) -> jsh_core::FileEntry {
    let d = entry_dto(cwd, e);
    jsh_core::FileEntry {
        name: d.name,
        path: d.path,
        is_dir: d.is_dir,
        size: d.size,
        permissions: d.permissions,
        modified_at: None,
    }
}

// ─── Tauri commands ──────────────────────────────────────────────────────

pub async fn ftp_list_dir(
    state: &AppState,
    sid: String,
    path: Option<String>,
) -> Result<FtpListingDto, String> {
    let sid = parse_sid(&sid)?;
    if let Some(p) = path.as_deref() {
        no_crlf(p, "目录路径")?;
    }
    let session = ftp_session(&state, sid).await?;
    let mut s = session.lock().await;
    let cwd = if let Some(p) = path.as_deref().filter(|p| !p.is_empty()) {
        s.cwd(p).await.map_err(|e| e.to_string())?;
        // 规范绝对路径无需再发一次 PWD 往返，减少列目录耗时。
        if p.starts_with('/') && !p.contains("..") && !p.contains("//") {
            let trimmed = p.trim_end_matches('/');
            if trimmed.is_empty() {
                "/".to_string()
            } else {
                trimmed.to_string()
            }
        } else {
            s.pwd().await.map_err(|e| e.to_string())?
        }
    } else {
        s.pwd().await.map_err(|e| e.to_string())?
    };
    let entries = s.list_dir(None).await.map_err(|e| e.to_string())?;
    let dtos = entries.iter().map(|e| entry_dto(&cwd, e)).collect();
    Ok(FtpListingDto { cwd, entries: dtos })
}

pub(crate) async fn ftp_read_raw_bytes(
    state: &AppState,
    sid: String,
    path: String,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let sid = parse_sid(&sid)?;
    no_crlf(&path, "文件路径")?;
    let session = ftp_session(state, sid).await?;
    let mut s = session.lock().await;
    let size = s.file_size(&path).await.ok_or_else(|| {
        "FTP 服务器未返回 SIZE，无法确定文件大小，拒绝读取以防无界下载".to_string()
    })?;
    if size > max_bytes {
        return Err(format!(
            "文件过大（{} MB），超过内置查看器上限（{} MB）",
            size / 1048576,
            max_bytes / 1048576
        ));
    }
    // 即使 SIZE 预检通过，也必须在接收循环中按上限流式截停（文件可能在预检后被改写）。
    s.read_file_capped(&path, max_bytes)
        .await
        .map_err(|e| e.to_string())
}

pub async fn ftp_read_file(
    state: &AppState,
    sid: String,
    path: String,
) -> Result<FileContentDto, String> {
    let sid = parse_sid(&sid)?;
    no_crlf(&path, "文件路径")?;
    let session = ftp_session(&state, sid).await?;
    let mut s = session.lock().await;
    // 先用 SIZE 预检，避免把超大文件全量下载到内存后才触发 4MB 校验；
    // 再用限长流式下载覆盖预检后文件被改大的竞态窗口。
    let size = s.file_size(&path).await.ok_or_else(|| {
        "FTP 服务器未返回 SIZE，无法确定文件大小，拒绝读取以防无界下载".to_string()
    })?;
    check_edit_size(size)?;
    const MAX_EDIT_READ_BYTES: u64 = 4 * 1024 * 1024;
    let bytes = s
        .read_file_capped(&path, MAX_EDIT_READ_BYTES)
        .await
        .map_err(|e| e.to_string())?;
    check_edit_size(bytes.len() as u64)?;
    Ok(decode_file_content(&bytes))
}

pub async fn ftp_write_file(
    state: &AppState,
    sid: String,
    path: String,
    content: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    no_crlf(&path, "文件路径")?;
    let session = ftp_session(&state, sid).await?;
    let mut s = session.lock().await;
    s.write_file(&path, content.as_bytes())
        .await
        .map_err(|e| e.to_string())
}

pub async fn ftp_remove(state: &AppState, sid: String, path: String) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    no_crlf(&path, "文件路径")?;
    let session = ftp_session(&state, sid).await?;
    let mut s = session.lock().await;
    // 文件走 DELE，目录走 RMD（FTP 无统一 stat，客户端内部按文件优先试探）。
    s.remove_any(&path).await.map_err(|e| e.to_string())
}

/// 目录递归删除汇总（对应 jsh_ftp::TreeDeleteReport）。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpDeleteReportDto {
    pub files: u64,
    pub directories: u64,
}

/// 目录递归删除：逐项列目录、删文件、清空子目录后 RMD，符号链接只删自身。
pub async fn ftp_remove_tree(
    state: &AppState,
    sid: String,
    path: String,
) -> Result<FtpDeleteReportDto, String> {
    let sid = parse_sid(&sid)?;
    no_crlf(&path, "目录路径")?;
    let session = ftp_session(&state, sid).await?;
    let mut s = session.lock().await;
    let report = s.remove_tree(&path).await.map_err(|e| e.to_string())?;
    Ok(FtpDeleteReportDto {
        files: report.files,
        directories: report.directories,
    })
}

pub async fn ftp_mkdir(state: &AppState, sid: String, path: String) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    no_crlf(&path, "目录路径")?;
    let session = ftp_session(&state, sid).await?;
    let mut s = session.lock().await;
    s.mkdir(&path).await.map_err(|e| e.to_string())
}

pub async fn ftp_rename(
    state: &AppState,
    sid: String,
    from: String,
    to: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    no_crlf(&from, "原路径")?;
    no_crlf(&to, "新路径")?;
    let session = ftp_session(&state, sid).await?;
    let mut s = session.lock().await;
    s.rename(&from, &to).await.map_err(|e| e.to_string())
}

pub async fn ftp_quit(state: &AppState, sid: String) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    close_ftp(&state, sid).await
}

// ─── FTP 单文件传输 ──────────────────────────────────────────────────────

/// 本地路径基础校验：非空、无 NUL（不限制到固定根目录，允许浏览所有盘符）。
fn validate_transfer_path(path: &str, label: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    if path.as_bytes().contains(&0) {
        return Err(format!("{label}包含非法 NUL 字节"));
    }
    Ok(())
}

// ─── 统一传输中心接线 ────────────────────────────────────────────────────

/// 登记（或接管已暂停/待重试的）任务并进入 running，返回任务 id。
///
/// 新任务由注册表分配 id；`existing` 用于暂停恢复/失败重试，沿用原 id 与历史。
#[allow(clippy::too_many_arguments)]
fn begin_transfer(
    state: &AppState,
    existing: Option<TransferId>,
    op: TransferOp,
    sid: SessionId,
    direction: jsh_core::TransferDirection,
    name: String,
    local: String,
    remote: String,
    total: u64,
    resumable: bool,
) -> TransferId {
    let registry = state.runtime.transfers();
    let id = existing.unwrap_or_else(|| {
        registry.begin_new(
            op, sid, "ftp", direction, name, local, remote, total, resumable,
        )
    });
    registry.begin_existing(id);
    id
}

/// 统一收尾：成功 → completed；协议层取消 → 按意图落成 paused/cancelled；
/// 其它错误 → failed（错误文本同时返回给前端，可在传输面板复制）。
fn settle_transfer<T>(
    state: &AppState,
    id: TransferId,
    result: jsh_core::Result<T>,
) -> Result<T, String> {
    let registry = state.runtime.transfers();
    match result {
        Ok(v) => {
            registry.complete(id);
            Ok(v)
        }
        Err(jsh_core::DomainError::Cancelled) => {
            let msg = match registry.abort_handle(id).and_then(|a| a.intent()) {
                Some(crate::transfers::AbortIntent::Pause) => {
                    "传输已暂停（可在传输面板恢复）".to_string()
                }
                _ => "传输已取消".to_string(),
            };
            registry.finish_aborted(id);
            Err(msg)
        }
        Err(e) => {
            let msg = e.to_string();
            registry.fail(id, msg.clone());
            Err(msg)
        }
    }
}

/// 目录递归传输的聚合进度：按文件路径累加 done/total。
#[derive(Default)]
struct TreeMeter {
    files: std::collections::BTreeMap<String, (u64, u64)>,
}

impl TreeMeter {
    fn update(&mut self, path: &str, done: u64, total: u64) -> (u64, u64) {
        self.files.insert(path.to_string(), (done, total));
        let done: u64 = self.files.values().map(|(d, _)| *d).sum();
        let total: u64 = self.files.values().map(|(_, t)| *t).sum();
        (done, total)
    }
}

/// FTP 单文件上传（旧入口）：普通上传默认全量覆盖远端文件（resume=false），
/// 不再把整文件读进内存。
/// 新 UI 使用 [`ftp_upload_resume`] 以获得传输结果提示；显式传 `Some(true)` 才会续传。
pub async fn ftp_upload(
    state: &AppState,
    sid: String,
    local_path: String,
    remote_path: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    ftp_upload_resume_impl(&state, sid, local_path, remote_path, false, None)
        .await
        .map(|_| ())
}

/// FTP 单文件下载（旧入口）：流式写盘，不覆盖已有文件内容（resume=false）。
/// 新 UI 使用 [`ftp_download_resume`] 以在本地已有文件时询问是否续传。
pub async fn ftp_download(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_path: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    ftp_download_resume_impl(&state, sid, remote_path, local_path, false, None)
        .await
        .map(|_| ())
}

/// 目录递归传输选项。
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FtpTreeTransferOptions {
    /// 是否按远端/本地已有长度续传并跳过已完整文件（默认 false：普通传输全量覆盖）。
    pub resume: bool,
    /// true：把 local 目录名/远端目录名追加到目标父目录下（旧 UI 语义）；
    /// false（默认）：`remote_dir` / `local_dir` 作为精确根目录。
    pub into_parent: bool,
}

impl Default for FtpTreeTransferOptions {
    fn default() -> Self {
        Self {
            resume: false,
            into_parent: false,
        }
    }
}

/// 续传显式开启：仅 `Some(true)` 才启用，`None` 按普通覆盖传输处理。
fn resume_enabled(resume: Option<bool>) -> bool {
    resume.unwrap_or(false)
}

// ─── FTP 续传 / 目录递归传输（流式，不经 SFTP 传输队列）────────────────

/// 单文件续传结果（对应 jsh_ftp 的 DownloadFileOutcome / UploadOutcome）。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpTransferOutcomeDto {
    /// 实际续传起点/远端已有长度（0 = 全量；`alreadyComplete=true` 时为远端已有长度）。
    pub resumed_from: u64,
    /// 服务器拒绝 REST、已回退全量下载（仅下载可能为 true）。
    pub rest_fallback: bool,
    /// 本次实际传输的字节数（已完整时为 0）。
    pub bytes: u64,
    /// 上传：full / append / rest / complete；下载：full / resume / complete。
    pub mode: String,
    /// 远端（上传）或本地（下载）已完整，本次未重传任何字节。
    pub already_complete: bool,
}

/// 目录递归传输汇总（别名保持旧名；完整字段见 [`TreeTransferReportDto`]）。
pub type FtpTreeReportDto = TreeTransferReportDto;

impl From<jsh_ftp::TreeTransferReport> for TreeTransferReportDto {
    fn from(r: jsh_ftp::TreeTransferReport) -> Self {
        Self {
            files: r.files,
            directories: r.directories,
            bytes: r.bytes,
            skipped_links: r.skipped_links,
            skipped_other: r.skipped_other,
            rest_fallbacks: r.rest_fallbacks,
            ..Self::default()
        }
    }
}

fn tree_issue(path: impl Into<String>, kind: &str, reason: impl Into<String>) -> TransferIssueDto {
    TransferIssueDto {
        path: path.into(),
        kind: kind.to_string(),
        reason: reason.into(),
    }
}

/// 统一 `/` 拼接远端路径，避免出现 `//` 或丢层级。
fn join_remote_path(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "/" {
        format!("/{name}")
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// 远端路径最后一段（用于 `into_parent` 下载时在本地创建同名根目录）。
fn remote_base_name(remote_path: &str) -> String {
    let trimmed = remote_path.trim_end_matches('/');
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if name.is_empty() || name == "." || name == ".." {
        "download".to_string()
    } else {
        name.to_string()
    }
}

/// 本地目录名用于远端追加时校验（防止 CRLF/路径穿越）。
fn safe_tree_root_name(name: &str) -> Result<&str, String> {
    if name.is_empty() || name == "." || name == ".." {
        return Err("目录名称为空或非法".to_string());
    }
    if name.contains('\r')
        || name.contains('\n')
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
    {
        return Err(format!("目录名包含非法字符: {name:?}"));
    }
    Ok(name)
}

/// 确保远端目录存在：先 MKD，失败再用 CWD 验证是否已存在（存在则恢复原目录）。
async fn ensure_remote_dir_ftp(session: &mut FtpSession, dir: &str) -> Result<(), String> {
    if dir.is_empty() || dir == "/" {
        return Ok(());
    }
    let mk_err = match session.mkdir(dir).await {
        Ok(()) => return Ok(()),
        Err(e) => e.to_string(),
    };
    let saved = session.pwd().await.ok();
    if session.cwd(dir).await.is_ok() {
        if let Some(saved) = saved {
            let _ = session.cwd(&saved).await;
        }
        Ok(())
    } else {
        Err(mk_err)
    }
}

/// 取消/暂停在登记任务后、真正触碰目标前先检查，避免已取消任务截断目标文件。
fn early_abort_error(
    state: &AppState,
    id: TransferId,
    abort: &Option<crate::transfers::AbortHandle>,
) -> Option<String> {
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        // 必须在 settle_transfer 重置中止标志前读取意图，否则暂停提示会被误报成取消。
        let paused = matches!(
            abort.as_ref().and_then(|a| a.intent()),
            Some(crate::transfers::AbortIntent::Pause)
        );
        let _ = settle_transfer::<()>(state, id, Err(jsh_core::DomainError::Cancelled));
        Some(if paused {
            "传输已暂停（可在传输面板恢复）".to_string()
        } else {
            "传输已取消".to_string()
        })
    } else {
        None
    }
}

/// 目录传输收尾：有失败项时仍返回完整报告，但任务终态标记为 failed 并带摘要，
/// 避免部分失败被静默显示成完成。
fn settle_tree_transfer(
    state: &AppState,
    id: TransferId,
    result: jsh_core::Result<TreeTransferReportDto>,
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
        Err(e) => Err(settle_transfer::<()>(state, id, Err(e)).unwrap_err()),
    }
}

/// 流式上传单个本地文件；`resume=Some(true)` 显式请求续传（APPE → REST+STOR → 全量），
/// `None` / `Some(false)` 默认全量覆盖远端文件，不按旧长度跳过。
pub async fn ftp_upload_resume(
    state: &AppState,
    sid: String,
    local_path: String,
    remote_path: String,
    resume: Option<bool>,
) -> Result<FtpTransferOutcomeDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_upload_resume_impl(
        &state,
        sid,
        local_path,
        remote_path,
        resume_enabled(resume),
        None,
    )
    .await
}

fn upload_mode_str(mode: jsh_ftp::UploadResumeMode) -> &'static str {
    match mode {
        jsh_ftp::UploadResumeMode::Full => "full",
        jsh_ftp::UploadResumeMode::Append => "append",
        jsh_ftp::UploadResumeMode::Rest => "rest",
        jsh_ftp::UploadResumeMode::AlreadyComplete => "complete",
    }
}

/// 无 UI 可调用的流式上传实现；`existing` 为暂停恢复/失败重试沿用的任务 id。
/// 文件按 64KB 块读写，不整文件入内存。
pub(crate) async fn ftp_upload_resume_impl(
    state: &AppState,
    sid: SessionId,
    local_path: String,
    remote_path: String,
    resume: bool,
    existing: Option<TransferId>,
) -> Result<FtpTransferOutcomeDto, String> {
    validate_transfer_path(&local_path, "本地文件路径")?;
    validate_transfer_path(&remote_path, "远端文件路径")?;
    no_crlf(&remote_path, "远端文件路径")?;
    let meta = tokio::fs::metadata(&local_path)
        .await
        .map_err(|e| format!("读取本地文件信息失败: {e}"))?;
    if !meta.is_file() {
        return Err("上传源不是普通文件（目录请用 ftp_upload_tree）".into());
    }

    let id = begin_transfer(
        state,
        existing,
        TransferOp::FtpUpload {
            sid,
            local: local_path.clone().into(),
            remote: remote_path.clone(),
            resume,
        },
        sid,
        jsh_core::TransferDirection::Upload,
        file_name_of(&local_path),
        local_path.clone(),
        remote_path.clone(),
        meta.len(),
        true,
    );
    state
        .audit
        .log_transfer(sid, "UPLOAD-RESUME(FTP)", &local_path, &remote_path);

    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);
    if let Some(msg) = early_abort_error(state, id, &abort) {
        return Err(msg);
    }
    let session = match ftp_session(state, sid).await {
        Ok(s) => s,
        Err(e) => {
            registry.fail(id, e.clone());
            return Err(e);
        }
    };
    let mut s = session.lock().await;
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        return Err(early_abort_error(state, id, &abort).unwrap_or_else(|| "传输已取消".into()));
    }
    let result = s
        .upload_file_streaming_cancellable(
            std::path::Path::new(&local_path),
            &remote_path,
            resume,
            &mut |done, total| {
                if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                    return;
                }
                registry.progress(id, done, total);
            },
            &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
        )
        .await;
    settle_transfer(state, id, result).map(|out| {
        let already_complete = out.mode == jsh_ftp::UploadResumeMode::AlreadyComplete;
        FtpTransferOutcomeDto {
            resumed_from: out.uploaded_from,
            rest_fallback: false,
            bytes: out.bytes,
            mode: upload_mode_str(out.mode).to_string(),
            already_complete,
        }
    })
}

/// 流式下载到本地文件：`resume=Some(true)` 显式请求尽力从已有长度续传（服务器不支持
/// REST 时回退全量，`restFallback=true` 由前端提示用户）；`None` / `Some(false)`
/// 默认全量覆盖本地文件。目录请用 ftp_download_tree。
pub async fn ftp_download_resume(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_path: String,
    resume: Option<bool>,
) -> Result<FtpTransferOutcomeDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_download_resume_impl(
        &state,
        sid,
        remote_path,
        local_path,
        resume_enabled(resume),
        None,
    )
    .await
}

/// 无 UI 可调用的流式下载实现；`existing` 为暂停恢复/失败重试沿用的任务 id。
pub(crate) async fn ftp_download_resume_impl(
    state: &AppState,
    sid: SessionId,
    remote_path: String,
    local_path: String,
    resume: bool,
    existing: Option<TransferId>,
) -> Result<FtpTransferOutcomeDto, String> {
    validate_transfer_path(&remote_path, "远端文件路径")?;
    validate_transfer_path(&local_path, "本地目标路径")?;
    no_crlf(&remote_path, "远端文件路径")?;

    let id = begin_transfer(
        state,
        existing,
        TransferOp::FtpDownload {
            sid,
            remote: remote_path.clone(),
            local: local_path.clone().into(),
            resume,
        },
        sid,
        jsh_core::TransferDirection::Download,
        file_name_of(&remote_path),
        local_path.clone(),
        remote_path.clone(),
        0,
        true,
    );
    state
        .audit
        .log_transfer(sid, "DOWNLOAD-RESUME(FTP)", &local_path, &remote_path);

    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);
    if let Some(msg) = early_abort_error(state, id, &abort) {
        return Err(msg);
    }
    let session = match ftp_session(state, sid).await {
        Ok(s) => s,
        Err(e) => {
            registry.fail(id, e.clone());
            return Err(e);
        }
    };
    let mut s = session.lock().await;
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        return Err(early_abort_error(state, id, &abort).unwrap_or_else(|| "传输已取消".into()));
    }
    let local_len_before = tokio::fs::metadata(&local_path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .unwrap_or(0);
    let remote_size = s.file_size(&remote_path).await;
    let result = s
        .download_file_streaming_cancellable(
            &remote_path,
            std::path::Path::new(&local_path),
            resume,
            &mut |done, total| {
                if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                    return;
                }
                registry.progress(id, done, total);
            },
            &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
        )
        .await;
    settle_transfer(state, id, result).map(|out| {
        let already_complete = resume
            && out.bytes == 0
            && out.resumed_from > 0
            && remote_size.is_some_and(|sz| sz > 0 && local_len_before == sz);
        let mode = if already_complete {
            "complete"
        } else if out.resumed_from > 0 {
            "resume"
        } else {
            "full"
        };
        FtpTransferOutcomeDto {
            resumed_from: out.resumed_from,
            rest_fallback: out.rest_fallback,
            bytes: out.bytes,
            mode: mode.to_string(),
            already_complete,
        }
    })
}

/// 目录递归上传（精确根目录：把 `local_path` 内容上传到 `remote_dir`）。
pub async fn ftp_upload_tree(
    state: &AppState,
    sid: String,
    local_path: String,
    remote_dir: String,
) -> Result<FtpTreeReportDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_upload_tree_impl(
        &state,
        sid,
        local_path,
        remote_dir,
        FtpTreeTransferOptions::default(),
        None,
    )
    .await
}

/// 目录递归上传（旧 UI 语义：在 `remote_parent` 下新建本地目录同名子目录）。
pub async fn ftp_upload_tree_to_parent(
    state: &AppState,
    sid: String,
    local_dir: String,
    remote_parent: String,
) -> Result<FtpTreeReportDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_upload_tree_impl(
        &state,
        sid,
        local_dir,
        remote_parent,
        FtpTreeTransferOptions {
            into_parent: true,
            ..Default::default()
        },
        None,
    )
    .await
}

/// 带选项（resume / into_parent）的目录递归上传。
pub async fn ftp_upload_tree_with_options(
    state: &AppState,
    sid: String,
    local_path: String,
    remote_dir: String,
    options: FtpTreeTransferOptions,
) -> Result<FtpTreeReportDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_upload_tree_impl(&state, sid, local_path, remote_dir, options, None).await
}

/// 无 UI 可调用的目录上传实现；进度按文件路径聚合后上报统一传输中心。
///
/// 单项失败会记录到 `failed` 并继续，最终报告仍返回完整统计；
/// 只要有失败项，任务终态会落成 failed（错误摘要含首项原因）。
pub(crate) async fn ftp_upload_tree_impl(
    state: &AppState,
    sid: SessionId,
    local_path: String,
    remote_dir: String,
    options: FtpTreeTransferOptions,
    existing: Option<TransferId>,
) -> Result<FtpTreeReportDto, String> {
    validate_transfer_path(&local_path, "本地目录路径")?;
    validate_transfer_path(&remote_dir, "远端目录路径")?;
    no_crlf(&remote_dir, "远端目录路径")?;
    let local_root = std::path::PathBuf::from(&local_path);
    let meta = tokio::fs::symlink_metadata(&local_root)
        .await
        .map_err(|e| format!("读取本地目录信息失败: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err("拒绝上传符号链接目录".into());
    }
    if !meta.is_dir() {
        return Err("上传源不是目录（单个文件请用 ftp_upload_resume）".into());
    }
    let target_root = if options.into_parent {
        let base = local_root
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "无法识别本地目录名".to_string())?;
        let base = safe_tree_root_name(base)?;
        if remote_dir == "/" || remote_dir.is_empty() {
            format!("/{base}")
        } else {
            join_remote_path(&remote_dir, base)
        }
    } else {
        remote_dir.clone()
    };
    no_crlf(&target_root, "远端目录路径")?;

    let id = begin_transfer(
        state,
        existing,
        TransferOp::FtpUploadTree {
            sid,
            local: local_root.clone(),
            remote: remote_dir.clone(),
            resume: options.resume,
            into_parent: options.into_parent,
        },
        sid,
        jsh_core::TransferDirection::Upload,
        file_name_of(&local_path),
        local_path.clone(),
        target_root.clone(),
        0,
        true,
    );
    state
        .audit
        .log_transfer(sid, "UPLOAD-TREE(FTP)", &local_path, &target_root);

    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);
    if let Some(msg) = early_abort_error(state, id, &abort) {
        return Err(msg);
    }
    let session = match ftp_session(state, sid).await {
        Ok(s) => s,
        Err(e) => {
            registry.fail(id, e.clone());
            return Err(e);
        }
    };
    let mut s = session.lock().await;
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        return Err(early_abort_error(state, id, &abort).unwrap_or_else(|| "传输已取消".into()));
    }
    let mut meter = TreeMeter::default();
    let result = upload_tree_engine(
        &mut s,
        &local_root,
        &target_root,
        options.resume,
        &mut |path, done, total| {
            if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                return;
            }
            let (done, total) = meter.update(path, done, total);
            registry.progress(id, done, total);
        },
        &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
    )
    .await;
    settle_tree_transfer(state, id, result)
}

async fn upload_tree_engine(
    session: &mut FtpSession,
    local_root: &std::path::Path,
    remote_root: &str,
    resume: bool,
    on_progress: &mut (dyn FnMut(&str, u64, u64) + Send),
    cancel: &(dyn Fn() -> bool + Send + Sync),
) -> jsh_core::Result<TreeTransferReportDto> {
    const MAX_DEPTH: usize = 64;
    const MAX_ENTRIES: usize = 20_000;
    let mut report = TreeTransferReportDto::default();
    if cancel() {
        return Err(jsh_core::DomainError::Cancelled);
    }
    ensure_remote_dir_ftp(session, remote_root)
        .await
        .map_err(|e| {
            jsh_core::DomainError::user(format!("创建远端目录失败（{remote_root}）: {e}"))
        })?;
    let mut stack: Vec<(std::path::PathBuf, String, usize)> =
        vec![(local_root.to_path_buf(), remote_root.to_string(), 0)];
    let mut seen_entries = 0usize;
    while let Some((local_dir, remote_dir, depth)) = stack.pop() {
        if cancel() {
            return Err(jsh_core::DomainError::Cancelled);
        }
        if depth > MAX_DEPTH {
            report.skipped_other += 1;
            report.skipped.push(tree_issue(
                remote_dir.clone(),
                "directory",
                format!("目录层级超过上限（{MAX_DEPTH}）"),
            ));
            continue;
        }
        let mut rd = match tokio::fs::read_dir(&local_dir).await {
            Ok(r) => r,
            Err(e) => {
                if depth == 0 {
                    return Err(jsh_core::DomainError::user(format!(
                        "读取本地目录失败 {}: {e}",
                        local_dir.display()
                    )));
                }
                report.failed.push(tree_issue(
                    remote_dir.clone(),
                    "directory",
                    format!("读取本地目录失败: {e}"),
                ));
                continue;
            }
        };
        loop {
            if cancel() {
                return Err(jsh_core::DomainError::Cancelled);
            }
            let entry = match rd.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(e) => {
                    report.failed.push(tree_issue(
                        remote_dir.clone(),
                        "directory",
                        format!("读取本地目录项失败: {e}"),
                    ));
                    break;
                }
            };
            seen_entries += 1;
            if seen_entries > MAX_ENTRIES {
                return Err(jsh_core::DomainError::user(format!(
                    "目录条目数超过上限（最多 {MAX_ENTRIES} 个），已中止上传"
                )));
            }
            let ft = match entry.file_type().await {
                Ok(ft) => ft,
                Err(e) => {
                    report.failed.push(tree_issue(
                        entry.path().to_string_lossy().to_string(),
                        "entry",
                        format!("读取本地条目类型失败: {e}"),
                    ));
                    continue;
                }
            };
            let local_path = entry.path();
            let local_name = entry.file_name().to_string_lossy().to_string();
            if ft.is_symlink() {
                report.skipped_links += 1;
                report.skipped.push(tree_issue(
                    local_path.to_string_lossy().to_string(),
                    "link",
                    "符号链接不跟随",
                ));
                continue;
            }
            if local_name.is_empty()
                || local_name
                    .chars()
                    .any(|c| c == '\r' || c == '\n' || c == '\0')
            {
                report.skipped_other += 1;
                report.skipped.push(tree_issue(
                    local_path.to_string_lossy().to_string(),
                    "other",
                    "文件名为空或含非法字符",
                ));
                continue;
            }
            let remote = join_remote_path(&remote_dir, &local_name);
            if ft.is_dir() {
                if cancel() {
                    return Err(jsh_core::DomainError::Cancelled);
                }
                match ensure_remote_dir_ftp(session, &remote).await {
                    Ok(()) => {
                        report.directories += 1;
                        stack.push((local_path, remote, depth + 1));
                    }
                    Err(e) => {
                        report.failed.push(tree_issue(
                            remote,
                            "directory",
                            format!("创建远端目录失败: {e}"),
                        ));
                    }
                }
            } else if ft.is_file() {
                if cancel() {
                    return Err(jsh_core::DomainError::Cancelled);
                }
                let mut progress = |done: u64, total: u64| on_progress(&remote, done, total);
                match session
                    .upload_file_streaming_cancellable(
                        &local_path,
                        &remote,
                        resume,
                        &mut progress,
                        cancel,
                    )
                    .await
                {
                    Ok(out) => {
                        report.files += 1;
                        report.bytes += out.bytes;
                        if out.mode == jsh_ftp::UploadResumeMode::AlreadyComplete {
                            report.already_complete += 1;
                        }
                    }
                    Err(jsh_core::DomainError::Cancelled) => {
                        return Err(jsh_core::DomainError::Cancelled)
                    }
                    Err(e) => {
                        report
                            .failed
                            .push(tree_issue(remote, "file", e.to_string()));
                    }
                }
            } else {
                report.skipped_other += 1;
                report.skipped.push(tree_issue(
                    local_path.to_string_lossy().to_string(),
                    "other",
                    "不是普通文件或目录",
                ));
            }
        }
    }
    Ok(report)
}

/// 目录递归下载（精确本地根目录：把 `remote_path` 内容放入 `local_dir`）。
pub async fn ftp_download_tree(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_dir: String,
) -> Result<FtpTreeReportDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_download_tree_impl(
        &state,
        sid,
        remote_path,
        local_dir,
        FtpTreeTransferOptions::default(),
        None,
    )
    .await
}

/// 目录递归下载（旧 UI 语义：在 `local_parent` 下新建远端目录同名子目录）。
pub async fn ftp_download_tree_into_parent(
    state: &AppState,
    sid: String,
    remote_dir: String,
    local_parent: String,
) -> Result<FtpTreeReportDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_download_tree_impl(
        &state,
        sid,
        remote_dir,
        local_parent,
        FtpTreeTransferOptions {
            into_parent: true,
            ..Default::default()
        },
        None,
    )
    .await
}

/// 带选项（resume / into_parent）的目录递归下载。
pub async fn ftp_download_tree_with_options(
    state: &AppState,
    sid: String,
    remote_path: String,
    local_dir: String,
    options: FtpTreeTransferOptions,
) -> Result<FtpTreeReportDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_download_tree_impl(&state, sid, remote_path, local_dir, options, None).await
}

/// 无 UI 可调用的目录下载实现；进度按文件路径聚合后上报统一传输中心。
pub(crate) async fn ftp_download_tree_impl(
    state: &AppState,
    sid: SessionId,
    remote_path: String,
    local_dir: String,
    options: FtpTreeTransferOptions,
    existing: Option<TransferId>,
) -> Result<FtpTreeReportDto, String> {
    validate_transfer_path(&remote_path, "远端目录路径")?;
    validate_transfer_path(&local_dir, "本地目录路径")?;
    no_crlf(&remote_path, "远端目录路径")?;
    let target_root = if options.into_parent {
        let base = remote_base_name(&remote_path);
        let base = safe_tree_root_name(&base)?;
        std::path::Path::new(&local_dir).join(base)
    } else {
        std::path::PathBuf::from(&local_dir)
    };

    let id = begin_transfer(
        state,
        existing,
        TransferOp::FtpDownloadTree {
            sid,
            remote: remote_path.clone(),
            local: local_dir.clone().into(),
            resume: options.resume,
            into_parent: options.into_parent,
        },
        sid,
        jsh_core::TransferDirection::Download,
        file_name_of(&remote_path),
        target_root.to_string_lossy().to_string(),
        remote_path.clone(),
        0,
        true,
    );
    state.audit.log_transfer(
        sid,
        "DOWNLOAD-TREE(FTP)",
        &target_root.to_string_lossy(),
        &remote_path,
    );

    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);
    if let Some(msg) = early_abort_error(state, id, &abort) {
        return Err(msg);
    }
    let session = match ftp_session(state, sid).await {
        Ok(s) => s,
        Err(e) => {
            registry.fail(id, e.clone());
            return Err(e);
        }
    };
    let mut s = session.lock().await;
    if abort.as_ref().is_some_and(|a| a.is_aborted()) {
        return Err(early_abort_error(state, id, &abort).unwrap_or_else(|| "传输已取消".into()));
    }
    let mut meter = TreeMeter::default();
    let result = download_tree_engine(
        &mut s,
        &remote_path,
        &target_root,
        options.resume,
        &mut |path, done, total| {
            if abort.as_ref().is_some_and(|a| a.is_aborted()) {
                return;
            }
            let (done, total) = meter.update(path, done, total);
            registry.progress(id, done, total);
        },
        &|| abort.as_ref().is_some_and(|a| a.is_aborted()),
    )
    .await;
    settle_tree_transfer(state, id, result)
}

async fn download_tree_engine(
    session: &mut FtpSession,
    remote_root: &str,
    local_root: &std::path::Path,
    resume: bool,
    on_progress: &mut (dyn FnMut(&str, u64, u64) + Send),
    cancel: &(dyn Fn() -> bool + Send + Sync),
) -> jsh_core::Result<TreeTransferReportDto> {
    const MAX_DEPTH: usize = 64;
    let mut report = TreeTransferReportDto::default();
    if cancel() {
        return Err(jsh_core::DomainError::Cancelled);
    }
    tokio::fs::create_dir_all(local_root).await.map_err(|e| {
        jsh_core::DomainError::user(format!("创建本地目录失败（{}）: {e}", local_root.display()))
    })?;
    let mut stack: Vec<(String, std::path::PathBuf, usize)> =
        vec![(remote_root.to_string(), local_root.to_path_buf(), 0)];
    while let Some((remote_dir, local_dir, depth)) = stack.pop() {
        if cancel() {
            return Err(jsh_core::DomainError::Cancelled);
        }
        if depth > MAX_DEPTH {
            report.skipped_other += 1;
            report.skipped.push(tree_issue(
                remote_dir.clone(),
                "directory",
                format!("目录层级超过上限（{MAX_DEPTH}）"),
            ));
            continue;
        }
        let entries = match session.list_dir(Some(&remote_dir)).await {
            Ok(entries) => entries,
            Err(e) => {
                if depth == 0 {
                    return Err(jsh_core::DomainError::user(format!(
                        "列目录失败（{remote_dir}）: {e}"
                    )));
                }
                report.failed.push(tree_issue(
                    remote_dir.clone(),
                    "directory",
                    format!("列目录失败: {e}"),
                ));
                continue;
            }
        };
        for entry in entries {
            if cancel() {
                return Err(jsh_core::DomainError::Cancelled);
            }
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let name = match safe_local_entry_name(&entry.name) {
                Ok(n) => n,
                Err(reason) => {
                    report.skipped_other += 1;
                    report.skipped.push(tree_issue(
                        join_remote_path(&remote_dir, &entry.name),
                        "other",
                        format!("跳过非法条目名: {reason}"),
                    ));
                    continue;
                }
            };
            let remote = join_remote_path(&remote_dir, name);
            let local = local_dir.join(name);
            match entry.kind {
                FtpEntryType::Dir => {
                    if cancel() {
                        return Err(jsh_core::DomainError::Cancelled);
                    }
                    match tokio::fs::create_dir_all(&local).await {
                        Ok(()) => {
                            report.directories += 1;
                            stack.push((remote, local, depth + 1));
                        }
                        Err(e) => {
                            report.failed.push(tree_issue(
                                remote,
                                "directory",
                                format!("创建本地目录失败（{}）: {e}", local.display()),
                            ));
                        }
                    }
                }
                FtpEntryType::File => {
                    if cancel() {
                        return Err(jsh_core::DomainError::Cancelled);
                    }
                    let mut progress = |done: u64, total: u64| on_progress(&remote, done, total);
                    match session
                        .download_file_streaming_cancellable(
                            &remote,
                            &local,
                            resume,
                            &mut progress,
                            cancel,
                        )
                        .await
                    {
                        Ok(out) => {
                            report.files += 1;
                            report.bytes += out.bytes;
                            if out.rest_fallback {
                                report.rest_fallbacks += 1;
                            }
                            if out.bytes == 0
                                && out.resumed_from > 0
                                && entry.size.is_some_and(|s| s == out.resumed_from)
                            {
                                report.already_complete += 1;
                            }
                        }
                        Err(jsh_core::DomainError::Cancelled) => {
                            return Err(jsh_core::DomainError::Cancelled)
                        }
                        Err(e) => {
                            report
                                .failed
                                .push(tree_issue(remote, "file", e.to_string()));
                        }
                    }
                }
                FtpEntryType::Symlink => {
                    report.skipped_links += 1;
                    report
                        .skipped
                        .push(tree_issue(remote, "link", "符号链接不跟随"));
                }
                FtpEntryType::Other => {
                    report.skipped_other += 1;
                    report
                        .skipped
                        .push(tree_issue(remote, "other", "非普通文件或目录"));
                }
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_crlf_in_ftp_fields() {
        assert!(no_crlf("normal", "路径").is_ok());
        assert!(no_crlf("a\r\nDELE /", "路径").is_err());
        assert!(no_crlf("a\r", "用户名").is_err());
        assert!(no_crlf("a\n", "密码").is_err());
    }

    #[test]
    fn validates_transfer_paths() {
        assert!(validate_transfer_path("", "本地路径").is_err());
        assert!(validate_transfer_path("a\0b", "远端路径").is_err());
        assert!(validate_transfer_path("C:\\tmp\\a.txt", "本地路径").is_ok());
        assert!(validate_transfer_path("/tmp/a.txt", "远端路径").is_ok());
    }

    #[test]
    fn tree_meter_aggregates_by_path() {
        let mut m = TreeMeter::default();
        assert_eq!(m.update("/a", 10, 100), (10, 100));
        assert_eq!(m.update("/b", 5, 20), (15, 120));
        // 同一路径的进度推进覆盖旧值，不重复累加。
        assert_eq!(m.update("/a", 60, 100), (65, 120));
    }

    #[test]
    fn ordinary_transfers_default_to_overwrite_not_resume() {
        let options = FtpTreeTransferOptions::default();
        assert!(!options.resume);
        assert!(!options.into_parent);
        let from_json: FtpTreeTransferOptions = serde_json::from_str("{}").unwrap();
        assert!(!from_json.resume);
        assert!(!from_json.into_parent);
        let explicit: FtpTreeTransferOptions =
            serde_json::from_str(r#"{"resume":true,"intoParent":true}"#).unwrap();
        assert!(explicit.resume);
        assert!(explicit.into_parent);

        assert!(!resume_enabled(None));
        assert!(!resume_enabled(Some(false)));
        assert!(resume_enabled(Some(true)));
    }
}
