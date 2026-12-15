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
use tauri::State;
use tokio::sync::Mutex;

use crate::commands::{check_edit_size, decode_file_content, FileContentDto};
use crate::state::AppState;
use crate::transfers::{file_name_of, TransferOp};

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
    manager
        .drive(sid, SessionEvent::AuthOk)
        .map_err(|e| e.to_string())?;
    manager
        .drive(sid, SessionEvent::Ready)
        .map_err(|e| e.to_string())?;
    manager
        .drive(sid, SessionEvent::Activate)
        .map_err(|e| e.to_string())?;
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
                Err(e) => state.bus.publish(Event::Error {
                    request_id: 0,
                    error: e,
                }),
            },
            Err(e) => state.bus.publish(Event::Error {
                request_id: 0,
                error: e,
            }),
        }
    }
    Ok(())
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
    // 与 SMB 对齐：注销审计映射，避免已关闭会话的审计归属长期残留。
    state.audit.unregister_session(sid);
    state.bus.publish(Event::SessionStateChanged {
        session_id: sid,
        state: SessionState::Disconnected,
    });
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

#[tauri::command]
pub async fn ftp_list_dir(
    state: State<'_, AppState>,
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
    let bytes = s.read_file(&path).await.map_err(|e| e.to_string())?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "文件过大（{} MB），超过内置查看器上限（{} MB）",
            bytes.len() as u64 / 1048576,
            max_bytes / 1048576
        ));
    }
    Ok(bytes)
}

#[tauri::command]
pub async fn ftp_read_file(
    state: State<'_, AppState>,
    sid: String,
    path: String,
) -> Result<FileContentDto, String> {
    let sid = parse_sid(&sid)?;
    no_crlf(&path, "文件路径")?;
    let session = ftp_session(&state, sid).await?;
    let mut s = session.lock().await;
    // 先用 SIZE 预检，避免把超大文件全量下载到内存后才触发 4MB 校验。
    let size = s.file_size(&path).await.ok_or_else(|| {
        "FTP 服务器未返回 SIZE，无法确定文件大小，拒绝读取以防无界下载".to_string()
    })?;
    check_edit_size(size)?;
    let bytes = s.read_file(&path).await.map_err(|e| e.to_string())?;
    // 二次校验：覆盖预检后文件被改大的竞态窗口。
    check_edit_size(bytes.len() as u64)?;
    Ok(decode_file_content(&bytes))
}

#[tauri::command]
pub async fn ftp_write_file(
    state: State<'_, AppState>,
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

#[tauri::command]
pub async fn ftp_remove(
    state: State<'_, AppState>,
    sid: String,
    path: String,
) -> Result<(), String> {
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
#[tauri::command]
pub async fn ftp_remove_tree(
    state: State<'_, AppState>,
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

#[tauri::command]
pub async fn ftp_mkdir(
    state: State<'_, AppState>,
    sid: String,
    path: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    no_crlf(&path, "目录路径")?;
    let session = ftp_session(&state, sid).await?;
    let mut s = session.lock().await;
    s.mkdir(&path).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn ftp_rename(
    state: State<'_, AppState>,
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

#[tauri::command]
pub async fn ftp_quit(state: State<'_, AppState>, sid: String) -> Result<(), String> {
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

/// FTP 单文件上传（旧入口）：复用流式续传实现，不再把整文件读进内存。
/// 新 UI 使用 [`ftp_upload_resume`] 以获得续传结果提示。
#[tauri::command]
pub async fn ftp_upload(
    state: State<'_, AppState>,
    sid: String,
    local_path: String,
    remote_path: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    ftp_upload_resume_impl(&state, sid, local_path, remote_path, true, None)
        .await
        .map(|_| ())
}

/// FTP 单文件下载（旧入口）：流式写盘，不覆盖已有文件内容（resume=false）。
/// 新 UI 使用 [`ftp_download_resume`] 以在本地已有文件时询问是否续传。
#[tauri::command]
pub async fn ftp_download(
    state: State<'_, AppState>,
    sid: String,
    remote_path: String,
    local_path: String,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    ftp_download_resume_impl(&state, sid, remote_path, local_path, false, None)
        .await
        .map(|_| ())
}

// ─── FTP 续传 / 目录递归传输（流式，不经 SFTP 传输队列）────────────────

/// 单文件续传结果（对应 jsh_ftp 的 DownloadFileOutcome / UploadOutcome）。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpTransferOutcomeDto {
    /// 实际续传起点（0 = 全量）。
    pub resumed_from: u64,
    /// 服务器拒绝 REST、已回退全量下载（仅下载可能为 true）。
    pub rest_fallback: bool,
    /// 本次实际传输的字节数。
    pub bytes: u64,
    /// 上传方式：full / append / rest / complete；下载固定为 resume/full。
    pub mode: String,
}

/// 目录递归传输汇总。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpTreeReportDto {
    pub files: u64,
    pub directories: u64,
    pub bytes: u64,
    /// 跳过的符号链接（不跟随）。
    pub skipped_links: u64,
    /// 跳过的其它条目（特殊文件、非法名字）。
    pub skipped_other: u64,
    /// 续传时 REST 不可用、回退全量的文件数。
    pub rest_fallbacks: u64,
}

impl From<jsh_ftp::TreeTransferReport> for FtpTreeReportDto {
    fn from(r: jsh_ftp::TreeTransferReport) -> Self {
        Self {
            files: r.files,
            directories: r.directories,
            bytes: r.bytes,
            skipped_links: r.skipped_links,
            skipped_other: r.skipped_other,
            rest_fallbacks: r.rest_fallbacks,
        }
    }
}

/// 流式上传单个本地文件并尽力续传（APPE → REST+STOR → 全量）。
#[tauri::command]
pub async fn ftp_upload_resume(
    state: State<'_, AppState>,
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
        resume.unwrap_or(true),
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
    let session = match ftp_session(state, sid).await {
        Ok(s) => s,
        Err(e) => {
            registry.fail(id, e.clone());
            return Err(e);
        }
    };
    let mut s = session.lock().await;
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
    settle_transfer(state, id, result).map(|out| FtpTransferOutcomeDto {
        resumed_from: out.uploaded_from,
        rest_fallback: false,
        bytes: out.bytes,
        mode: upload_mode_str(out.mode).to_string(),
    })
}

/// 流式下载到本地文件并尽力从已有长度续传；服务器不支持 REST 时回退全量，
/// `restFallback=true` 由前端提示用户。目录请用 ftp_download_tree。
#[tauri::command]
pub async fn ftp_download_resume(
    state: State<'_, AppState>,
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
        resume.unwrap_or(true),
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
    let session = match ftp_session(state, sid).await {
        Ok(s) => s,
        Err(e) => {
            registry.fail(id, e.clone());
            return Err(e);
        }
    };
    let mut s = session.lock().await;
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
    settle_transfer(state, id, result).map(|out| FtpTransferOutcomeDto {
        resumed_from: out.resumed_from,
        rest_fallback: out.rest_fallback,
        bytes: out.bytes,
        mode: if out.resumed_from > 0 {
            "resume"
        } else {
            "full"
        }
        .to_string(),
    })
}

/// 目录递归上传（逐项建目录 + 流式上传文件，符号链接不跟随）。
#[tauri::command]
pub async fn ftp_upload_tree(
    state: State<'_, AppState>,
    sid: String,
    local_path: String,
    remote_dir: String,
) -> Result<FtpTreeReportDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_upload_tree_impl(&state, sid, local_path, remote_dir, None).await
}

/// 无 UI 可调用的目录上传实现；进度按文件路径聚合后上报统一传输中心。
pub(crate) async fn ftp_upload_tree_impl(
    state: &AppState,
    sid: SessionId,
    local_path: String,
    remote_dir: String,
    existing: Option<TransferId>,
) -> Result<FtpTreeReportDto, String> {
    validate_transfer_path(&local_path, "本地目录路径")?;
    validate_transfer_path(&remote_dir, "远端目录路径")?;
    no_crlf(&remote_dir, "远端目录路径")?;
    let meta = tokio::fs::metadata(&local_path)
        .await
        .map_err(|e| format!("读取本地目录信息失败: {e}"))?;
    if !meta.is_dir() {
        return Err("上传源不是目录（单个文件请用 ftp_upload_resume）".into());
    }

    let id = begin_transfer(
        state,
        existing,
        TransferOp::FtpUploadTree {
            sid,
            local: local_path.clone().into(),
            remote: remote_dir.clone(),
        },
        sid,
        jsh_core::TransferDirection::Upload,
        file_name_of(&local_path),
        local_path.clone(),
        remote_dir.clone(),
        0,
        true,
    );
    state
        .audit
        .log_transfer(sid, "UPLOAD-TREE(FTP)", &local_path, &remote_dir);

    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);
    let mut meter = TreeMeter::default();
    let session = match ftp_session(state, sid).await {
        Ok(s) => s,
        Err(e) => {
            registry.fail(id, e.clone());
            return Err(e);
        }
    };
    let mut s = session.lock().await;
    let result = s
        .upload_tree_cancellable(
            std::path::Path::new(&local_path),
            &remote_dir,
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
    settle_transfer(state, id, result).map(Into::into)
}

/// 目录递归下载（逐项建本地目录 + 流式写盘，符号链接不跟随）。
#[tauri::command]
pub async fn ftp_download_tree(
    state: State<'_, AppState>,
    sid: String,
    remote_path: String,
    local_dir: String,
) -> Result<FtpTreeReportDto, String> {
    let sid = parse_sid(&sid)?;
    ftp_download_tree_impl(&state, sid, remote_path, local_dir, None).await
}

/// 无 UI 可调用的目录下载实现；进度按文件路径聚合后上报统一传输中心。
pub(crate) async fn ftp_download_tree_impl(
    state: &AppState,
    sid: SessionId,
    remote_path: String,
    local_dir: String,
    existing: Option<TransferId>,
) -> Result<FtpTreeReportDto, String> {
    validate_transfer_path(&remote_path, "远端目录路径")?;
    validate_transfer_path(&local_dir, "本地目录路径")?;
    no_crlf(&remote_path, "远端目录路径")?;

    let id = begin_transfer(
        state,
        existing,
        TransferOp::FtpDownloadTree {
            sid,
            remote: remote_path.clone(),
            local: local_dir.clone().into(),
        },
        sid,
        jsh_core::TransferDirection::Download,
        file_name_of(&remote_path),
        local_dir.clone(),
        remote_path.clone(),
        0,
        true,
    );
    state
        .audit
        .log_transfer(sid, "DOWNLOAD-TREE(FTP)", &local_dir, &remote_path);

    let registry = state.runtime.transfers();
    let abort = registry.abort_handle(id);
    let mut meter = TreeMeter::default();
    let session = match ftp_session(state, sid).await {
        Ok(s) => s,
        Err(e) => {
            registry.fail(id, e.clone());
            return Err(e);
        }
    };
    let mut s = session.lock().await;
    let result = s
        .download_tree_cancellable(
            &remote_path,
            std::path::Path::new(&local_dir),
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
    settle_transfer(state, id, result).map(Into::into)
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
}
