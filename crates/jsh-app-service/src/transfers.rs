//! 统一传输中心：所有协议（SFTP / FTP / SMB / 本地）共用一套任务登记、
//! 进度节流、暂停/恢复/取消/重试与历史保留。
//!
//! 设计要点：
//! - 传输任务的状态机复用 [`jsh_core::TransferState`]（queued/running/paused/
//!   completed/failed/cancelled），这里只补充 UI 需要的元信息与节流。
//! - 每个任务持有一个可取消标志（[`AbortHandle`]）：协议层在每个分块边界检查，
//!   看到标志即停止。暂停与取消的区别由标志里的意图决定，任务退出后统一
//!   [`TransferRegistry::finish_aborted`] 落成 paused 或 cancelled。
//! - 终态（completed/failed/cancelled）由 `terminal_emitted` 保证恰好一次；
//!   之后迟到的进度/失败事件全部忽略。
//! - 进度事件按 200ms 或 1% 变化节流，终态与状态变化立即发送，避免刷爆 EventBus。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jsh_core::{SessionId, TransferDirection, TransferId, TransferState, TransferTask};
use jsh_protocol::bus::EventBus;
use jsh_protocol::Event;

/// 同一任务两次进度事件的最小间隔。
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
/// 速度采样的最小间隔（避免每 64KB 一次抖动）。
const SPEED_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
/// 历史保留上限：超过后淘汰最旧的终态任务，防止长会话无界增长。
const MAX_HISTORY: usize = 512;

const ABORT_NONE: u8 = 0;
const ABORT_PAUSE: u8 = 1;
const ABORT_CANCEL: u8 = 2;

/// 传输任务的取消意图（由 [`AbortHandle`] 读取）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortIntent {
    Pause,
    Cancel,
}

/// 交给协议层轮询的中止句柄：`is_aborted()` 为 true 时尽快停止传输。
#[derive(Debug, Clone)]
pub struct AbortHandle(Arc<AtomicU8>);

impl AbortHandle {
    pub fn is_aborted(&self) -> bool {
        self.0.load(Ordering::Relaxed) != ABORT_NONE
    }

    /// 当前中止意图；未被中止时返回 None。
    pub fn intent(&self) -> Option<AbortIntent> {
        match self.0.load(Ordering::Relaxed) {
            ABORT_PAUSE => Some(AbortIntent::Pause),
            ABORT_CANCEL => Some(AbortIntent::Cancel),
            _ => None,
        }
    }
}

/// 任务重跑所需的信息（暂停恢复 / 失败重试时由命令层分派）。
///
/// 只保存元数据与路径，不保存会话句柄：恢复时重新从 `AppState` 查会话，
/// 会话已关闭则任务直接失败，不会写到已失效的句柄上。
#[derive(Debug, Clone)]
pub enum TransferOp {
    /// SFTP 传输队列任务（含原始会话/路径与总大小）。
    Sftp { task: TransferTask },
    /// FTP 单文件上传（APPE → REST+STOR → 全量）。
    FtpUpload {
        sid: SessionId,
        local: std::path::PathBuf,
        remote: String,
        /// 是否允许按远端 SIZE 续传/跳过已完整文件。
        resume: bool,
    },
    /// FTP 单文件下载（REST 续传，失败回退全量）。
    FtpDownload {
        sid: SessionId,
        remote: String,
        local: std::path::PathBuf,
        /// 是否允许按本地已有长度续传/跳过已完整文件。
        resume: bool,
    },
    /// FTP 目录递归上传。
    FtpUploadTree {
        sid: SessionId,
        local: std::path::PathBuf,
        remote: String,
        resume: bool,
        into_parent: bool,
    },
    /// FTP 目录递归下载。
    FtpDownloadTree {
        sid: SessionId,
        remote: String,
        local: std::path::PathBuf,
        resume: bool,
        into_parent: bool,
    },
    /// SMB 单文件下载（当前不可续传，重跑从头开始）。
    SmbDownload {
        sid: SessionId,
        remote: String,
        local: std::path::PathBuf,
    },
    /// SMB 目录递归下载。
    SmbDownloadDir {
        sid: SessionId,
        remote: String,
        local: std::path::PathBuf,
    },
    /// SMB 单文件上传。
    SmbUpload {
        sid: SessionId,
        local: std::path::PathBuf,
        remote: String,
    },
    /// SMB 目录递归上传。
    SmbUploadDir {
        sid: SessionId,
        local: std::path::PathBuf,
        remote: String,
    },
    /// SMB 目录递归下载（带完整成功/跳过/失败统计）。
    SmbDownloadTree {
        sid: SessionId,
        remote: String,
        local: std::path::PathBuf,
    },
    /// SMB 目录递归上传（带完整成功/跳过/失败统计）。
    SmbUploadTree {
        sid: SessionId,
        local: std::path::PathBuf,
        remote: String,
    },
    /// 本地文件复制。
    LocalCopy {
        from: std::path::PathBuf,
        to: std::path::PathBuf,
    },
    /// 容器文件通道上传（exec 通道 stdin 流式写入容器内文件）。
    ContainerUpload {
        sid: SessionId,
        local: std::path::PathBuf,
        remote: String,
    },
    /// 容器文件通道下载（exec 通道 stdout 流式读取容器内文件）。
    ContainerDownload {
        sid: SessionId,
        remote: String,
        local: std::path::PathBuf,
    },
}

/// 目录递归传输中的一个跳过/失败条目（路径 + 原因，供桌面展示完整统计）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferIssueDto {
    pub path: String,
    /// file / directory / link / other
    pub kind: String,
    pub reason: String,
}

/// 目录递归传输完整汇总（FTP/SMB 共用）。
///
/// 旧字段（files/directories/bytes/skipped_links/skipped_other/rest_fallbacks）
/// 保持原名；新增字段为向后兼容的增量输出。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeTransferReportDto {
    /// 成功传输（含远端/本地已完整无需重传）的文件数。
    pub files: u64,
    /// 成功创建/确认的子目录数（不含根目录本身）。
    pub directories: u64,
    /// 本次实际传输的字节数（已完整跳过/失败/跳过的条目不计）。
    pub bytes: u64,
    /// 跳过的符号链接数（不跟随，避免循环/越界）。
    pub skipped_links: u64,
    /// 跳过的其它条目数（特殊文件、非法名字、层级/数量上限等）。
    pub skipped_other: u64,
    /// 续传时服务器不支持 REST、回退全量的文件数。
    pub rest_fallbacks: u64,
    /// 远端/本地已完整（同长度）而未重传的文件数。
    pub already_complete: u64,
    /// 跳过条目明细与原因。
    pub skipped: Vec<TransferIssueDto>,
    /// 失败条目明细与原因（单项失败不掩盖其它成功项，但任务终态会标记 failed）。
    pub failed: Vec<TransferIssueDto>,
}

impl TreeTransferReportDto {
    pub fn has_failures(&self) -> bool {
        !self.failed.is_empty()
    }

    /// 传输面板用的失败摘要（含首个失败项原因）。
    pub fn failure_summary(&self) -> Option<String> {
        let first = self.failed.first()?;
        Some(format!(
            "{} 项失败，{} 项成功：{}（{}）",
            self.failed.len(),
            self.files,
            first.path,
            first.reason
        ))
    }
}

/// 本地文件名安全校验（远端条目名 → 本地子路径前）：
/// 拒绝空名、`.`/`..`、路径分隔符、控制字符；
/// Unix 仅 `/` 是路径分隔符（`\`、`:` 等是合法字符）；
/// Windows 额外拒绝 `/`、`\`、非法字符、尾随点/空格与保留设备名，
/// 防止恶意远端条目借路径拼接逃出下载根目录。
pub fn safe_local_entry_name(name: &str) -> Result<&str, String> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(format!("条目名为空或非法: {name:?}"));
    }
    if name.contains('/') {
        return Err(format!("条目名含路径分隔符: {name:?}"));
    }
    if name.chars().any(char::is_control) {
        return Err(format!("条目名含控制字符: {name:?}"));
    }
    #[cfg(windows)]
    {
        if name.contains('\\') {
            return Err(format!("条目名含路径分隔符: {name:?}"));
        }
        if name
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return Err(format!("条目名含 Windows 非法字符: {name:?}"));
        }
        if name.ends_with('.') || name.ends_with(' ') {
            return Err(format!("条目名以点或空格结尾，Windows 无法保存: {name:?}"));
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
            return Err(format!("条目名是 Windows 保留设备名: {name:?}"));
        }
    }
    Ok(name)
}

/// 任务快照（前端 `list_transfers` 与 MCP 工具共用）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferRecord {
    pub id: u64,
    pub session_id: u64,
    /// sftp / ftp / smb / local
    pub protocol: String,
    /// upload / download
    pub direction: String,
    pub name: String,
    pub local: String,
    pub remote: String,
    /// queued / running / paused / completed / failed / cancelled
    pub state: String,
    pub done: u64,
    pub total: u64,
    /// 本轮传输的起始偏移（续传起点）。
    pub offset: u64,
    pub resumable: bool,
    pub error: Option<String>,
    /// 字节/秒（平滑后的估计值，终态为 0）。
    pub speed: u64,
    /// 预计剩余秒数；无法估计时为 None。
    pub eta: Option<u64>,
    /// Unix 毫秒时间戳。
    pub started_at: u64,
    pub updated_at: u64,
}

impl TransferRecord {
    /// 是否已结束（UI 分组与 MCP 输出用）。
    #[allow(dead_code)]
    pub fn is_terminal(&self) -> bool {
        matches!(self.state.as_str(), "completed" | "failed" | "cancelled")
    }
}

struct Entry {
    rec: TransferRecord,
    op: TransferOp,
    abort: AbortHandle,
    state: TransferState,
    /// 已发送过终态：之后的任何事件都不再改变状态。
    terminal_emitted: bool,
    last_emit: Instant,
    last_emit_done: u64,
    sample_at: Instant,
    sample_done: u64,
    /// 指数平滑的速度估计（字节/秒）。
    speed: f64,
}

impl Entry {
    fn set_state(&mut self, next: TransferState) {
        self.state = next;
        self.rec.state = state_str(next).to_string();
    }

    fn is_terminal(&self) -> bool {
        self.terminal_emitted
    }

    /// 采样速度并更新 speed/eta（节流到 250ms 一次）。
    fn sample(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.sample_at);
        if dt < SPEED_SAMPLE_INTERVAL {
            return;
        }
        let dt = dt.as_secs_f64();
        let delta = self.rec.done.saturating_sub(self.sample_done) as f64;
        if dt > 0.0 {
            let inst = delta / dt;
            self.speed = if self.speed <= 0.0 {
                inst
            } else {
                // 新样本权重低一些，避免网络抖动让 ETA 来回跳。
                self.speed * 0.7 + inst * 0.3
            };
            self.rec.speed = self.speed.round().max(0.0) as u64;
            self.rec.eta = if self.speed > 1.0 && self.rec.total > self.rec.done {
                Some(((self.rec.total - self.rec.done) as f64 / self.speed).ceil() as u64)
            } else {
                None
            };
        }
        self.sample_at = now;
        self.sample_done = self.rec.done;
    }

    /// 是否应该发送本次进度：200ms、1% 变化或已完成。
    fn should_emit(&self, now: Instant) -> bool {
        if now.saturating_duration_since(self.last_emit) >= PROGRESS_INTERVAL {
            return true;
        }
        if self.rec.total > 0 {
            let delta = self.rec.done.saturating_sub(self.last_emit_done);
            if delta.saturating_mul(100) >= self.rec.total {
                return true;
            }
        }
        false
    }

    /// 速度采样/ETA 在暂停或失败后不再有意义。
    fn clear_rate(&mut self) {
        self.speed = 0.0;
        self.rec.speed = 0;
        self.rec.eta = None;
    }
}

struct Inner {
    tasks: BTreeMap<u64, Entry>,
    /// 已完成任务的历史计数（用于上限淘汰）。
    finished_order: Vec<u64>,
}

/// 统一传输注册表：所有协议共享，一个实例挂在 `AppState` / `AppRuntime` 上。
pub struct TransferRegistry {
    bus: Arc<EventBus>,
    inner: Mutex<Inner>,
}

fn state_str(state: TransferState) -> &'static str {
    match state {
        TransferState::Queued => "queued",
        TransferState::Running => "running",
        TransferState::Paused => "paused",
        TransferState::Completed => "completed",
        TransferState::Failed => "failed",
        TransferState::Cancelled => "cancelled",
    }
}

fn direction_str(direction: TransferDirection) -> &'static str {
    match direction {
        TransferDirection::Upload => "upload",
        TransferDirection::Download => "download",
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 路径最后一段作为任务显示名（兼容 `/` 与 `\`）。
pub fn file_name_of(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_string()
}

impl TransferRegistry {
    pub fn new(bus: Arc<EventBus>) -> Self {
        Self {
            bus,
            inner: Mutex::new(Inner {
                tasks: BTreeMap::new(),
                finished_order: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 登记一个新任务（初始 queued），返回注册用的 id。
    ///
    /// 同一 id 重复登记（例如 SFTP 队列重投）会覆盖旧记录；调用方应先确认旧任务已结束。
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        id: TransferId,
        op: TransferOp,
        session_id: SessionId,
        protocol: &str,
        direction: TransferDirection,
        name: String,
        local: String,
        remote: String,
        total: u64,
        resumable: bool,
        offset: u64,
    ) -> TransferId {
        let now = Instant::now();
        let ts = now_millis();
        let entry = Entry {
            rec: TransferRecord {
                id: id.get(),
                session_id: session_id.get(),
                protocol: protocol.to_string(),
                direction: direction_str(direction).to_string(),
                name,
                local,
                remote,
                state: state_str(TransferState::Queued).to_string(),
                done: offset,
                total,
                offset,
                resumable,
                error: None,
                speed: 0,
                eta: None,
                started_at: ts,
                updated_at: ts,
            },
            op,
            abort: AbortHandle(Arc::new(AtomicU8::new(ABORT_NONE))),
            state: TransferState::Queued,
            terminal_emitted: false,
            // 首次状态事件立即发送。
            last_emit: now - PROGRESS_INTERVAL,
            last_emit_done: offset,
            sample_at: now,
            sample_done: offset,
            speed: 0.0,
        };
        let mut inner = self.lock();
        Self::evict_if_needed(&mut inner);
        inner.tasks.insert(id.get(), entry);
        id
    }

    /// 新任务：登记并立即进入 running，返回任务 id。
    #[allow(clippy::too_many_arguments)]
    pub fn begin_new(
        &self,
        op: TransferOp,
        session_id: SessionId,
        protocol: &str,
        direction: TransferDirection,
        name: String,
        local: String,
        remote: String,
        total: u64,
        resumable: bool,
    ) -> TransferId {
        let id = TransferId::next();
        self.register(
            id, op, session_id, protocol, direction, name, local, remote, total, resumable, 0,
        );
        self.start(id);
        id
    }

    /// 已有任务（暂停恢复/失败重试）：重新进入 running。
    pub fn begin_existing(&self, id: TransferId) {
        self.start(id);
    }

    /// 历史上限：只在登记新任务时淘汰最旧的终态任务。
    fn evict_if_needed(inner: &mut Inner) {
        while inner.finished_order.len() >= MAX_HISTORY {
            let oldest = inner.finished_order.remove(0);
            if let Some(e) = inner.tasks.get(&oldest) {
                if e.terminal_emitted {
                    inner.tasks.remove(&oldest);
                }
            }
        }
    }

    fn push_finished(inner: &mut Inner, id: u64) {
        if !inner.finished_order.contains(&id) {
            inner.finished_order.push(id);
        }
    }

    /// 发送一条统一进度事件（调用方持有锁）。
    fn emit(&self, e: &mut Entry, now: Instant) {
        e.last_emit = now;
        e.last_emit_done = e.rec.done;
        e.rec.updated_at = now_millis();
        self.bus.publish(Event::TransferEvent {
            task_id: TransferId(e.rec.id),
            done: e.rec.done,
            total: e.rec.total,
            state: e.rec.state.clone(),
            protocol: e.rec.protocol.clone(),
            direction: e.rec.direction.clone(),
            name: e.rec.name.clone(),
            error: e.rec.error.clone(),
            speed: e.rec.speed,
            eta: e.rec.eta,
            resumable: e.rec.resumable,
            offset: e.rec.offset,
        });
    }

    /// 排队 → 运行（协议层真正开始执行时调用）。
    pub fn start(&self, id: TransferId) {
        let now = Instant::now();
        let mut inner = self.lock();
        let Some(e) = inner.tasks.get_mut(&id.get()) else {
            return;
        };
        if e.is_terminal() || e.state == TransferState::Running {
            return;
        }
        e.set_state(TransferState::Running);
        e.sample_at = now;
        e.sample_done = e.rec.done;
        self.emit(e, now);
    }

    /// 更新进度；忽略回退、终态后的迟到事件。
    pub fn progress(&self, id: TransferId, done: u64, total: u64) {
        self.progress_at(id, done, total, Instant::now());
    }

    fn progress_at(&self, id: TransferId, done: u64, total: u64, now: Instant) {
        let mut inner = self.lock();
        let Some(e) = inner.tasks.get_mut(&id.get()) else {
            return;
        };
        if e.is_terminal() || e.state == TransferState::Paused {
            return;
        }
        // 进度单调：分块回退（重开文件、服务器短读）不得让进度条倒退。
        if done < e.rec.done {
            return;
        }
        if total > 0 {
            e.rec.total = total;
        }
        e.rec.done = done;
        e.sample(now);
        if done >= e.rec.total && e.rec.total > 0 || e.should_emit(now) {
            self.emit(e, now);
        }
    }

    /// 完成：终态恰好一次；done 归一到 total。
    pub fn complete(&self, id: TransferId) {
        self.terminal(id, TransferState::Completed, None);
    }

    /// 失败：记录错误文本（可复制给用户）。
    pub fn fail(&self, id: TransferId, error: impl Into<String>) {
        self.terminal(id, TransferState::Failed, Some(error.into()));
    }

    fn terminal(&self, id: TransferId, next: TransferState, error: Option<String>) {
        let now = Instant::now();
        let mut inner = self.lock();
        let Some(e) = inner.tasks.get_mut(&id.get()) else {
            return;
        };
        if e.is_terminal() {
            return;
        }
        e.terminal_emitted = true;
        e.set_state(next);
        e.rec.error = error;
        if next == TransferState::Completed {
            e.rec.done = e.rec.total;
        }
        e.clear_rate();
        self.emit(e, now);
        Self::push_finished(&mut inner, id.get());
    }

    /// 请求暂停：置中止标志，协议层在下一个分块边界停止。
    /// 返回 false 表示任务不存在、已结束或已请求取消。
    pub fn pause(&self, id: TransferId) -> bool {
        let inner = self.lock();
        let Some(e) = inner.tasks.get(&id.get()) else {
            return false;
        };
        if e.is_terminal() || e.state == TransferState::Paused {
            return false;
        }
        match e.abort.intent() {
            // 重复点击暂停是幂等的；已请求取消则不回退成暂停。
            Some(AbortIntent::Pause) => return true,
            Some(AbortIntent::Cancel) => return false,
            None => {}
        }
        e.abort.0.store(ABORT_PAUSE, Ordering::Relaxed);
        true
    }

    /// 请求取消（终态由 [`Self::finish_aborted`] 落地；已暂停任务没有执行者确认，
    /// 直接落成 cancelled）。
    pub fn cancel(&self, id: TransferId) -> bool {
        let now = Instant::now();
        let mut inner = self.lock();
        let Some(e) = inner.tasks.get_mut(&id.get()) else {
            return false;
        };
        if e.is_terminal() {
            return false;
        }
        if e.state == TransferState::Paused {
            e.terminal_emitted = true;
            e.set_state(TransferState::Cancelled);
            e.clear_rate();
            self.emit(e, now);
            Self::push_finished(&mut inner, id.get());
            return true;
        }
        // 重复取消幂等；已请求暂停则升级为取消（用户改主意）。
        if e.abort.intent() == Some(AbortIntent::Cancel) {
            return true;
        }
        e.abort.0.store(ABORT_CANCEL, Ordering::Relaxed);
        true
    }

    /// 协议层确认已停止：按中止意图落成 paused 或 cancelled。
    /// 返回落定后的状态字符串。
    pub fn finish_aborted(&self, id: TransferId) -> Option<String> {
        let now = Instant::now();
        let mut inner = self.lock();
        let e = inner.tasks.get_mut(&id.get())?;
        if e.is_terminal() {
            return Some(e.rec.state.clone());
        }
        let intent = e.abort.intent();
        e.clear_rate();
        match intent {
            Some(AbortIntent::Pause) => {
                e.set_state(TransferState::Paused);
                e.abort.0.store(ABORT_NONE, Ordering::Relaxed);
                self.emit(e, now);
                Some("paused".to_string())
            }
            // 取消，或没有显式意图（会话关闭等）都按取消处理。
            _ => {
                e.terminal_emitted = true;
                e.set_state(TransferState::Cancelled);
                self.emit(e, now);
                Self::push_finished(&mut inner, id.get());
                Some("cancelled".to_string())
            }
        }
    }

    /// 取中止句柄（协议层轮询）。
    pub fn abort_handle(&self, id: TransferId) -> Option<AbortHandle> {
        self.lock().tasks.get(&id.get()).map(|e| e.abort.clone())
    }

    /// 恢复暂停的任务：重置中止标志与速度采样，返回重跑所需的 op。
    /// 不可续传的任务会清零进度，从头开始。
    pub fn resume(&self, id: TransferId) -> Option<TransferOp> {
        self.restart(id, TransferState::Paused)
    }

    /// 重试失败/已取消的任务（可续传任务保留偏移）。
    pub fn retry(&self, id: TransferId) -> Option<TransferOp> {
        self.restart(id, TransferState::Failed)
            .or_else(|| self.restart(id, TransferState::Cancelled))
    }

    fn restart(&self, id: TransferId, expected: TransferState) -> Option<TransferOp> {
        let now = Instant::now();
        let mut inner = self.lock();
        let e = inner.tasks.get_mut(&id.get())?;
        if e.state != expected {
            return None;
        }
        e.terminal_emitted = false;
        e.abort.0.store(ABORT_NONE, Ordering::Relaxed);
        e.rec.error = None;
        e.clear_rate();
        if !e.rec.resumable {
            e.rec.done = 0;
            e.rec.offset = 0;
        } else {
            e.rec.offset = e.rec.done;
        }
        e.sample_at = now;
        e.sample_done = e.rec.done;
        e.set_state(TransferState::Queued);
        let op = e.op.clone();
        self.emit(e, now);
        Some(op)
    }

    /// 任务快照（按 id 升序）。
    pub fn list(&self) -> Vec<TransferRecord> {
        self.lock().tasks.values().map(|e| e.rec.clone()).collect()
    }

    pub fn get(&self, id: TransferId) -> Option<TransferRecord> {
        self.lock().tasks.get(&id.get()).map(|e| e.rec.clone())
    }

    /// 清空全部终态任务（保留进行中/暂停），返回清除数量。
    pub fn clear_finished(&self) -> usize {
        let mut inner = self.lock();
        let ids: Vec<u64> = inner
            .tasks
            .iter()
            .filter(|(_, e)| e.terminal_emitted)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            inner.tasks.remove(id);
        }
        inner.finished_order.retain(|id| !ids.contains(id));
        ids.len()
    }

    /// 会话关闭：中止该会话的全部未结束任务，返回仍需取消协议令牌的任务 id
    /// （暂停中的任务没有执行者，直接落成 cancelled）。
    pub fn cancel_session(&self, sid: SessionId) -> Vec<TransferId> {
        let now = Instant::now();
        let mut inner = self.lock();
        let pending: Vec<(u64, bool)> = inner
            .tasks
            .values()
            .filter(|e| e.rec.session_id == sid.get() && !e.is_terminal())
            .map(|e| (e.rec.id, e.state == TransferState::Paused))
            .collect();
        let mut out = Vec::new();
        for (id, paused) in pending {
            let Some(e) = inner.tasks.get_mut(&id) else {
                continue;
            };
            if paused {
                e.terminal_emitted = true;
                e.set_state(TransferState::Cancelled);
                e.clear_rate();
                self.emit(e, now);
                Self::push_finished(&mut inner, id);
            } else {
                e.abort.0.store(ABORT_CANCEL, Ordering::Relaxed);
                out.push(TransferId(id));
            }
        }
        out
    }

    /// 未结束任务数（状态栏汇总）。
    #[allow(dead_code)]
    pub fn active_count(&self) -> usize {
        self.lock()
            .tasks
            .values()
            .filter(|e| !e.is_terminal())
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> (
        Arc<TransferRegistry>,
        tokio::sync::broadcast::Receiver<Event>,
    ) {
        let bus = Arc::new(EventBus::new(256));
        let rx = bus.subscribe();
        (Arc::new(TransferRegistry::new(bus)), rx)
    }

    fn sftp_op() -> TransferOp {
        TransferOp::Sftp {
            task: TransferTask::new(
                TransferDirection::Download,
                SessionId(1),
                "/remote/a.bin",
                std::path::PathBuf::from("C:/tmp/a.bin"),
                100,
            ),
        }
    }

    fn register(reg: &TransferRegistry, id: u64, resumable: bool) -> TransferId {
        let tid = TransferId(id);
        reg.register(
            tid,
            sftp_op(),
            SessionId(1),
            "sftp",
            TransferDirection::Download,
            "a.bin".into(),
            "C:/tmp/a.bin".into(),
            "/remote/a.bin".into(),
            100,
            resumable,
            0,
        );
        tid
    }

    fn drain(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    fn transfer_states(events: &[Event]) -> Vec<(String, u64, u64)> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::TransferEvent {
                    state, done, total, ..
                } => Some((state.clone(), *done, *total)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn pause_resume_keeps_offset_and_is_not_terminal() {
        let (reg, mut rx) = registry();
        let id = register(&reg, 1, true);
        reg.start(id);
        reg.progress(id, 40, 100);
        assert!(reg.pause(id));
        // 暂停请求后、协议层确认前仍在运行。
        assert_eq!(reg.get(id).unwrap().state, "running");
        assert_eq!(reg.finish_aborted(id).as_deref(), Some("paused"));
        let rec = reg.get(id).unwrap();
        assert_eq!(rec.state, "paused");
        assert_eq!(rec.done, 40);
        assert!(!rec.is_terminal());

        let op = reg.resume(id).expect("paused 可恢复");
        assert!(matches!(op, TransferOp::Sftp { .. }));
        assert_eq!(reg.get(id).unwrap().state, "queued");
        assert_eq!(reg.get(id).unwrap().offset, 40);
        reg.start(id);
        reg.progress(id, 60, 100);
        assert_eq!(reg.get(id).unwrap().done, 60);

        let states = transfer_states(&drain(&mut rx));
        assert!(states.iter().any(|(s, _, _)| s == "paused"));
        assert!(states.iter().any(|(s, _, _)| s == "queued"));
    }

    #[test]
    fn cancel_is_terminal_once_and_late_events_are_ignored() {
        let (reg, mut rx) = registry();
        let id = register(&reg, 2, true);
        reg.start(id);
        reg.progress(id, 10, 100);
        assert!(reg.cancel(id));
        assert_eq!(reg.finish_aborted(id).as_deref(), Some("cancelled"));
        // 迟到事件不得再改变状态或发第二个终态。
        reg.progress(id, 50, 100);
        reg.fail(id, "late error");
        reg.complete(id);
        let rec = reg.get(id).unwrap();
        assert_eq!(rec.state, "cancelled");
        assert_eq!(rec.done, 10);
        let terminals = transfer_states(&drain(&mut rx))
            .into_iter()
            .filter(|(s, _, _)| matches!(s.as_str(), "completed" | "failed" | "cancelled"))
            .count();
        assert_eq!(terminals, 1, "终态必须恰好一次");
        // 已结束后不再接受暂停/取消。
        assert!(!reg.pause(id));
        assert!(!reg.cancel(id));
    }

    #[test]
    fn progress_is_monotonic_and_final_completion_normalizes() {
        let (reg, _rx) = registry();
        let id = register(&reg, 3, true);
        reg.start(id);
        reg.progress(id, 70, 100);
        reg.progress(id, 30, 100); // 回退被忽略
        assert_eq!(reg.get(id).unwrap().done, 70);
        reg.complete(id);
        let rec = reg.get(id).unwrap();
        assert_eq!(rec.state, "completed");
        assert_eq!(rec.done, 100);
        assert_eq!(rec.total, 100);
    }

    #[test]
    fn progress_events_are_throttled_but_terminal_always_sent() {
        let bus = Arc::new(EventBus::new(256));
        let mut rx = bus.subscribe();
        let reg = TransferRegistry::new(bus);
        let id = register(&reg, 4, true);
        let t0 = Instant::now();
        reg.start(id);
        drain(&mut rx);
        // 200ms 内、不足 1% 的小步进应合并（total=10000，1% = 100 字节）。
        for done in 1..=5u64 {
            reg.progress_at(id, done, 10_000, t0 + Duration::from_millis(10));
        }
        let events = transfer_states(&drain(&mut rx));
        assert_eq!(events.len(), 0, "200ms 内的小步进应合并: {events:?}");
        // 1% 变化立即发送。
        reg.progress_at(id, 150, 10_000, t0 + Duration::from_millis(20));
        assert_eq!(transfer_states(&drain(&mut rx)).len(), 1);
        // 200ms 后即使不足 1% 也发送。
        reg.progress_at(id, 160, 10_000, t0 + Duration::from_millis(250));
        assert_eq!(transfer_states(&drain(&mut rx)).len(), 1);
        reg.complete(id);
        let events = transfer_states(&drain(&mut rx));
        assert_eq!(events.last().unwrap().0, "completed");
    }

    #[test]
    fn speed_and_eta_are_estimated_from_samples() {
        let (reg, _rx) = registry();
        let id = register(&reg, 5, true);
        let t0 = Instant::now();
        reg.start(id);
        reg.progress_at(id, 0, 1000, t0);
        reg.progress_at(id, 500, 1000, t0 + Duration::from_secs(1));
        let rec = reg.get(id).unwrap();
        assert!(rec.speed > 0, "应有速度估计: {rec:?}");
        assert!(rec.eta.is_some());
        reg.complete(id);
        assert_eq!(reg.get(id).unwrap().speed, 0);
        assert_eq!(reg.get(id).unwrap().eta, None);
    }

    #[test]
    fn retry_of_non_resumable_task_restarts_from_zero() {
        let (reg, _rx) = registry();
        let id = register(&reg, 6, false);
        reg.start(id);
        reg.progress(id, 60, 100);
        reg.fail(id, "网络中断");
        assert_eq!(reg.get(id).unwrap().state, "failed");
        assert_eq!(reg.get(id).unwrap().error.as_deref(), Some("网络中断"));
        let op = reg.retry(id).expect("失败任务可重试");
        assert!(matches!(op, TransferOp::Sftp { .. }));
        let rec = reg.get(id).unwrap();
        assert_eq!(rec.state, "queued");
        assert_eq!(rec.done, 0, "不可续传任务重试必须从头开始");
        assert!(rec.error.is_none());
    }

    #[test]
    fn retry_of_resumable_task_keeps_offset() {
        let (reg, _rx) = registry();
        let id = register(&reg, 7, true);
        reg.start(id);
        reg.progress(id, 60, 100);
        reg.fail(id, "超时");
        reg.retry(id).unwrap();
        let rec = reg.get(id).unwrap();
        assert_eq!(rec.done, 60);
        assert_eq!(rec.offset, 60);
    }

    #[test]
    fn clear_finished_keeps_active_tasks() {
        let (reg, _rx) = registry();
        let done = register(&reg, 8, true);
        let running = register(&reg, 9, true);
        reg.start(done);
        reg.complete(done);
        reg.start(running);
        assert_eq!(reg.clear_finished(), 1);
        assert!(reg.get(done).is_none());
        assert!(reg.get(running).is_some());
        assert_eq!(reg.active_count(), 1);
    }

    #[test]
    fn cancel_session_marks_only_that_sessions_tasks() {
        let (reg, _rx) = registry();
        let a = register(&reg, 10, true);
        reg.start(a);
        // 另一个会话的任务
        let b = TransferId(11);
        reg.register(
            b,
            sftp_op(),
            SessionId(2),
            "sftp",
            TransferDirection::Upload,
            "b.bin".into(),
            "C:/tmp/b.bin".into(),
            "/remote/b.bin".into(),
            10,
            true,
            0,
        );
        let cancelled = reg.cancel_session(SessionId(1));
        assert_eq!(cancelled, vec![a]);
        assert_eq!(reg.finish_aborted(a).as_deref(), Some("cancelled"));
        assert_eq!(reg.get(b).unwrap().state, "queued");
    }

    #[test]
    fn cancel_while_paused_is_immediate() {
        let (reg, mut rx) = registry();
        let id = register(&reg, 12, true);
        reg.start(id);
        reg.progress(id, 30, 100);
        reg.pause(id);
        reg.finish_aborted(id);
        assert_eq!(reg.get(id).unwrap().state, "paused");
        // 暂停中的任务没有执行者来确认中止：取消必须立即落终态。
        assert!(reg.cancel(id));
        assert_eq!(reg.get(id).unwrap().state, "cancelled");
        assert!(!reg.cancel(id), "终态后取消应返回 false");
        let states = transfer_states(&drain(&mut rx));
        assert_eq!(
            states.iter().filter(|(s, _, _)| s == "cancelled").count(),
            1
        );
    }

    #[test]
    fn tree_report_serializes_issues_and_summarizes_failures() {
        let report = TreeTransferReportDto {
            files: 2,
            directories: 1,
            bytes: 10,
            skipped_links: 1,
            skipped_other: 1,
            rest_fallbacks: 1,
            already_complete: 1,
            skipped: vec![TransferIssueDto {
                path: "/bad".into(),
                kind: "other".into(),
                reason: "非法名字".into(),
            }],
            failed: vec![TransferIssueDto {
                path: "/a.txt".into(),
                kind: "file".into(),
                reason: "550 denied".into(),
            }],
        };
        assert!(report.has_failures());
        let summary = report.failure_summary().unwrap();
        assert!(summary.contains("1 项失败"));
        assert!(summary.contains("/a.txt"));
        assert!(summary.contains("550 denied"));
        let json = serde_json::to_string(&report).unwrap();
        for field in [
            "files",
            "directories",
            "bytes",
            "skippedLinks",
            "skippedOther",
            "restFallbacks",
            "alreadyComplete",
            "skipped",
            "failed",
        ] {
            assert!(
                json.contains(&format!("\"{field}\"")),
                "缺少 wire 字段 {field}"
            );
        }
        assert!(TreeTransferReportDto::default().failure_summary().is_none());
    }

    #[test]
    fn safe_local_entry_name_rejects_traversal_and_separators() {
        for bad in ["", ".", "..", "a/b", "a\nb", "a\0b"] {
            assert!(safe_local_entry_name(bad).is_err(), "{bad:?}");
        }
        assert!(safe_local_entry_name("ok.txt").is_ok());
        #[cfg(windows)]
        {
            for bad in ["a\\b", "CON", "a:b", "trail."] {
                assert!(safe_local_entry_name(bad).is_err(), "{bad:?}");
            }
        }
        #[cfg(not(windows))]
        {
            // Unix 文件名允许反斜杠与冒号（仅 `/` 与 NUL 是分隔符/非法字符）。
            assert_eq!(safe_local_entry_name("a\\b").unwrap(), "a\\b");
            assert_eq!(safe_local_entry_name("a:b").unwrap(), "a:b");
            assert_eq!(safe_local_entry_name("CON").unwrap(), "CON");
        }
    }

    #[test]
    fn register_evicts_oldest_finished_history_beyond_cap() {
        let (reg, _rx) = registry();
        for i in 0..(MAX_HISTORY as u64 + 3) {
            let id = register(&reg, 1000 + i, true);
            reg.start(id);
            reg.complete(id);
        }
        let list = reg.list();
        assert!(list.len() <= MAX_HISTORY, "历史应有上限: {}", list.len());
        // 最新的任务一定还在。
        assert!(reg.get(TransferId(1000 + MAX_HISTORY as u64 + 2)).is_some());
    }
}
