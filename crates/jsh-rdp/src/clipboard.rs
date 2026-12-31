//! RDP CLIPRDR 静态虚拟通道的剪贴板后端（文本 + 文件双向重定向）。
//!
//! `ironrdp-cliprdr 0.9` 的 `CliprdrBackend` 回调只拿到 `&mut self`（后端自身），
//! 无法直接调用 `Cliprdr::{initiate_copy, initiate_paste, submit_format_data}`——
//! 这些方法属于会话持有的 SVC 处理器。因此后端把所有需要“上行”的动作通过
//! `std::sync::mpsc` 投递 `ClipboardMessage`，由 `client.rs` 的会话主循环取出并
//! 调用 `ActiveStage::process_svc_processor_messages::<CliprdrClient>` 编码发送。
//!
//! 支持 CF_UNICODETEXT（UTF-16LE）与 CF_HDROP 文件剪贴板（文件按需流式读写）：
//! - 本地 → 远端：粘贴本地文件，远端按偏移请求内容，这里只读需要的分块；
//! - 远端 → 本地：远端复制文件后，先取文件清单，再逐文件请求大小与分块，
//!   落到 `JSH_RDP_DROP_DIR`（默认系统临时目录）后通知前端。
//!
//! 任何回调都绝不阻塞会话主循环。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static DEFAULT_DROP_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

/// 设置 RDP 剪贴板远端文件默认落地目录（替代修改进程全局环境变量 `JSH_RDP_DROP_DIR`）。
pub fn set_default_drop_dir(dir: PathBuf) {
    let mut guard = DEFAULT_DROP_DIR
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some(dir);
}

fn default_drop_dir() -> Option<PathBuf> {
    DEFAULT_DROP_DIR
        .get()
        .and_then(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

/// 新会话启动时尽力清理过期的 `drop-*` 落地目录；不碰最近可能仍被活动会话/
/// 前端消费的目录（超过 [`STALE_DROP_DIR_AGE`] 才删除）。
fn cleanup_stale_drop_dirs(drop_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(drop_dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("drop-") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age < STALE_DROP_DIR_AGE {
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(entry.path()) {
            warn!(
                "清理过期 RDP 剪贴板落地目录失败 {}: {e}",
                entry.path().display()
            );
        }
    }
}

/// 新会话启动时清理超过该年龄的旧 `drop-*` 落地目录。
const STALE_DROP_DIR_AGE: Duration = Duration::from_secs(24 * 60 * 60);

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend};
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
    PackedFileList,
};
use ironrdp_core::impl_as_any;
use tokio::sync::mpsc as tmpsc;
use tracing::{info, warn};

use crate::client::RdpEvent;
use crate::options::{
    RdpClipboardOptions, ENV_CLIPBOARD_MAX_BATCHES, ENV_CLIPBOARD_MAX_TOTAL_BYTES,
    PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES, PROFILE_OPTION_CLIPBOARD_MAX_BATCHES,
    PROFILE_OPTION_CLIPBOARD_MAX_TOTAL_BYTES,
};

/// 后端 → 会话主循环的信号。
///
/// 除 crate 的 [`ClipboardMessage`] 外，还需要两类 crate 0.9 没有公开 API 的动作：
/// - 自行发送 Lock/Unlock：crate 只在格式列表里出现 `FileGroupDescriptorW` 时才自动
///   加锁；只提供 CF_HDROP 的旧式服务端（如 Win7）需要我们自己锁住文件流数据。
/// - 延迟重试：异步数据对象在就绪前会对 FormatDataRequest 回 `CB_RESPONSE_FAIL`，
///   立即放弃就永远拿不到数据；重试必须延迟，不能阻塞会话主循环。
#[derive(Debug)]
pub(crate) enum ClipboardSignal {
    /// 交给 CLIPRDR crate 处理的常规动作。
    Message(ClipboardMessage),
    /// 发送 Lock Clipboard Data（clipDataId 由本后端分配并跟踪）。
    Lock(u32),
    /// 发送 Unlock Clipboard Data。
    Unlock(u32),
    /// 延迟后重新请求某个格式的数据。
    RetryPaste {
        format: ClipboardFormatId,
        delay: Duration,
    },
    /// 延迟到期：会话主循环确认后端仍需要该重试后再发请求。
    RetryPasteNow { format: ClipboardFormatId },
}

/// 后端 → 会话主循环的信号通道。
pub(crate) type ClipboardSignalTx = mpsc::Sender<ClipboardSignal>;

/// 异步数据对象重试上限（含首次请求之外的重试次数）。
const HDROP_MAX_RETRIES: u32 = 5;

/// 第 `attempt` 次重试前的等待时间：覆盖数据对象异步准备（AsyncFlag）常见耗时。
fn hdrop_retry_delay(attempt: u32) -> Duration {
    Duration::from_millis(match attempt {
        1 => 200,
        2 => 500,
        3 => 1_000,
        4 => 2_000,
        _ => 3_000,
    })
}

/// 我们自己发起的锁 id 基址：避开 crate 内部从 1 开始的计数器，避免两者撞号。
const OWN_LOCK_BASE: u32 = 0x4A53_0000;

/// 本地待发送条目（文件或目录；远端粘贴时按需流式读取文件内容）。
#[derive(Debug, Clone)]
pub(crate) struct LocalFile {
    pub path: PathBuf,
    pub name: String,
    /// 在本次复制集合中的相对父目录（`\` 分隔）；顶层条目为 None。
    pub relative_path: Option<String>,
    pub is_dir: bool,
    pub size: u64,
}

impl LocalFile {
    pub(crate) fn to_descriptor(&self) -> FileDescriptor {
        let mut desc = FileDescriptor::new(self.name.clone());
        if self.is_dir {
            desc = desc.with_attributes(ClipboardFileAttributes::DIRECTORY);
        } else {
            desc = desc
                .with_attributes(ClipboardFileAttributes::ARCHIVE)
                .with_file_size(self.size);
        }
        if let Some(ref rel) = self.relative_path {
            if !rel.is_empty() {
                desc = desc.with_relative_path(rel.clone());
            }
        }
        desc
    }
}

/// 本地目录递归展开上限：与拖入展开一致，防止误复制整盘或符号链接循环。
const MAX_LOCAL_ENTRIES: usize = 2000;
const MAX_LOCAL_DEPTH: usize = 16;

/// 把本机路径列表（文件与目录混合）展开为 CLIPRDR 文件描述符条目：
/// - 保留目录条目（`is_dir = true`）与子项相对路径（`relative_path`），远端粘贴可还原完整目录树；
/// - 父目录先于子项出现（符合 MS-RDPECLIP 规范）；
/// - 跳过不存在的路径与符号链接（不跟随）。
pub(crate) fn collect_local_entries(paths: &[String]) -> Vec<LocalFile> {
    let mut out = Vec::new();
    let mut seen_top = HashSet::new();
    for raw in paths {
        if out.len() >= MAX_LOCAL_ENTRIES {
            break;
        }
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let path = PathBuf::from(raw);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            warn!("跳过符号链接: {raw}");
            continue;
        }
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        // 同一顶层集合内按平台大小写语义去重，避免重名条目冲突。
        let top_key = if cfg!(windows) {
            name.to_lowercase()
        } else {
            name.clone()
        };
        if !seen_top.insert(top_key) {
            continue;
        }
        if meta.is_file() {
            out.push(LocalFile {
                path,
                name,
                relative_path: None,
                is_dir: false,
                size: meta.len(),
            });
        } else if meta.is_dir() {
            out.push(LocalFile {
                path: path.clone(),
                name: name.clone(),
                relative_path: None,
                is_dir: true,
                size: 0,
            });
            walk_local_dir(&path, &name, 1, &mut out);
        }
    }
    out
}

fn walk_local_dir(dir: &Path, rel_prefix: &str, depth: usize, out: &mut Vec<LocalFile>) {
    if depth > MAX_LOCAL_DEPTH || out.len() >= MAX_LOCAL_ENTRIES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        if out.len() >= MAX_LOCAL_ENTRIES {
            break;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() {
            continue;
        }
        let child_path = entry.path();
        if ft.is_dir() {
            out.push(LocalFile {
                path: child_path.clone(),
                name: name.clone(),
                relative_path: Some(rel_prefix.to_string()),
                is_dir: true,
                size: 0,
            });
            let next_rel = format!("{rel_prefix}\\{name}");
            walk_local_dir(&child_path, &next_rel, depth + 1, out);
        } else if ft.is_file() {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push(LocalFile {
                path: child_path,
                name,
                relative_path: Some(rel_prefix.to_string()),
                is_dir: false,
                size,
            });
        }
    }
}

/// 文件剪贴板上限：避免恶意/异常对端把内存或磁盘写满。
const MAX_FILES: usize = 2000;
const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_CHUNK: u32 = 64 * 1024;

/// 远端文件下载状态（一次粘贴的整批文件）。
#[derive(Debug)]
struct RemoteTransfer {
    dir: PathBuf,
    files: Vec<FileDescriptor>,
    index: usize,
    stream_id: u32,
    data_id: Option<u32>,
    /// 已收到 SIZE 响应的当前文件大小（None = 正在等待 SIZE）。
    size: Option<u64>,
    written: u64,
    /// 本批次已累计写入字节数（受配额上限限制）。
    total_written: u64,
    file: Option<File>,
    /// 当前正在写入的文件路径：失败/中止时删除半成品，避免它被当作完整文件写进剪贴板。
    path: Option<PathBuf>,
    skipped: usize,
}

/// 本地剪贴板后端：持有待提供文本/文件 + 远端事件通道。
#[derive(Debug)]
pub(crate) struct JshClipboardBackend {
    /// 本地已复制、等待远端请求时延迟渲染的文本（本地 → 远端）。
    local_text: Option<String>,
    /// 本地待发送文件（本地 → 远端，按需流式读取）。
    local_files: Vec<LocalFile>,
    /// 远端 LockData 锁定的本地文件列表快照（clipDataId → 快照），
    /// 避免大文件传输期间本地剪贴板变化导致读错文件或失败。
    locked_local_files: HashMap<u32, Vec<LocalFile>>,
    /// 当前内容是否已向远端宣告过（避免每次收到格式列表都重复宣告，
    /// 在服务器回显格式列表时形成无限往返、占满会话循环）。
    announced: bool,
    /// 远端复制到本地文本时上报的事件通道（远端 → 本地）。
    event_tx: tmpsc::Sender<RdpEvent>,
    /// 后端动作回传会话主循环的通道。
    signal_tx: ClipboardSignalTx,
    /// 临时目录（CLIPRDR 初始化 PDU 需要）。
    temp_dir: String,
    /// 远端文件落地目录。
    drop_dir: PathBuf,
    /// 落地子目录递增序号（避免同一秒内连续复制落进同一目录互相覆盖/混杂）。
    next_drop_seq: u32,
    /// 远端 → 本地文件传输状态。
    remote: Option<RemoteTransfer>,
    /// 发起 FileContents 请求用的流 id 计数器。
    next_stream: u32,
    /// 我们自己发出的剪贴板锁 id（crate 不跟踪；CF_HDROP 旧式路径使用）。
    own_lock: Option<u32>,
    /// 下一个自用锁 id。
    next_own_lock: u32,
    /// 最近一次发出的 FormatDataRequest 对应的格式（响应不带格式 id，靠顺序配对）。
    last_paste_format: Option<ClipboardFormatId>,
    /// 当前文件列表请求已重试次数（异步数据对象未就绪时递增）。
    paste_retries: u32,
    /// 上一次远端格式列表的签名（id 升序）：同一列表重复到达时不能重开粘贴，
    /// 否则会 Unlock 掉正在等待响应的那把锁并换新锁，把请求打断。
    last_format_signature: Option<Vec<u32>>,
    /// 当前配额窗口内已落盘的远端剪贴板字节数（窗口到期可重置）。
    received_bytes_total: u64,
    /// 当前配额窗口内已创建的远端文件批次目录数。
    batches_started: u32,
    /// 当前配额窗口起点（窗口到期后两个计数归零，长会话不会永久停摆）。
    quota_window_start: Instant,
    /// 最近一次已接受的远端文件批次 `(data_id, 清单指纹)`，用于去重。
    last_accepted_batch: Option<(Option<u32>, u64)>,
    /// 是否允许远端复制文件后无需本地动作自动落盘（默认关闭；由
    /// [`RdpClipboardOptions::allow_remote_files`] 控制，profile 选项或
    /// `JSH_RDP_ALLOW_REMOTE_CLIPBOARD_FILES=1` 兼容环境变量）。
    remote_files_enabled: bool,
    /// 可配置的配额上限与重置窗口。
    max_total_transfer_bytes: u64,
    max_batches: u32,
    quota_window: Option<Duration>,
    /// 是否已向用户提示过「远端文件剪贴板未启用」（每会话一次，避免刷屏）。
    remote_files_disabled_notified: bool,
}

// `CliprdrBackend: AsAny`；ironrdp-core 0.3 的 AsAny 没有 blanket impl，必须显式实现。
impl_as_any!(JshClipboardBackend);

impl JshClipboardBackend {
    pub(crate) fn new(
        signal_tx: ClipboardSignalTx,
        event_tx: tmpsc::Sender<RdpEvent>,
        options: RdpClipboardOptions,
    ) -> Self {
        let drop_dir = std::env::var_os("JSH_RDP_DROP_DIR")
            .map(PathBuf::from)
            .or_else(default_drop_dir)
            .unwrap_or_else(|| std::env::temp_dir().join("jokershell-rdp-drop"));
        cleanup_stale_drop_dirs(&drop_dir);
        Self {
            local_text: None,
            local_files: Vec::new(),
            locked_local_files: HashMap::new(),
            announced: false,
            event_tx,
            signal_tx,
            temp_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            drop_dir,
            next_drop_seq: 1,
            remote: None,
            next_stream: 1,
            own_lock: None,
            next_own_lock: OWN_LOCK_BASE + 1,
            last_paste_format: None,
            paste_retries: 0,
            last_format_signature: None,
            received_bytes_total: 0,
            batches_started: 0,
            quota_window_start: Instant::now(),
            last_accepted_batch: None,
            remote_files_enabled: options.allow_remote_files,
            max_total_transfer_bytes: options.max_total_transfer_bytes,
            max_batches: options.max_batches,
            quota_window: options.quota_window,
            remote_files_disabled_notified: false,
        }
    }

    /// 配额窗口到期时清零窗口内计数，避免长会话累计后永久拒绝新批次。
    fn reset_quota_if_window_elapsed(&mut self) {
        let Some(window) = self.quota_window else {
            return;
        };
        if window.is_zero() {
            return;
        }
        if self.quota_window_start.elapsed() >= window {
            self.received_bytes_total = 0;
            self.batches_started = 0;
            self.quota_window_start = Instant::now();
        }
    }

    /// 远端文件剪贴板被关闭时发出用户可见提示（每会话一次），并继续处理文本格式。
    fn notify_remote_files_disabled(&mut self) {
        if self.remote_files_disabled_notified {
            return;
        }
        self.remote_files_disabled_notified = true;
        let msg = format!(
            "已忽略远端文件剪贴板（当前连接未启用远端文件接收）。如需接收远端复制的文件，请在连接配置启用「允许远端剪贴板文件」（选项 {PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES}=true）或设置环境变量 JSH_RDP_ALLOW_REMOTE_CLIPBOARD_FILES=1"
        );
        info!("{msg}");
        let _ = self.event_tx.try_send(RdpEvent::Info(msg));
    }

    /// 本地 Ctrl+V 时写入待提供文本。
    pub(crate) fn set_local_text(&mut self, text: String) {
        self.local_text = Some(text);
        self.local_files.clear();
        self.announced = false;
    }

    /// 标记当前本地内容已由会话主循环主动宣告过。
    pub(crate) fn mark_announced(&mut self) {
        self.announced = true;
    }

    /// 本地粘贴文件时写入待发送文件列表。
    pub(crate) fn set_local_files(&mut self, files: Vec<LocalFile>) {
        self.local_files = files;
        self.local_text = None;
        self.announced = false;
    }

    /// 主动向远端宣告本地文件剪贴板（不等服务器请求格式列表）。
    ///
    /// 文本路径由会话循环直接发 `SendInitiateCopy`；文件路径必须由后端发
    /// `SendInitiateFileCopy`，否则远端永远不知道本地有文件可粘贴。
    /// 与 `on_request_format_list` 共用 `announced` 标志：宣告后服务器回显的
    /// 格式列表请求不会再次宣告（避免无限往返）。
    pub(crate) fn announce_local_files(&mut self) {
        if self.announced || self.local_files.is_empty() {
            return;
        }
        self.announced = true;
        let files = self
            .local_files
            .iter()
            .map(LocalFile::to_descriptor)
            .collect();
        self.post(ClipboardMessage::SendInitiateFileCopy(files));
    }

    fn post(&self, msg: ClipboardMessage) {
        self.post_signal(ClipboardSignal::Message(msg));
    }

    fn post_signal(&self, signal: ClipboardSignal) {
        if self.signal_tx.send(signal).is_err() {
            warn!("CLIPRDR 后端信号通道已关闭，忽略剪贴板动作");
        }
    }

    /// 释放我们自己的剪贴板锁（若有）。crate 不跟踪这把锁，必须自己发 Unlock。
    fn release_own_lock(&mut self) {
        if let Some(id) = self.own_lock.take() {
            self.post_signal(ClipboardSignal::Unlock(id));
        }
    }

    /// 为只提供 CF_HDROP 的远端启动文件列表请求：先 Lock，再请求 DROPFILES。
    ///
    /// ironrdp-cliprdr 只在格式列表出现 `FileGroupDescriptorW` 时自动加锁；
    /// Win7 等旧式服务端只宣告 CF_HDROP，此时锁必须由我们自己发。
    fn start_hdrop_paste(&mut self) {
        self.release_own_lock();
        // 新一次复制取代旧的：中止未完成的旧传输并删除半成品。
        if let Some(mut old) = self.remote.take() {
            Self::abort_current_file(&mut old);
        }
        let id = self.next_own_lock;
        self.next_own_lock = self.next_own_lock.wrapping_add(1).max(OWN_LOCK_BASE + 1);
        self.own_lock = Some(id);
        self.paste_retries = 0;
        self.last_paste_format = Some(ClipboardFormatId::CF_HDROP);
        // 顺序敏感：Lock 必须先于 FormatDataRequest 到达服务端。
        self.post_signal(ClipboardSignal::Lock(id));
        self.post(ClipboardMessage::SendInitiatePaste(
            ClipboardFormatId::CF_HDROP,
        ));
    }

    /// 文件列表请求失败：可能是异步数据对象尚未就绪（AsyncFlag），延迟重试；
    /// 超过上限才放弃并解锁。绝不立即放弃，也绝不阻塞主循环等待。
    fn retry_or_give_up_paste(&mut self) {
        let Some(format) = self.last_paste_format else {
            warn!("远端剪贴板数据响应为错误，忽略");
            return;
        };
        if self.paste_retries < HDROP_MAX_RETRIES {
            self.paste_retries += 1;
            let delay = hdrop_retry_delay(self.paste_retries);
            info!(
                "远端剪贴板数据请求失败（{format:?}，第 {} 次），{}ms 后重试（异步数据对象可能尚未就绪）",
                self.paste_retries,
                delay.as_millis()
            );
            self.post_signal(ClipboardSignal::RetryPaste { format, delay });
            return;
        }
        warn!(
            "远端剪贴板数据请求连续失败 {} 次，放弃本次粘贴",
            HDROP_MAX_RETRIES + 1
        );
        self.last_paste_format = None;
        self.paste_retries = 0;
        self.release_own_lock();
        // 让用户知道不是“没反应”：旧系统（Win7 已知）不提供远端 → 本机文件数据。
        let _ = self.event_tx.try_send(RdpEvent::Info(
            "远端拒绝提供文件数据：该系统可能不支持「远端 → 本机」文件剪贴板，可改用共享目录"
                .into(),
        ));
    }

    /// 延迟重试到期时是否仍然需要它：期间可能已开始新的一次复制（重试计数归零）
    /// 或已放弃（格式被清空），此时必须丢弃旧重试，避免重复请求。
    pub(crate) fn wants_retry(&self, format: ClipboardFormatId) -> bool {
        self.last_paste_format == Some(format) && self.paste_retries > 0
    }

    /// 新建一次远端文件接收：独立落地目录 + 传输状态，随后请求第一个文件的大小。
    fn start_remote_transfer(&mut self, files: Vec<FileDescriptor>, data_id: Option<u32>) {
        if files.is_empty() {
            return;
        }
        self.reset_quota_if_window_elapsed();
        if self.received_bytes_total >= self.max_total_transfer_bytes {
            warn!(
                "远端剪贴板配额窗口内累计接收 {} 字节已达上限 {}，拒绝新批次",
                self.received_bytes_total, self.max_total_transfer_bytes
            );
            self.release_own_lock();
            let msg = format!(
                "远端剪贴板文件接收已达配额上限（当前窗口已接收 {} 字节，上限 {} 字节），已拒绝新批次；可在连接配置调高 {PROFILE_OPTION_CLIPBOARD_MAX_TOTAL_BYTES}（或环境变量 {ENV_CLIPBOARD_MAX_TOTAL_BYTES}），或等待配额窗口重置",
                self.received_bytes_total, self.max_total_transfer_bytes
            );
            let _ = self.event_tx.try_send(RdpEvent::Info(msg));
            return;
        }
        if self.batches_started >= self.max_batches {
            warn!(
                "远端剪贴板配额窗口内批次目录数已达上限 {}，拒绝新批次",
                self.max_batches
            );
            self.release_own_lock();
            let msg = format!(
                "远端剪贴板文件批次已达配额上限（当前窗口 {} / 上限 {}），已拒绝新批次；可在连接配置调高 {PROFILE_OPTION_CLIPBOARD_MAX_BATCHES}（或环境变量 {ENV_CLIPBOARD_MAX_BATCHES}），或等待配额窗口重置",
                self.batches_started, self.max_batches
            );
            let _ = self.event_tx.try_send(RdpEvent::Info(msg));
            return;
        }
        if files.len() > MAX_FILES {
            warn!(
                "远端文件数 {} 超过上限 {MAX_FILES}，只接收前 {MAX_FILES} 个",
                files.len()
            );
        }
        let files: Vec<FileDescriptor> = files.into_iter().take(MAX_FILES).collect();
        let seq = self.next_drop_seq;
        self.next_drop_seq = self.next_drop_seq.wrapping_add(1).max(1);
        let dir = self.drop_dir.join(format!(
            "drop-{}-{}-{seq}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            warn!("创建下载目录失败 {}: {e}", dir.display());
            self.release_own_lock();
            return;
        }
        self.batches_started = self.batches_started.saturating_add(1);
        // 上一次粘贴还没传完就被新清单取代：删掉旧的半成品，避免它混进后续结果。
        if let Some(mut old) = self.remote.take() {
            Self::abort_current_file(&mut old);
        }
        info!("远端复制的文件清单: {} 个 → {}", files.len(), dir.display());
        self.remote = Some(RemoteTransfer {
            dir,
            files,
            index: 0,
            stream_id: 0,
            data_id,
            size: None,
            written: 0,
            total_written: 0,
            file: None,
            path: None,
            skipped: 0,
        });
        self.process_current_remote_entry();
    }

    /// 处理当前远端条目：目录条目直接建目录并继续下一项（MS-RDPECLIP 规定目录不请求
    /// FileContents）；普通文件则发起 SIZE 请求。
    fn process_current_remote_entry(&mut self) {
        loop {
            let Some(rt) = self.remote.as_mut() else {
                return;
            };
            if rt.index >= rt.files.len() {
                self.finish_remote_transfer();
                return;
            }
            let desc = &rt.files[rt.index];
            let is_dir = desc
                .attributes
                .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY));
            if !is_dir {
                self.request_size();
                return;
            }
            let name = safe_file_name(&desc.name);
            if cfg!(windows) && ironrdp_cliprdr::is_windows_device_name(&name) {
                warn!("远端目录名是 Windows 保留设备名，跳过: {name}");
                rt.skipped += 1;
                rt.index += 1;
                continue;
            }
            let Some(parent) = safe_relative_dir(&rt.dir, desc.relative_path.as_deref()) else {
                warn!("远端目录相对路径非法，跳过: {:?}", desc.relative_path);
                rt.skipped += 1;
                rt.index += 1;
                continue;
            };
            let target = parent.join(&name);
            if let Err(e) = std::fs::create_dir_all(&target) {
                warn!("创建远端目录失败 {}: {e}", target.display());
                rt.skipped += 1;
            } else {
                info!("已创建远端目录 {}", target.display());
            }
            rt.index += 1;
        }
    }

    /// 整批远端条目接收完毕：通知前端并释放自持锁。
    fn finish_remote_transfer(&mut self) {
        let Some(rt) = self.remote.take() else {
            return;
        };
        let msg = if rt.skipped > 0 {
            format!(
                "RDP 剪贴板文件已保存到 {}（{} 个条目，{} 个跳过）",
                rt.dir.display(),
                rt.files.len().saturating_sub(rt.skipped),
                rt.skipped
            )
        } else {
            format!(
                "RDP 剪贴板文件已保存到 {}（{} 个条目）",
                rt.dir.display(),
                rt.files.len()
            )
        };
        info!("{msg}");
        let _ = self.event_tx.try_send(RdpEvent::FilesReceived {
            dir: rt.dir.to_string_lossy().into_owned(),
        });
        // 整批文件收完：释放我们为 CF_HDROP 数据加的锁。
        self.release_own_lock();
    }

    /// CF_HDROP 的 DROPFILES 响应 → 文件描述符列表 → 开始逐文件拉取。
    fn begin_hdrop_transfer(&mut self, paths: Vec<String>) {
        let files: Vec<FileDescriptor> = paths
            .iter()
            .filter_map(|p| {
                let name = p.rsplit(['\\', '/']).next().unwrap_or(p).trim().to_string();
                (!name.is_empty()).then(|| FileDescriptor::new(name))
            })
            .collect();
        if files.is_empty() {
            warn!("CF_HDROP 文件列表为空，放弃本次粘贴");
            self.release_own_lock();
            return;
        }
        let data_id = self.own_lock;
        let fingerprint = file_list_fingerprint(&files);
        self.last_accepted_batch = Some((data_id, fingerprint));
        self.start_remote_transfer(files, data_id);
    }

    /// 请求当前下载文件的大小（SIZE 标志，cbRequested 必须为 8）。
    fn request_size(&mut self) {
        let Some(rt) = self.remote.as_mut() else {
            return;
        };
        rt.stream_id = self.next_stream;
        self.next_stream = self.next_stream.wrapping_add(1).max(1);
        rt.size = None;
        rt.written = 0;
        rt.file = None;
        rt.path = None;
        let req = FileContentsRequest {
            stream_id: rt.stream_id,
            index: rt.index as i32,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: rt.data_id,
        };
        self.post(ClipboardMessage::SendFileContentsRequest(req));
    }

    /// 请求当前下载文件从 `position` 开始的一块数据。
    ///
    /// 长度必须钳到剩余字节：MS-RDPECLIP 2.2.5.3 要求 RANGE 请求不越过文件末尾，
    /// ironrdp-cliprdr 会按文件描述符里的大小校验并直接拒绝越界请求（返回错误响应）。
    fn request_range(&mut self, position: u64) {
        let Some(rt) = self.remote.as_mut() else {
            return;
        };
        let Some(size) = rt.size else {
            return;
        };
        let remaining = size.saturating_sub(position);
        if remaining == 0 {
            return;
        }
        let requested = remaining.min(u64::from(MAX_CHUNK)) as u32;
        rt.stream_id = self.next_stream;
        self.next_stream = self.next_stream.wrapping_add(1).max(1);
        let req = FileContentsRequest {
            stream_id: rt.stream_id,
            index: rt.index as i32,
            flags: FileContentsFlags::RANGE,
            position,
            requested_size: requested,
            data_id: rt.data_id,
        };
        self.post(ClipboardMessage::SendFileContentsRequest(req));
    }

    /// 放弃当前文件：关闭句柄并删除半成品（不能让它以“完整文件”进入剪贴板）。
    fn abort_current_file(rt: &mut RemoteTransfer) {
        rt.file = None;
        if let Some(path) = rt.path.take() {
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!("删除半成品文件失败 {}: {e}", path.display());
                }
            }
        }
    }

    /// 结束当前文件，开始下一个；全部完成时通知前端。
    fn advance_file(&mut self) {
        let Some(rt) = self.remote.as_mut() else {
            return;
        };
        rt.index += 1;
        if rt.index >= rt.files.len() {
            self.finish_remote_transfer();
            return;
        }
        self.process_current_remote_entry();
    }

    /// 远端文件列表已到手（来自 FileGroupDescriptorW，或 CF_HDROP 的兼容响应）。
    fn accept_remote_file_list(&mut self, files: &[FileDescriptor], data_id: Option<u32>) {
        self.last_paste_format = None;
        self.paste_retries = 0;
        if !self.remote_files_enabled {
            // 纵深防御：即使服务端未经格式列表请求直接推送文件清单，也绝不落盘。
            info!("已忽略远端文件列表（当前连接未启用远端剪贴板文件接收）");
            self.notify_remote_files_disabled();
            self.release_own_lock();
            return;
        }
        if files.is_empty() {
            return;
        }
        // 注意：CliprdrBackend API 只暴露远端格式列表回调，没有「本地用户粘贴」事件，
        // 因此无法在保持协议兼容的前提下等待用户显式粘贴动作；这里通过按
        // data_id/清单指纹去重 + 连接级字节配额 + 批次数上限限制远端自动拉取的影响面。
        let fingerprint = file_list_fingerprint(files);
        if let Some((last_id, last_fp)) = self.last_accepted_batch {
            let same_data_id = data_id.is_some() && last_id == data_id;
            let same_in_progress = self.remote.is_some() && last_fp == fingerprint;
            if same_data_id || same_in_progress {
                info!("远端剪贴板文件列表重复（data_id={data_id:?}），忽略");
                return;
            }
        }
        self.last_accepted_batch = Some((data_id, fingerprint));
        self.start_remote_transfer(files.to_vec(), data_id);
    }
}

/// 远端文件清单指纹（名称/大小/相对路径/时间）：用于按 data_id 去重重复通知。
fn file_list_fingerprint(files: &[FileDescriptor]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for f in files {
        f.name.hash(&mut hasher);
        f.file_size.hash(&mut hasher);
        f.relative_path.hash(&mut hasher);
        f.last_write_time.hash(&mut hasher);
    }
    hasher.finish()
}

impl Drop for JshClipboardBackend {
    fn drop(&mut self) {
        // 断开会话时清理未完成批次的半成品与落地目录；已完成批次留给过期清理。
        if let Some(mut rt) = self.remote.take() {
            Self::abort_current_file(&mut rt);
            let _ = std::fs::remove_dir_all(&rt.dir);
        }
    }
}

/// 只保留文件名、去掉路径分隔符与非法字符，防止路径穿越。
fn safe_file_name(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("file")
        .trim()
        .to_string();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "file".to_string()
    } else {
        cleaned
    }
}

/// 把远端提供的相对父目录安全拼接到落地根目录内：
/// 逐段清洗非法字符、跳过 `.`/`..` 防止路径穿越、拒绝 Windows 保留设备名。
fn safe_relative_dir(base: &Path, relative_path: Option<&str>) -> Option<PathBuf> {
    let mut dir = base.to_path_buf();
    let Some(rel) = relative_path else {
        return Some(dir);
    };
    for part in rel.split(['\\', '/']) {
        let trimmed = part.trim();
        if trimmed.is_empty() || trimmed == "." {
            continue;
        }
        if trimmed == ".." {
            return None;
        }
        let cleaned = safe_file_name(trimmed);
        if cfg!(windows) && ironrdp_cliprdr::is_windows_device_name(&cleaned) {
            return None;
        }
        dir.push(cleaned);
    }
    Some(dir)
}

/// 在目录内取一个不冲突的文件名（重名追加 (1)、(2)…）。
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
    for i in 1..10_000 {
        let n = if ext.is_empty() {
            format!("{stem} ({i})")
        } else {
            format!("{stem} ({i}).{ext}")
        };
        let candidate = dir.join(n);
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-{}", std::process::id()))
}

/// 解析 CF_HDROP（`DROPFILES`）：20 字节头 + `pFiles` 偏移处双 NUL 结尾的文件列表。
///
/// `fWide = TRUE` 按 UTF-16LE 解码（Windows 现代版本的标准形态）；`fWide = FALSE`
/// 的旧 ANSI 形态没有代码页信息，这里按 UTF-8 尽力解码并保留原始字节可读性。
pub(crate) fn parse_hdrop(bytes: &[u8]) -> Vec<String> {
    const HEADER: usize = 20;
    if bytes.len() < HEADER {
        return Vec::new();
    }
    let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let wide = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) != 0;
    let Some(body) = bytes.get(offset..) else {
        return Vec::new();
    };
    if wide {
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let mut out = Vec::new();
        let mut start = 0usize;
        for (i, unit) in units.iter().enumerate() {
            if *unit == 0 {
                if i > start {
                    out.push(String::from_utf16_lossy(&units[start..i]));
                }
                start = i + 1;
            }
        }
        out
    } else {
        body.split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect()
    }
}

impl CliprdrBackend for JshClipboardBackend {
    fn temporary_directory(&self) -> &str {
        &self.temp_dir
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        // 与 mstsc.exe / FreeRDP 一致的完整流式文件剪贴板能力集：
        // - USE_LONG_FORMAT_NAMES：支持 FileGroupDescriptorW 等长格式名；
        // - STREAM_FILECLIP_ENABLED：按需流式读写文件；
        // - FILECLIP_NO_FILE_PATHS：告知 Windows rdpclip.exe 走流式文件描述符而非 \\tsclient 路径；
        // - CAN_LOCK_CLIPDATA：文件传输期间锁定剪贴板快照，避免被覆盖；
        // - HUGE_FILE_SUPPORT_ENABLED：允许 > 2GB/4GB 偏移的 RANGE 请求。
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        info!("CLIPRDR 剪贴板通道已就绪（文本 + 文件双向）");
        // 连接前本地就已有文件：初始化阶段不能发文件列表（initiate_file_copy
        // 要求通道已 Ready），就绪后再补宣告。
        if !self.local_files.is_empty() {
            self.announced = false;
            self.announce_local_files();
        }
    }

    fn on_request_format_list(&mut self) {
        // MS-RDPECLIP 3.2.5.1：客户端收到 Monitor Ready 后必须发一次 Format List
        // 才算完成初始化，即使剪贴板为空也要发空列表。只在确有内容时才发，会让
        // 通道一直停在 Initialization：没先复制过本地内容就直接在远端 Ctrl+C 时，
        // initiate_paste 会被 crate 拒绝（"clipboard channel is not in Ready state"）。
        // 重复宣告会让服务器反复回格式列表，主循环被无限往返占满（表现为 RDP 卡死），
        // 所以用 announced 标志保证只发一次。
        if self.announced {
            return;
        }
        self.announced = true;
        if self.local_text.is_some() {
            self.post(ClipboardMessage::SendInitiateCopy(vec![
                ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            ]));
        } else {
            // 本地文件留到 on_ready 后再宣告（见上）。
            self.post(ClipboardMessage::SendInitiateCopy(Vec::new()));
        }
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        capabilities: ClipboardGeneralCapabilityFlags,
    ) {
        info!("CLIPRDR 协商能力: {capabilities:?}");
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        // 诊断：远端复制时提供了哪些格式（文件剪贴板必须出现文件列表格式）。
        // 同时打印长格式名：文件列表以名称 "FileGroupDescriptorW" 标识（ID 是动态分配的）。
        let formats: Vec<String> = available_formats
            .iter()
            .map(|f| match &f.name {
                Some(n) => format!("{:?}({})", f.id, n.value()),
                None => format!("{:?}", f.id),
            })
            .collect();
        info!("远端剪贴板有新内容，可用格式: {formats:?}");
        // 同一份剪贴板可能被服务端重复宣告（初始化同步 + 变化通知）。文件传输期间
        // 重复处理会 Unlock 掉正在等待响应的锁并换新锁，请求因此永远收不到响应。
        let mut signature: Vec<u32> = available_formats.iter().map(|f| f.id.value()).collect();
        signature.sort_unstable();
        let duplicate = self.last_format_signature.as_ref() == Some(&signature);
        self.last_format_signature = Some(signature);
        if duplicate && (self.own_lock.is_some() || self.remote.is_some()) {
            info!("远端格式列表重复（同一剪贴板），忽略以免打断进行中的文件请求");
            return;
        }
        // 远端宣布可粘贴：优先文件，其次文本。后端不能直接调 initiate_paste，
        // 交给主循环处理信号。
        //
        // 文件列表的规范格式是名称 "FileGroupDescriptorW"（ID 由系统动态分配，
        // 每个系统不同）。Win7 等旧式服务端只宣告 CF_HDROP：此时仍需请求它，
        // 但要先自行 Lock（crate 只在出现 FileGroupDescriptorW 时自动锁）。
        let file_group = available_formats
            .iter()
            .find(|fmt| {
                fmt.name
                    .as_ref()
                    .is_some_and(|n| n.value() == ClipboardFormatName::FILE_LIST.value())
            })
            .map(|fmt| fmt.id);
        let has_hdrop = available_formats
            .iter()
            .any(|fmt| fmt.id == ClipboardFormatId::CF_HDROP);
        if let Some(format) = file_group {
            if self.remote_files_enabled {
                info!("请求粘贴远端文件列表（FileGroupDescriptorW id={format:?}）");
                self.paste_retries = 0;
                self.last_paste_format = Some(format);
                self.post(ClipboardMessage::SendInitiatePaste(format));
                return;
            }
        } else if has_hdrop && self.remote_files_enabled {
            info!("远端只提供 CF_HDROP（无 FileGroupDescriptorW），主动加锁后请求文件列表");
            self.start_hdrop_paste();
            return;
        }
        if (file_group.is_some() || has_hdrop) && !self.remote_files_enabled {
            info!(
                "已拒绝自动请求远端文件列表（当前连接未启用远端剪贴板文件接收；选项 {PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES} / 环境变量 JSH_RDP_ALLOW_REMOTE_CLIPBOARD_FILES=1）"
            );
            self.notify_remote_files_disabled();
            // 关键：文件接收被关闭时不能直接 return，否则同一份剪贴板里同时提供的
            // CF_UNICODETEXT 文本格式会被跳过，表现为「复制了带文件的文本却粘不出来」。
        }
        if available_formats
            .iter()
            .any(|fmt| fmt.id == ClipboardFormatId::CF_UNICODETEXT)
        {
            self.last_paste_format = None;
            self.post(ClipboardMessage::SendInitiatePaste(
                ClipboardFormatId::CF_UNICODETEXT,
            ));
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        if request.format == ClipboardFormatId::CF_UNICODETEXT {
            // 远端请求本地剪贴板文本：用 UTF-16LE（含结尾 NUL）延迟渲染。
            let response = match &self.local_text {
                Some(text) => OwnedFormatDataResponse::new_unicode_string(text),
                None => OwnedFormatDataResponse::new_error(),
            };
            self.post(ClipboardMessage::SendFormatData(response));
        } else if request.format == ClipboardFormatId::CF_HDROP {
            // 远端请求本地文件清单：打包 FileGroupDescriptorW。
            let list = PackedFileList {
                files: self
                    .local_files
                    .iter()
                    .map(LocalFile::to_descriptor)
                    .collect(),
            };
            match OwnedFormatDataResponse::new_file_list(&list) {
                Ok(response) => self.post(ClipboardMessage::SendFormatData(response)),
                Err(e) => {
                    warn!("构造文件清单失败: {e}");
                    self.post(ClipboardMessage::SendFormatData(
                        OwnedFormatDataResponse::new_error(),
                    ));
                }
            }
        } else {
            self.post(ClipboardMessage::SendFormatData(
                OwnedFormatDataResponse::new_error(),
            ));
        }
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if response.is_error() {
            // 异步数据对象（AsyncFlag）在就绪前会回 CB_RESPONSE_FAIL：延迟重试，
            // 不要第一次失败就放弃。非文件格式没有记录 last_paste_format，直接忽略。
            self.retry_or_give_up_paste();
            return;
        }
        tracing::debug!("远端剪贴板数据响应: {} 字节", response.data().len());
        // 我们最近请求的是文件列表：CF_HDROP 的响应是 DROPFILES（不是 CLIPRDR_FILELIST），
        // 但也有服务端直接回文件列表，两种都要接。
        if let Some(format) = self.last_paste_format.take() {
            self.paste_retries = 0;
            if let Ok(list) = response.to_file_list() {
                info!("远端文件列表（{format:?}）: {} 个", list.files.len());
                self.accept_remote_file_list(&list.files, self.own_lock);
                return;
            }
            if format == ClipboardFormatId::CF_HDROP {
                let paths = parse_hdrop(response.data());
                info!("CF_HDROP 文件列表: {} 个路径", paths.len());
                if !paths.is_empty() {
                    self.begin_hdrop_transfer(paths);
                } else {
                    warn!("CF_HDROP 响应无法解析出文件路径");
                    self.release_own_lock();
                }
                return;
            }
        }
        // 兼容只提供 CF_HDROP 的服务端：ironrdp-cliprdr 按格式名识别文件列表，
        // Win7 等不发 FileGroupDescriptorW 名称时响应会落到这里。能解析成文件列表
        // 就自行进入接收流程。
        if let Ok(list) = response.to_file_list() {
            info!("远端文件列表（兼容路径）: {} 个", list.files.len());
            self.accept_remote_file_list(&list.files, self.own_lock);
            return;
        }
        match response.to_unicode_string() {
            Ok(text) => {
                // 绝不阻塞会话主循环：UI 消费慢时丢弃这次上报即可（剪贴板可再次复制）。
                if let Err(e) = self.event_tx.try_send(RdpEvent::ClipboardText(text)) {
                    warn!("剪贴板事件通道已满/关闭，丢弃一次远端文本: {e}");
                }
            }
            Err(e) => warn!("解码远端剪贴板 UTF-16LE 文本失败: {e}"),
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        // 远端请求本地文件内容：优先按 clipDataId 从锁定快照读取，防止传输期间
        // 本地剪贴板变化导致读错文件或中断；无锁时回退当前本地文件列表。
        // 负索引直接拒绝，绝不静默钳位为 0。
        let Ok(idx) = usize::try_from(request.index) else {
            self.post(ClipboardMessage::SendFileContentsResponse(
                FileContentsResponse::new_error(request.stream_id),
            ));
            return;
        };
        let source = request
            .data_id
            .and_then(|id| self.locked_local_files.get(&id))
            .unwrap_or(&self.local_files);
        let Some(f) = source.get(idx) else {
            self.post(ClipboardMessage::SendFileContentsResponse(
                FileContentsResponse::new_error(request.stream_id),
            ));
            return;
        };
        if f.is_dir {
            self.post(ClipboardMessage::SendFileContentsResponse(
                FileContentsResponse::new_error(request.stream_id),
            ));
            return;
        }
        if request.flags.contains(FileContentsFlags::SIZE) {
            self.post(ClipboardMessage::SendFileContentsResponse(
                FileContentsResponse::new_size_response(request.stream_id, f.size),
            ));
            return;
        }
        let want = request.requested_size.clamp(1, MAX_CHUNK) as usize;
        let mut buf = vec![0u8; want];
        let read = File::open(&f.path)
            .and_then(|mut file| {
                file.seek(SeekFrom::Start(request.position))?;
                file.read(&mut buf)
            })
            .map_err(|e| format!("读取本地文件失败 {}: {e}", f.path.display()));
        match read {
            Ok(n) => {
                buf.truncate(n);
                self.post(ClipboardMessage::SendFileContentsResponse(
                    FileContentsResponse::new_data_response(request.stream_id, buf),
                ));
            }
            Err(e) => {
                warn!("{e}");
                self.post(ClipboardMessage::SendFileContentsResponse(
                    FileContentsResponse::new_error(request.stream_id),
                ));
            }
        }
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.reset_quota_if_window_elapsed();
        let received_total = self.received_bytes_total;
        let max_total = self.max_total_transfer_bytes;
        let Some(rt) = self.remote.as_mut() else {
            return;
        };
        if response.stream_id() != rt.stream_id {
            warn!(
                "收到非当前请求的文件内容响应 stream_id={} 期望={}",
                response.stream_id(),
                rt.stream_id
            );
            return;
        }
        tracing::debug!(
            "文件内容响应 stream={} error={} {} 字节（index={} 已写 {} / {:?}）",
            response.stream_id(),
            response.is_error(),
            response.data().len(),
            rt.index,
            rt.written,
            rt.size
        );
        if response.is_error() {
            Self::abort_current_file(rt);
            rt.skipped += 1;
            self.advance_file();
            return;
        }
        let data = response.data().to_vec();
        match rt.size {
            None => {
                if data.len() != 8 {
                    warn!("文件大小响应长度异常: {}", data.len());
                    rt.skipped += 1;
                    self.advance_file();
                    return;
                }
                let size = u64::from_le_bytes(data.as_slice().try_into().unwrap());
                if size > MAX_FILE_SIZE {
                    warn!("远端文件过大（{size} 字节，上限 {MAX_FILE_SIZE}），跳过");
                    rt.skipped += 1;
                    self.advance_file();
                    return;
                }
                if received_total.saturating_add(size) > max_total {
                    warn!(
                        "远端剪贴板配额窗口内累计接收大小超限（已收 {} + 当前 {} > 上限 {}），跳过",
                        received_total, size, max_total
                    );
                    let msg = format!(
                        "远端剪贴板文件大小超过剩余配额（当前窗口已接收 {} + 当前 {} > 上限 {} 字节），已跳过该文件；可在连接配置调高 {PROFILE_OPTION_CLIPBOARD_MAX_TOTAL_BYTES}（或环境变量 {ENV_CLIPBOARD_MAX_TOTAL_BYTES}），或等待配额窗口重置",
                        received_total, size, max_total
                    );
                    let _ = self.event_tx.try_send(RdpEvent::Info(msg));
                    rt.skipped += 1;
                    self.advance_file();
                    return;
                }
                let desc = &rt.files[rt.index];
                let name = safe_file_name(&desc.name);
                // Windows 保留设备名（CON/NUL/COM1…）会让 File::create 打开设备而不是
                // 普通文件（可能挂起）：直接跳过。其它平台无此语义。
                if cfg!(windows) && ironrdp_cliprdr::is_windows_device_name(&name) {
                    warn!("远端文件名是 Windows 保留设备名，跳过: {name}");
                    rt.skipped += 1;
                    self.advance_file();
                    return;
                }
                let Some(parent_dir) = safe_relative_dir(&rt.dir, desc.relative_path.as_deref())
                else {
                    warn!("远端文件相对路径非法，跳过: {:?}", desc.relative_path);
                    rt.skipped += 1;
                    self.advance_file();
                    return;
                };
                if let Err(e) = std::fs::create_dir_all(&parent_dir) {
                    warn!("创建远端父目录失败 {}: {e}", parent_dir.display());
                    rt.skipped += 1;
                    self.advance_file();
                    return;
                }
                let path = unique_path(&parent_dir, &name);
                match File::create(&path) {
                    Ok(f) => {
                        rt.file = Some(f);
                        rt.path = Some(path.clone());
                        rt.size = Some(size);
                        rt.written = 0;
                        info!("开始接收远端文件 {}（{size} 字节）", path.display());
                        if size == 0 {
                            self.advance_file();
                        } else {
                            self.request_range(0);
                        }
                    }
                    Err(e) => {
                        warn!("创建下载文件失败 {}: {e}", path.display());
                        rt.skipped += 1;
                        self.advance_file();
                    }
                }
            }
            Some(size) => {
                let Some(file) = rt.file.as_mut() else {
                    rt.skipped += 1;
                    self.advance_file();
                    return;
                };
                // 远端可能虚报文件大小：绝不写入超过已宣告的 size（磁盘上限）。
                let remaining = size.saturating_sub(rt.written);
                let take = (data.len() as u64).min(remaining) as usize;
                if let Err(e) = file.write_all(&data[..take]) {
                    warn!("写入下载文件失败: {e}");
                    Self::abort_current_file(rt);
                    rt.skipped += 1;
                    self.advance_file();
                    return;
                }
                rt.written += take as u64;
                rt.total_written = rt.total_written.saturating_add(take as u64);
                self.received_bytes_total = self
                    .received_bytes_total
                    .saturating_add(take as u64);
                if data.len() as u64 > remaining {
                    warn!(
                        "远端文件数据超过宣告大小 {size} 字节，已截断（本次收到 {} 字节）",
                        data.len()
                    );
                }
                // 非零文件收到空数据块 = 远端提前中止；不能把不完整文件当作完成品。
                if data.is_empty() && rt.written < size {
                    warn!(
                        "远端返回空数据块但文件未传完（{}/{}），放弃该文件",
                        rt.written, size
                    );
                    Self::abort_current_file(rt);
                    rt.skipped += 1;
                    self.advance_file();
                    return;
                }
                if rt.written >= size {
                    if let Some(mut f) = rt.file.take() {
                        let _ = f.flush();
                    }
                    self.advance_file();
                } else {
                    let pos = rt.written;
                    self.request_range(pos);
                }
            }
        }
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], data_id: Option<u32>) {
        tracing::debug!(
            "on_remote_file_list: {} 个文件 data_id={data_id:?} 名称={:?}",
            files.len(),
            files.iter().map(|f| &f.name).collect::<Vec<_>>()
        );
        self.accept_remote_file_list(files, data_id);
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        // 快照当前本地文件列表，确保远端大文件粘贴期间即使本地剪贴板变更也能继续读取。
        const MAX_LOCKS: usize = 100;
        if !self.local_files.is_empty() && self.locked_local_files.len() < MAX_LOCKS {
            self.locked_local_files
                .insert(data_id.0, self.local_files.clone());
        }
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        self.locked_local_files.remove(&data_id.0);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 单元测试默认允许远端文件（生产默认由 RdpClipboardOptions 控制）。
    fn test_clipboard_options() -> RdpClipboardOptions {
        RdpClipboardOptions {
            allow_remote_files: true,
            ..RdpClipboardOptions::default()
        }
    }

    fn backend() -> (JshClipboardBackend, SignalRx) {
        let (tx, rx) = mpsc::channel();
        let (etx, _erx) = tmpsc::channel(1);
        (
            JshClipboardBackend::new(tx, etx, test_clipboard_options()),
            SignalRx(rx),
        )
    }

    /// 测试用接收端：把 `ClipboardSignal::Message` 解包成 crate 的 `ClipboardMessage`，
    /// 让不关心锁/重试的用例保持原有写法。
    struct SignalRx(mpsc::Receiver<ClipboardSignal>);

    impl SignalRx {
        fn try_recv(&mut self) -> Result<ClipboardMessage, mpsc::TryRecvError> {
            match self.0.try_recv() {
                Ok(ClipboardSignal::Message(m)) => Ok(m),
                Ok(other) => panic!("非预期信号: {other:?}"),
                Err(e) => Err(e),
            }
        }
    }

    /// 原始信号接收端：需要检查 Lock/Unlock/RetryPaste 的用例使用。
    fn backend_raw() -> (JshClipboardBackend, mpsc::Receiver<ClipboardSignal>) {
        let (tx, rx) = mpsc::channel();
        let (etx, _erx) = tmpsc::channel(1);
        (
            JshClipboardBackend::new(tx, etx, test_clipboard_options()),
            rx,
        )
    }

    /// 构造 CF_HDROP（DROPFILES + UTF-16LE 双 NUL 列表）。
    fn encode_hdrop(paths: &[&str]) -> Vec<u8> {
        let mut data = vec![0u8; 20];
        data[0..4].copy_from_slice(&20u32.to_le_bytes());
        data[16..20].copy_from_slice(&1u32.to_le_bytes());
        for p in paths {
            for unit in p.encode_utf16() {
                data.extend_from_slice(&unit.to_le_bytes());
            }
            data.extend_from_slice(&[0, 0]);
        }
        data.extend_from_slice(&[0, 0]);
        data
    }

    #[test]
    fn backend_declares_stream_fileclip_and_temp_dir() {
        let (b, _rx) = backend();
        assert!(b
            .client_capabilities()
            .contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED));
        assert!(!b.temporary_directory().is_empty());
    }

    #[test]
    fn backend_signals_paste_on_unicode_format_list() {
        let (mut b, mut rx) = backend();
        b.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]);
        match rx.try_recv().expect("应发出粘贴请求信号") {
            ClipboardMessage::SendInitiatePaste(id) => {
                assert_eq!(id, ClipboardFormatId::CF_UNICODETEXT)
            }
            other => panic!("非预期信号: {other:?}"),
        }
        // 无文本/文件格式时不应发信号。
        b.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_BITMAP)]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn backend_prefers_file_paste_when_remote_offers_files() {
        let (mut b, rx) = backend_raw();
        b.on_remote_copy(&[
            ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            ClipboardFormat::new(ClipboardFormatId::CF_HDROP),
        ]);
        // 只提供 CF_HDROP 时必须先 Lock（crate 只在 FileGroupDescriptorW 时自动锁）。
        match rx.try_recv().expect("应发 Lock") {
            ClipboardSignal::Lock(id) => assert_eq!(b.own_lock, Some(id)),
            other => panic!("非预期信号: {other:?}"),
        }
        match rx.try_recv().expect("应发出粘贴请求信号") {
            ClipboardSignal::Message(ClipboardMessage::SendInitiatePaste(id)) => {
                assert_eq!(id, ClipboardFormatId::CF_HDROP)
            }
            other => panic!("非预期信号: {other:?}"),
        }
    }

    #[test]
    fn backend_renders_local_text_as_unicode_data() {
        let (mut b, mut rx) = backend();
        b.set_local_text("你好 RDP".into());
        b.on_format_data_request(FormatDataRequest {
            format: ClipboardFormatId::CF_UNICODETEXT,
        });
        match rx.try_recv().expect("应发出格式数据响应信号") {
            ClipboardMessage::SendFormatData(data) => {
                // 编码为 UTF-16LE + NUL，且可正确解码回原文。
                assert_eq!(data.to_unicode_string().unwrap(), "你好 RDP");
            }
            other => panic!("非预期信号: {other:?}"),
        }
    }

    #[test]
    fn backend_announces_local_text_once() {
        let (mut b, mut rx) = backend();
        // 初始化：即使没有本地内容也必须发一次空格式列表（否则通道不进入 Ready）。
        b.on_request_format_list();
        match rx.try_recv().expect("初始化应发空格式列表") {
            ClipboardMessage::SendInitiateCopy(formats) => assert!(formats.is_empty()),
            other => panic!("非预期信号: {other:?}"),
        }
        // 有文本后只宣告一次，重复的格式列表不再回宣告（否则无限往返）。
        b.set_local_text("hello".into());
        b.on_request_format_list();
        assert!(matches!(
            rx.try_recv().expect("应宣告一次"),
            ClipboardMessage::SendInitiateCopy(_)
        ));
        b.on_request_format_list();
        assert!(rx.try_recv().is_err());
        // 新的本地文本可以再次宣告。
        b.set_local_text("world".into());
        b.on_request_format_list();
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn backend_announces_local_files_once_and_again_on_new_list() {
        let (mut b, mut rx) = backend();
        // 没有文件时宣告是空操作。
        b.announce_local_files();
        assert!(rx.try_recv().is_err());

        b.set_local_files(vec![LocalFile {
            path: "a.txt".into(),
            name: "a.txt".into(),
            relative_path: None,
            is_dir: false,
            size: 1,
        }]);
        b.announce_local_files();
        match rx.try_recv().expect("设置文件后应宣告一次") {
            ClipboardMessage::SendInitiateFileCopy(files) => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].name, "a.txt");
                assert_eq!(files[0].file_size, Some(1));
            }
            other => panic!("非预期信号: {other:?}"),
        }
        // 重复宣告、以及服务器回显的格式列表请求都不再宣告（否则无限往返）。
        b.announce_local_files();
        assert!(rx.try_recv().is_err());
        b.on_request_format_list();
        assert!(rx.try_recv().is_err());

        // 新的文件列表重置宣告状态，可以再次宣告。
        b.set_local_files(vec![LocalFile {
            path: "b.bin".into(),
            name: "b.bin".into(),
            relative_path: None,
            is_dir: false,
            size: 2,
        }]);
        b.announce_local_files();
        match rx.try_recv().expect("新文件列表应再次宣告") {
            ClipboardMessage::SendInitiateFileCopy(files) => {
                assert_eq!(files[0].name, "b.bin");
            }
            other => panic!("非预期信号: {other:?}"),
        }
    }

    #[test]
    fn safe_file_name_strips_paths_and_invalid_chars() {
        assert_eq!(safe_file_name("C:\\windows\\notepad.exe"), "notepad.exe");
        assert_eq!(safe_file_name("/etc/passwd"), "passwd");
        assert_eq!(safe_file_name("a<b>:c?.txt"), "a_b__c_.txt");
        assert_eq!(safe_file_name(".."), "file");
        assert_eq!(safe_file_name(""), "file");
    }

    #[test]
    fn unique_path_appends_counter() {
        let dir = std::env::temp_dir().join(format!("jsh-unique-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = unique_path(&dir, "x.txt");
        std::fs::write(&first, b"1").unwrap();
        let second = unique_path(&dir, "x.txt");
        assert_ne!(first, second);
        assert!(second.to_string_lossy().contains("(1)"));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn backend_serves_local_file_list_and_chunks() {
        let (mut b, mut rx) = backend();
        let dir = std::env::temp_dir().join(format!("jsh-fileclip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hello.txt");
        std::fs::write(&path, b"hello world").unwrap();
        b.set_local_files(vec![LocalFile {
            path: path.clone(),
            name: "hello.txt".into(),
            relative_path: None,
            is_dir: false,
            size: 11,
        }]);
        // 初始化阶段不能发文件列表（crate 要求 Ready），就绪后才宣告。
        b.on_ready();
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClipboardMessage::SendInitiateFileCopy(_)
        ));

        // 远端请求文件清单：编码后可解析回同名同大小。
        b.on_format_data_request(FormatDataRequest {
            format: ClipboardFormatId::CF_HDROP,
        });
        match rx.try_recv().unwrap() {
            ClipboardMessage::SendFormatData(data) => {
                let list = data.to_file_list().unwrap();
                assert_eq!(list.files.len(), 1);
                assert_eq!(list.files[0].name, "hello.txt");
                assert_eq!(list.files[0].file_size, Some(11));
            }
            other => panic!("非预期信号: {other:?}"),
        }

        // SIZE 请求 → 8 字节大小；RANGE 请求 → 真实文件内容（按偏移读取）。
        b.on_file_contents_request(FileContentsRequest {
            stream_id: 7,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        });
        match rx.try_recv().unwrap() {
            ClipboardMessage::SendFileContentsResponse(resp) => {
                assert_eq!(resp.stream_id(), 7);
                assert_eq!(resp.data(), 11u64.to_le_bytes());
            }
            other => panic!("非预期信号: {other:?}"),
        }
        b.on_file_contents_request(FileContentsRequest {
            stream_id: 8,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 6,
            requested_size: 1024,
            data_id: None,
        });
        match rx.try_recv().unwrap() {
            ClipboardMessage::SendFileContentsResponse(resp) => {
                assert_eq!(resp.data(), b"world");
            }
            other => panic!("非预期信号: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 模拟一次远端文件传输的测试台：直接驱动后端回调并捕获上行请求/下行事件。
    struct Harness {
        b: JshClipboardBackend,
        signals: mpsc::Receiver<ClipboardSignal>,
        events: tmpsc::Receiver<RdpEvent>,
        dir: PathBuf,
    }

    impl Harness {
        fn new(tag: &str) -> Self {
            Self::with_options(tag, test_clipboard_options())
        }

        fn with_options(tag: &str, options: RdpClipboardOptions) -> Self {
            let (tx, rx) = mpsc::channel();
            let (etx, erx) = tmpsc::channel(16);
            let mut b = JshClipboardBackend::new(tx, etx, options);
            let dir =
                std::env::temp_dir().join(format!("jsh-rdp-sim-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            b.drop_dir = dir.clone();
            Self {
                b,
                signals: rx,
                events: erx,
                dir,
            }
        }

        /// 取下一个上行文件内容请求（SIZE / RANGE）。
        fn next_request(&mut self) -> FileContentsRequest {
            let signal = self.signals.try_recv().expect("应发出文件内容请求");
            match signal {
                ClipboardSignal::Message(ClipboardMessage::SendFileContentsRequest(r)) => r,
                other => panic!("非预期信号: {other:?}"),
            }
        }

        /// 模拟远端响应。
        fn respond(&mut self, resp: FileContentsResponse<'static>) {
            self.b.on_file_contents_response(resp);
        }

        fn next_event(&mut self) -> Option<RdpEvent> {
            self.events.try_recv().ok()
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 正常链路：file list → SIZE → 多段 RANGE → FilesReceived。
    /// 覆盖多文件、零字节文件与最后一段不得越过文件尾（MS-RDPECLIP 2.2.5.3）。
    #[test]
    fn remote_file_transfer_streams_multiple_files_and_zero_byte() {
        let mut h = Harness::new("multi");
        let big = MAX_CHUNK as usize + 100;
        h.b.on_remote_file_list(
            &[
                FileDescriptor::new("a.txt").with_file_size(5),
                FileDescriptor::new("empty.bin").with_file_size(0),
                FileDescriptor::new("big.bin").with_file_size(big as u64),
            ],
            Some(42),
        );

        // 文件 1：SIZE → RANGE（长度钳到剩余 5 字节）→ 完成。
        let req = h.next_request();
        assert_eq!(req.index, 0);
        assert_eq!(req.flags, FileContentsFlags::SIZE);
        assert_eq!(req.data_id, Some(42), "请求必须带远端文件列表的 data_id");
        h.respond(FileContentsResponse::new_size_response(req.stream_id, 5));
        let req = h.next_request();
        assert_eq!(req.flags, FileContentsFlags::RANGE);
        assert_eq!(req.position, 0);
        assert!(
            u64::from(req.requested_size) <= 5,
            "RANGE 请求不得越过文件大小（远端会拒绝）"
        );
        h.respond(FileContentsResponse::new_data_response(
            req.stream_id,
            b"hello".to_vec(),
        ));

        // 文件 2：零字节文件只发 SIZE，不发 RANGE，直接进入下一个。
        let req = h.next_request();
        assert_eq!((req.index, req.flags), (1, FileContentsFlags::SIZE));
        h.respond(FileContentsResponse::new_size_response(req.stream_id, 0));
        let req = h.next_request();
        assert_eq!((req.index, req.flags), (2, FileContentsFlags::SIZE));

        // 文件 3：两段 RANGE，最后一段只请求剩余 100 字节。
        h.respond(FileContentsResponse::new_size_response(
            req.stream_id,
            big as u64,
        ));
        let req = h.next_request();
        assert_eq!(req.requested_size, MAX_CHUNK);
        h.respond(FileContentsResponse::new_data_response(
            req.stream_id,
            vec![7u8; MAX_CHUNK as usize],
        ));
        let req = h.next_request();
        assert_eq!(req.position, u64::from(MAX_CHUNK));
        assert_eq!(req.requested_size, 100);
        h.respond(FileContentsResponse::new_data_response(
            req.stream_id,
            vec![9u8; 100],
        ));

        match h.next_event().expect("全部完成后应上报 FilesReceived") {
            RdpEvent::FilesReceived { dir } => {
                let dir = Path::new(&dir);
                assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"hello");
                assert_eq!(
                    std::fs::read(dir.join("empty.bin")).unwrap(),
                    Vec::<u8>::new()
                );
                let got = std::fs::read(dir.join("big.bin")).unwrap();
                assert_eq!(got.len(), big);
                assert_eq!(
                    &got[..MAX_CHUNK as usize],
                    &vec![7u8; MAX_CHUNK as usize][..]
                );
                assert_eq!(&got[MAX_CHUNK as usize..], &[9u8; 100]);
            }
            other => panic!("非预期事件: {other:?}"),
        }
        assert!(h.next_event().is_none(), "每个文件只应上报一次");
    }

    /// 错误响应：SIZE 失败与 RANGE 失败都只跳过当前文件，后续文件继续；
    /// 已写入的半成品必须删除，不能作为完整文件进入剪贴板。
    #[test]
    fn remote_file_transfer_skips_error_responses_and_continues() {
        let mut h = Harness::new("errors");
        h.b.on_remote_file_list(
            &[
                FileDescriptor::new("bad-size.bin"),
                FileDescriptor::new("bad-data.bin"),
                FileDescriptor::new("good.txt"),
            ],
            None,
        );

        // 文件 1：SIZE 响应错误 → 跳过。
        let req = h.next_request();
        assert_eq!(req.index, 0);
        h.respond(FileContentsResponse::new_error(req.stream_id));

        // 文件 2：SIZE 正常，RANGE 响应错误 → 删除半成品。
        let req = h.next_request();
        assert_eq!((req.index, req.flags), (1, FileContentsFlags::SIZE));
        h.respond(FileContentsResponse::new_size_response(req.stream_id, 10));
        let req = h.next_request();
        assert_eq!(req.flags, FileContentsFlags::RANGE);
        h.respond(FileContentsResponse::new_error(req.stream_id));

        // 文件 3：正常完成。
        let req = h.next_request();
        assert_eq!((req.index, req.flags), (2, FileContentsFlags::SIZE));
        h.respond(FileContentsResponse::new_size_response(req.stream_id, 4));
        let req = h.next_request();
        h.respond(FileContentsResponse::new_data_response(
            req.stream_id,
            b"ok!?".to_vec(),
        ));

        match h.next_event().expect("应上报 FilesReceived") {
            RdpEvent::FilesReceived { dir } => {
                let dir = Path::new(&dir);
                assert!(!dir.join("bad-size.bin").exists());
                assert!(
                    !dir.join("bad-data.bin").exists(),
                    "失败文件的半成品必须删除"
                );
                assert_eq!(std::fs::read(dir.join("good.txt")).unwrap(), b"ok!?");
            }
            other => panic!("非预期事件: {other:?}"),
        }
    }

    /// 服务端只提供 CF_HDROP（不发 FileGroupDescriptorW 名称）时，响应会落到
    /// on_format_data_response；能解析为文件列表就必须自行进入接收流程。
    #[test]
    fn remote_file_list_via_cf_hdrop_fallback() {
        let (mut b, mut rx) = backend();
        let dir = std::env::temp_dir().join(format!("jsh-rdp-fallback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        b.drop_dir = dir.clone();

        let list = PackedFileList {
            files: vec![FileDescriptor::new("fallback.txt").with_file_size(3)],
        };
        let response = OwnedFormatDataResponse::new_file_list(&list).unwrap();
        b.on_format_data_response(response);

        match rx.try_recv().expect("应开始 SIZE 请求") {
            ClipboardMessage::SendFileContentsRequest(req) => {
                assert_eq!(req.flags, FileContentsFlags::SIZE);
                assert_eq!(req.index, 0);
            }
            other => panic!("非预期信号: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 远端虚报文件大小（宣告 4 字节却发 8 字节）：落盘必须截断到宣告大小，
    /// 不能无限写盘。
    #[test]
    fn remote_file_data_is_capped_at_announced_size() {
        let (mut b, _rx) = backend();
        let dir = std::env::temp_dir().join(format!("jsh-rdp-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        b.drop_dir = dir.clone();

        b.on_remote_file_list(&[FileDescriptor::new("big.bin")], None);
        let (stream, sub) = {
            let rt = b.remote.as_ref().expect("应进入远端文件接收状态");
            (rt.stream_id, rt.dir.clone())
        };
        b.on_file_contents_response(FileContentsResponse::new_size_response(stream, 4));
        let stream = b.remote.as_ref().expect("等待数据").stream_id;
        b.on_file_contents_response(FileContentsResponse::new_data_response(
            stream,
            vec![7u8; 8],
        ));

        let path = sub.join("big.bin");
        assert_eq!(std::fs::read(&path).expect("文件应存在"), vec![7u8; 4]);
        assert!(b.remote.is_none(), "超过宣告大小后应结束该文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_file_batches_are_limited_and_quota_is_window_resettable() {
        // 批次数上限：达到配额窗口上限后拒绝新批次、不发 SIZE 请求，并给出 UI 事件。
        let mut h = Harness::new("batch-limit");
        h.b.max_batches = 2;
        h.b.batches_started = 2;
        h.b.on_remote_file_list(&[FileDescriptor::new("a.txt")], None);
        assert!(h.b.remote.is_none());
        assert!(h.signals.try_recv().is_err(), "拒绝的批次不得发出请求");
        match h.next_event().expect("超批次上限应发出用户可见事件") {
            RdpEvent::Info(msg) => {
                assert!(msg.contains("配额") || msg.contains("上限"), "{msg}");
                assert!(msg.contains(PROFILE_OPTION_CLIPBOARD_MAX_BATCHES), "{msg}");
            }
            other => panic!("非预期事件: {other:?}"),
        }

        // 字节配额：窗口内累计，已接近上限时跳过新文件并提示。
        let mut h = Harness::new("conn-quota");
        h.b.max_total_transfer_bytes = 100;
        h.b.received_bytes_total = 99;
        h.b.on_remote_file_list(&[FileDescriptor::new("big.bin")], Some(9));
        let req = h.next_request();
        assert_eq!(req.flags, FileContentsFlags::SIZE);
        h.respond(FileContentsResponse::new_size_response(req.stream_id, 100));
        assert!(h.signals.try_recv().is_err(), "超配额文件不得发起 RANGE");
        let mut saw_quota_info = false;
        while let Some(event) = h.next_event() {
            match event {
                RdpEvent::Info(msg) => {
                    if msg.contains(PROFILE_OPTION_CLIPBOARD_MAX_TOTAL_BYTES) {
                        saw_quota_info = true;
                    }
                }
                RdpEvent::FilesReceived { .. } => {}
                other => panic!("非预期事件: {other:?}"),
            }
        }
        assert!(saw_quota_info, "超字节配额应发出包含配置项提示的用户事件");

        // 配额窗口到期后计数自动重置：长会话可继续接收新批次。
        let mut h = Harness::new("window-reset");
        h.b.max_batches = 1;
        h.b.batches_started = 1;
        h.b.quota_window = Some(Duration::from_secs(60));
        h.b.quota_window_start = Instant::now() - Duration::from_secs(61);
        h.b.on_remote_file_list(&[FileDescriptor::new("after.txt")], None);
        let req = h.next_request();
        assert_eq!(req.flags, FileContentsFlags::SIZE);
        assert_eq!(h.b.batches_started, 1, "窗口重置后只计新窗口的批次");
        assert_eq!(h.b.received_bytes_total, 0);
    }

    #[test]
    fn default_quota_is_relaxed_and_configurable() {
        assert!(
            RdpClipboardOptions::DEFAULT_MAX_TOTAL_TRANSFER_BYTES >= 1024 * 1024 * 1024,
            "默认字节配额应显著放宽（旧值 256 MiB 会中断长会话）"
        );
        assert!(
            RdpClipboardOptions::DEFAULT_MAX_BATCHES >= 128,
            "默认批次数应显著放宽（旧值 16 会中断长会话）"
        );
        let mut h = Harness::with_options(
            "custom-options",
            RdpClipboardOptions {
                allow_remote_files: true,
                max_total_transfer_bytes: 64,
                max_batches: 1,
                quota_window: None,
            },
        );
        h.b.on_remote_file_list(&[FileDescriptor::new("a.txt")], None);
        assert_eq!(h.b.max_total_transfer_bytes, 64);
        assert_eq!(h.b.max_batches, 1);
        assert!(h.b.quota_window.is_none());
    }

    #[test]
    fn duplicate_file_list_while_transfer_active_is_ignored() {
        let mut h = Harness::new("dedupe");
        let files = [FileDescriptor::new("a.txt").with_file_size(3)];
        h.b.on_remote_file_list(&files, Some(7));
        let req = h.next_request();
        assert_eq!(req.flags, FileContentsFlags::SIZE);
        // 同一 data_id 的重复清单不得重开批次/打断进行中的请求。
        h.b.on_remote_file_list(&files, Some(7));
        assert!(h.signals.try_recv().is_err());
    }

    #[test]
    fn parse_hdrop_roundtrip_and_malformed() {
        let data = encode_hdrop(&[r"C:\tmp\a.txt", r"D:\资料\报告.pdf"]);
        assert_eq!(
            parse_hdrop(&data),
            vec![r"C:\tmp\a.txt".to_string(), r"D:\资料\报告.pdf".to_string()]
        );
        // 不足头部 / pFiles 越界 / 空列表 → 空。
        assert!(parse_hdrop(&[]).is_empty());
        assert!(parse_hdrop(&[0u8; 10]).is_empty());
        let mut bad = encode_hdrop(&["x"]);
        bad[0] = 0xff;
        assert!(parse_hdrop(&bad).is_empty());
        assert!(parse_hdrop(&encode_hdrop(&[])).is_empty());
    }

    /// 只提供 CF_HDROP 的远端：先 Lock，再请求；失败不是立即放弃，而是延迟重试，
    /// 连续失败到上限后才解锁放弃。
    #[test]
    fn cf_hdrop_failure_retries_with_backoff_then_gives_up() {
        let (mut b, rx) = backend_raw();
        b.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_HDROP)]);

        let lock_id = match rx.try_recv().expect("应先加锁") {
            ClipboardSignal::Lock(id) => id,
            other => panic!("非预期信号: {other:?}"),
        };
        assert_eq!(b.own_lock, Some(lock_id));
        match rx.try_recv().expect("应请求 CF_HDROP") {
            ClipboardSignal::Message(ClipboardMessage::SendInitiatePaste(id)) => {
                assert_eq!(id, ClipboardFormatId::CF_HDROP)
            }
            other => panic!("非预期信号: {other:?}"),
        }

        // 第一次失败：只安排延迟重试，绝不立即放弃。
        b.on_format_data_response(OwnedFormatDataResponse::new_error());
        match rx.try_recv().expect("应安排重试") {
            ClipboardSignal::RetryPaste { format, delay } => {
                assert_eq!(format, ClipboardFormatId::CF_HDROP);
                assert_eq!(delay, hdrop_retry_delay(1));
            }
            other => panic!("非预期信号: {other:?}"),
        }
        assert!(b.wants_retry(ClipboardFormatId::CF_HDROP));

        // 后续失败：重试到上限后发 Unlock 并清理状态。
        let mut unlocked = false;
        for _ in 0..HDROP_MAX_RETRIES {
            b.on_format_data_response(OwnedFormatDataResponse::new_error());
            match rx.try_recv().expect("应有后续动作") {
                ClipboardSignal::RetryPaste { .. } => {}
                ClipboardSignal::Unlock(id) => {
                    assert_eq!(id, lock_id);
                    unlocked = true;
                }
                other => panic!("非预期信号: {other:?}"),
            }
        }
        assert!(unlocked, "重试耗尽后必须解锁");
        assert!(b.own_lock.is_none());
        assert!(!b.wants_retry(ClipboardFormatId::CF_HDROP));
    }

    /// CF_HDROP 的响应是 DROPFILES：解析出路径后按 index 拉取文件内容，
    /// 请求带我们自己那把锁的 data_id，完成后解锁。
    #[test]
    fn cf_hdrop_dropfiles_starts_file_transfer_and_unlocks() {
        let (mut b, rx) = backend_raw();
        let dir = std::env::temp_dir().join(format!("jsh-rdp-hdrop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        b.drop_dir = dir.clone();

        b.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_HDROP)]);
        let lock_id = match rx.try_recv().unwrap() {
            ClipboardSignal::Lock(id) => id,
            other => panic!("非预期信号: {other:?}"),
        };
        let _ = rx.try_recv().unwrap(); // SendInitiatePaste

        b.on_format_data_response(OwnedFormatDataResponse::new_data(encode_hdrop(&[
            r"C:\Users\Administrator\jshdrop\a.txt",
        ])));
        let req = match rx.try_recv().unwrap() {
            ClipboardSignal::Message(ClipboardMessage::SendFileContentsRequest(r)) => r,
            other => panic!("非预期信号: {other:?}"),
        };
        assert_eq!(req.flags, FileContentsFlags::SIZE);
        assert_eq!(req.index, 0);
        assert_eq!(req.data_id, Some(lock_id), "文件内容请求必须带自己的锁 id");

        // SIZE → RANGE → 数据：全部完成后 Unlock。
        b.on_file_contents_response(FileContentsResponse::new_size_response(req.stream_id, 3));
        let req = match rx.try_recv().unwrap() {
            ClipboardSignal::Message(ClipboardMessage::SendFileContentsRequest(r)) => r,
            other => panic!("非预期信号: {other:?}"),
        };
        assert_eq!(req.flags, FileContentsFlags::RANGE);
        b.on_file_contents_response(FileContentsResponse::new_data_response(
            req.stream_id,
            b"abc".to_vec(),
        ));
        match rx.try_recv().expect("完成后应解锁") {
            ClipboardSignal::Unlock(id) => assert_eq!(id, lock_id),
            other => panic!("非预期信号: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FileGroupDescriptorW 存在时走 crate 的既有路径（不加我们自己的锁）。
    #[test]
    fn named_file_group_descriptor_uses_crate_path() {
        let (mut b, rx) = backend_raw();
        let id = ClipboardFormatId::new(0xC0FE);
        b.on_remote_copy(&[ClipboardFormat::new(id).with_name(ClipboardFormatName::FILE_LIST)]);
        match rx.try_recv().expect("应请求文件列表") {
            ClipboardSignal::Message(ClipboardMessage::SendInitiatePaste(got)) => {
                assert_eq!(got, id)
            }
            other => panic!("非预期信号: {other:?}"),
        }
        // crate 自己负责加锁，后端不自持锁。
        assert!(b.own_lock.is_none());
        assert_eq!(b.last_paste_format, Some(id));
    }

    /// Windows 保留设备名不能让 File::create 打开设备：必须跳过并继续下一个文件。
    #[cfg(windows)]
    #[test]
    fn remote_file_transfer_skips_windows_device_names() {
        let mut h = Harness::new("devname");
        h.b.on_remote_file_list(
            &[
                FileDescriptor::new("CON.txt"),
                FileDescriptor::new("ok.txt"),
            ],
            None,
        );
        let req = h.next_request();
        assert_eq!(req.index, 0);
        h.respond(FileContentsResponse::new_size_response(req.stream_id, 5));
        // CON.txt 被跳过：下一个请求直接是 index 1。
        let req = h.next_request();
        assert_eq!(req.index, 1, "设备名必须跳过");
        h.respond(FileContentsResponse::new_size_response(req.stream_id, 1));
        let req = h.next_request();
        h.respond(FileContentsResponse::new_data_response(
            req.stream_id,
            b"x".to_vec(),
        ));
        match h.next_event().expect("应上报 FilesReceived") {
            RdpEvent::FilesReceived { dir } => {
                let dir = Path::new(&dir);
                assert!(!dir.join("CON.txt").exists());
                assert_eq!(std::fs::read(dir.join("ok.txt")).unwrap(), b"x");
            }
            other => panic!("非预期事件: {other:?}"),
        }
    }

    /// 本地目录展开：保留目录条目与相对路径，且父目录先于子项出现。
    #[test]
    fn collect_local_entries_preserves_directory_tree() {
        let root = std::env::temp_dir().join(format!("jsh-local-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("pkg").join("sub")).unwrap();
        std::fs::write(root.join("pkg").join("a.txt"), b"hello").unwrap();
        std::fs::write(root.join("pkg").join("sub").join("b.txt"), b"world!").unwrap();

        let entries = collect_local_entries(&[root.join("pkg").to_string_lossy().into_owned()]);
        assert_eq!(entries.len(), 4, "{entries:?}");
        assert!(
            entries[0].is_dir && entries[0].name == "pkg" && entries[0].relative_path.is_none()
        );
        let a = entries.iter().find(|e| e.name == "a.txt").expect("a.txt");
        assert_eq!(a.relative_path.as_deref(), Some("pkg"));
        assert_eq!(a.size, 5);
        let b = entries.iter().find(|e| e.name == "b.txt").expect("b.txt");
        assert_eq!(b.relative_path.as_deref(), Some("pkg\\sub"));
        assert_eq!(b.size, 6);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 远端复制目录树：目录条目不发 FileContentsRequest，直接建目录并按 relative_path 落盘。
    #[test]
    fn remote_file_transfer_preserves_directories_and_relative_paths() {
        let mut h = Harness::new("dirs");
        h.b.on_remote_file_list(
            &[
                FileDescriptor::new("folder").with_attributes(ClipboardFileAttributes::DIRECTORY),
                FileDescriptor::new("empty_sub")
                    .with_relative_path("folder")
                    .with_attributes(ClipboardFileAttributes::DIRECTORY),
                FileDescriptor::new("doc.txt")
                    .with_relative_path("folder")
                    .with_file_size(4),
            ],
            Some(9),
        );
        // 两个目录条目已被直接创建，首个请求应直接跳到 index=2（doc.txt）。
        let req = h.next_request();
        assert_eq!((req.index, req.flags), (2, FileContentsFlags::SIZE));
        h.respond(FileContentsResponse::new_size_response(req.stream_id, 4));
        let req = h.next_request();
        assert_eq!((req.index, req.flags), (2, FileContentsFlags::RANGE));
        h.respond(FileContentsResponse::new_data_response(
            req.stream_id,
            b"data".to_vec(),
        ));
        match h.next_event().expect("应上报 FilesReceived") {
            RdpEvent::FilesReceived { dir } => {
                let dir = Path::new(&dir);
                assert!(dir.join("folder").is_dir());
                assert!(dir.join("folder").join("empty_sub").is_dir());
                assert_eq!(
                    std::fs::read(dir.join("folder").join("doc.txt")).unwrap(),
                    b"data"
                );
            }
            other => panic!("非预期事件: {other:?}"),
        }
    }

    /// 锁定快照：远端 LockData 后本地剪贴板即使被覆盖，带 clipDataId 的读取仍能命中旧文件。
    #[test]
    fn locked_local_files_survive_clipboard_change() {
        let (mut b, mut rx) = backend();
        let dir = std::env::temp_dir().join(format!("jsh-lock-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("one.txt");
        std::fs::write(&f1, b"FIRST").unwrap();
        b.set_local_files(vec![LocalFile {
            path: f1,
            name: "one.txt".into(),
            relative_path: None,
            is_dir: false,
            size: 5,
        }]);
        b.on_lock(LockDataId(77));
        // 本地剪贴板被文本覆盖，local_files 清空。
        b.set_local_text("other".into());

        b.on_file_contents_request(FileContentsRequest {
            stream_id: 1,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 0,
            requested_size: 16,
            data_id: Some(77),
        });
        match rx.try_recv().expect("应返回锁定快照内容") {
            ClipboardMessage::SendFileContentsResponse(resp) => {
                assert_eq!(resp.data(), b"FIRST");
            }
            other => panic!("非预期信号: {other:?}"),
        }
        b.on_unlock(LockDataId(77));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 远端文件接收关闭时：发出用户可见提示，但仍继续请求同一剪贴板里的
    /// CF_UNICODETEXT 文本格式（旧实现直接 return 会丢掉文本）。
    #[test]
    fn remote_files_disabled_notifies_and_still_requests_text() {
        for formats in [
            vec![
                ClipboardFormat::new(ClipboardFormatId::CF_HDROP),
                ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            ],
            vec![
                ClipboardFormat::new(ClipboardFormatId::new(0xC0FE))
                    .with_name(ClipboardFormatName::FILE_LIST),
                ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            ],
        ] {
            let (tx, rx) = mpsc::channel();
            let (etx, mut erx) = tmpsc::channel(8);
            let mut b = JshClipboardBackend::new(
                tx,
                etx,
                RdpClipboardOptions {
                    allow_remote_files: false,
                    ..RdpClipboardOptions::default()
                },
            );
            b.on_remote_copy(&formats);
            // 不应为文件格式发 Lock 或文件粘贴请求；应继续请求文本。
            match rx.try_recv().expect("应继续请求文本格式") {
                ClipboardSignal::Message(ClipboardMessage::SendInitiatePaste(id)) => {
                    assert_eq!(id, ClipboardFormatId::CF_UNICODETEXT)
                }
                other => panic!("非预期信号: {other:?}"),
            }
            assert!(rx.try_recv().is_err(), "禁用文件时不应发出其他剪贴板信号");
            match erx.try_recv().expect("应发出用户可见提示事件") {
                RdpEvent::Info(msg) => {
                    assert!(
                        msg.contains(PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES),
                        "{msg}"
                    );
                    assert!(msg.contains("JSH_RDP_ALLOW_REMOTE_CLIPBOARD_FILES=1"), "{msg}");
                }
                other => panic!("非预期事件: {other:?}"),
            }
        }
    }

    /// 禁用时即使服务端绕过格式列表直接推送文件清单，也不落盘且仍有用户提示。
    #[test]
    fn remote_file_list_is_rejected_when_disabled() {
        let (tx, rx) = mpsc::channel();
        let (etx, mut erx) = tmpsc::channel(8);
        let mut b = JshClipboardBackend::new(
            tx,
            etx,
            RdpClipboardOptions {
                allow_remote_files: false,
                ..RdpClipboardOptions::default()
            },
        );
        b.on_remote_file_list(&[FileDescriptor::new("evil.txt")], Some(1));
        assert!(b.remote.is_none(), "禁用时不得启动远端文件接收");
        match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {}
            Ok(other) => panic!("不应发出文件请求信号: {other:?}"),
            Err(e) => panic!("信号通道异常: {e}"),
        }
        match erx.try_recv().expect("应发出用户可见提示事件") {
            RdpEvent::Info(msg) => assert!(
                msg.contains(PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES),
                "{msg}"
            ),
            other => panic!("非预期事件: {other:?}"),
        }
    }
}
