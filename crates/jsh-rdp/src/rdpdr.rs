//! RDPDR 驱动器重定向：把本机一个**专用目录**映射为 RDP 会话内的共享盘
//! （共享名 `J`，远端通过 `\\tsclient\J` 访问）。
//!
//! 安全模型（与设置项、文档一致）：
//! - **默认关闭**，启用前 UI 必须确认风险；**默认只读**，切到读写需再次确认。
//! - 只暴露配置的根目录：根路径必须绝对、规范化、不含 `..`，且不能是盘符根、
//!   用户主目录（或其上级）、应用数据目录（或其上级），也不是超大目录。
//! - 远端传入的路径由后端逐段校验：拒绝 `..`、根路径/UNC/设备路径、DOS 设备名；
//!   每一级目录都以父目录句柄 + `OBJ_DONT_REPARSE` 打开，不跟随符号链接/junction。
//! - 只读模式由原生后端在 create/写/删/改属性/改安全描述符等入口拒绝，返回
//!   `STATUS_MEDIA_WRITE_PROTECTED`。
//! - 映射属于单个 RDP 连接（RDPDR 静态通道随会话建立、随断开销毁），其它用户的
//!   会话看不到该共享；但**同一远端会话内的任何进程**都能访问它。
//!
//! IRP 错误码会被映射成可读提示，经 [`RdpEvent::Info`] 上送 UI，不静默。

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use jsh_core::{DomainError, Result};
use tokio::sync::mpsc;

use crate::client::RdpEvent;

/// 远端共享名（`\\tsclient\J`，Windows 通常同时映射为 J: 盘）。
///
/// 必须是单个盘符字母：RDPDR 的 PreferredDosName 只有 8 字节（7 字符 + NUL），
/// 实测 Win7 的终端服务重定向器只接受盘符形态，长名称（如 JokerShare）会被
/// 截断且不会创建可用挂载点。J 取 JokerShell 的首字母。
pub const SHARE_DISPLAY_NAME: &str = "J";

/// RDPDR 文件系统设备 ID：27 起是“非盘符”命名驱动器的保留区间
/// （1..=26 固定对应 A:..Z:，见 ironrdp-rdpdr-native 的 `FIRST_NAMED_DRIVE_DEVICE_ID`）。
pub const SHARE_DEVICE_ID: u32 = 27;

/// 默认共享子目录名：`<应用数据目录>/rdp-share`。
pub const DEFAULT_SHARE_DIR_NAME: &str = "rdp-share";

/// 专用目录的条目上限：超过则拒绝映射，避免把“任意大目录”暴露给远端。
/// 只做有界扫描（深度上限 8，不跟随链接），不会遍历整块磁盘。
const MAX_SHARE_ENTRIES: usize = 10_000;
const MAX_SCAN_DEPTH: usize = 8;

/// 设置里的 RDP 共享目录配置（持久化在「界面 → 图形」区）。
///
/// 默认关闭 + 只读：只有用户显式启用并确认风险后才映射；读写模式必须再次确认。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdpShareConfig {
    pub enabled: bool,
    /// 空串 = 默认 `<应用数据目录>/rdp-share`；相对路径按程序所在目录解析。
    pub directory: String,
    pub read_only: bool,
}

impl Default for RdpShareConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            directory: String::new(),
            read_only: true,
        }
    }
}

/// 通过校验、可直接交给 RDPDR 后端的共享定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedShare {
    pub root: PathBuf,
    pub display_name: String,
    pub read_only: bool,
}

impl RdpShareConfig {
    /// 解析并校验共享目录；未启用时返回 `Ok(None)`。
    ///
    /// `data_dir` 是应用数据目录（exe 同级 `data/`），默认共享目录在其下。
    pub fn resolve(&self, data_dir: &Path) -> Result<Option<ResolvedShare>> {
        if !self.enabled {
            return Ok(None);
        }
        let root = resolve_share_root(data_dir, &self.directory)?;
        Ok(Some(ResolvedShare {
            root,
            display_name: SHARE_DISPLAY_NAME.to_string(),
            read_only: self.read_only,
        }))
    }
}

/// 解析、创建并校验共享根目录。
pub fn resolve_share_root(data_dir: &Path, configured: &str) -> Result<PathBuf> {
    let data_dir = canonicalize_dir(data_dir)?;
    let candidate = candidate_path(&data_dir, configured);
    reject_unsafe_path(&candidate)?;

    std::fs::create_dir_all(&candidate).map_err(|e| {
        DomainError::storage(format!(
            "创建 RDP 共享目录失败 {}: {e}",
            candidate.display()
        ))
    })?;
    let canonical = canonicalize_dir(&candidate)?;
    let lexical = strip_verbatim(&std::path::absolute(&candidate).map_err(|e| {
        DomainError::user(format!(
            "RDP 共享目录路径无法绝对化 {}: {e}",
            candidate.display()
        ))
    })?)
    .ok_or_else(|| DomainError::user("RDP 共享目录不支持 UNC/设备路径"))?;

    // canonicalize 会解析链接：与词法绝对路径不一致说明根或其上级是符号链接/junction。
    if !same_path(&canonical, &lexical) {
        return Err(DomainError::user(format!(
            "RDP 共享目录 {} 或它的上级是符号链接/junction，已拒绝；请选择真实目录",
            lexical.display()
        )));
    }

    validate_share_root(&canonical, &data_dir, home_dir().as_deref())?;
    ensure_small_directory(&canonical)?;
    Ok(canonical)
}

/// 共享根的安全边界校验（独立成函数便于用假 home 做单测）。
///
/// `root` / `data_dir` / `home` 都应已是规范化的绝对路径。
fn validate_share_root(root: &Path, data_dir: &Path, home: Option<&Path>) -> Result<()> {
    if is_volume_root(root) {
        return Err(DomainError::user(
            "RDP 共享目录不能是盘符根目录（例如 C:\\）；请选择专用子目录",
        ));
    }
    if contains_path(root, data_dir) {
        return Err(DomainError::user(
            "RDP 共享目录不能是应用数据目录或其上级（会暴露凭证库、数据库与日志）",
        ));
    }
    if home.is_some_and(|home| contains_path(root, home)) {
        return Err(DomainError::user(
            "RDP 共享目录不能是用户主目录或其上级；请选择专用子目录（默认 data/rdp-share）",
        ));
    }
    Ok(())
}

/// 有界统计目录条目，超过上限即拒绝（“专用目录”而不是任意大目录）。
fn ensure_small_directory(root: &Path) -> Result<()> {
    ensure_small_directory_with_limit(root, MAX_SHARE_ENTRIES)
}

fn ensure_small_directory_with_limit(root: &Path, limit: usize) -> Result<()> {
    let count = count_entries(root, limit);
    if count > limit {
        return Err(DomainError::user(format!(
            "RDP 共享目录条目超过 {limit} 个，拒绝映射；请使用专用的小目录"
        )));
    }
    Ok(())
}

/// 有界遍历（深度、条目数都受限，不跟随链接），返回实际看到的条目数。
fn count_entries(root: &Path, limit: usize) -> usize {
    let mut count = 0usize;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            count += 1;
            if count > limit {
                return count;
            }
            if depth >= MAX_SCAN_DEPTH {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // 不跟随链接：链接本身只计一项。
            if file_type.is_dir() && !file_type.is_symlink() {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    count
}

/// 配置路径 → 绝对候选路径（不访问文件系统）。
fn candidate_path(data_dir: &Path, configured: &str) -> PathBuf {
    let raw = configured.trim();
    if raw.is_empty() {
        return data_dir.join(DEFAULT_SHARE_DIR_NAME);
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        // 相对路径按程序目录（data_dir 的父目录）解析：
        // 默认值语义就是 exe 同级 `data/rdp-share`。
        data_dir.parent().unwrap_or(data_dir).join(path)
    }
}

/// 词法校验：必须是绝对路径；拒绝 `..`、UNC/设备/verbatim 前缀。
fn reject_unsafe_path(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Err(DomainError::user(format!(
            "RDP 共享目录必须是绝对路径或相对程序目录的路径: {}",
            path.display()
        )));
    }
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(DomainError::user("RDP 共享目录路径不能包含 `..`"));
            }
            Component::Prefix(prefix) if !matches!(prefix.kind(), std::path::Prefix::Disk(_)) => {
                return Err(DomainError::user(
                    "RDP 共享目录只支持本机盘符路径（不支持 UNC/设备/verbatim 路径）",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// 是否为盘符/卷根（`C:\` 或 `/`）。
fn is_volume_root(path: &Path) -> bool {
    #[cfg(windows)]
    {
        matches!(path.components().next(), Some(Component::Prefix(_)))
            && path.components().count() <= 2
    }
    #[cfg(not(windows))]
    {
        path.parent().is_none()
    }
}

/// `ancestor` 是否等于 `descendant` 或是它的上级目录。
fn contains_path(ancestor: &Path, descendant: &Path) -> bool {
    let ancestor = path_key(ancestor);
    let descendant = path_key(descendant);
    descendant == ancestor
        || descendant.starts_with(&format!("{ancestor}{}", std::path::MAIN_SEPARATOR))
}

/// 路径比较键：Windows 不区分大小写且统一分隔符。
fn path_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        text.replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    }
    #[cfg(not(windows))]
    {
        text.trim_end_matches('/').to_string()
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

/// 去掉 Windows canonicalize 产生的 `\\?\` verbatim 前缀；UNC 返回 None。
fn strip_verbatim(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if text.starts_with(r"\\?\UNC\") {
            return None;
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return Some(PathBuf::from(rest));
        }
        Some(path.to_path_buf())
    }
    #[cfg(not(windows))]
    {
        Some(path.to_path_buf())
    }
}

fn canonicalize_dir(path: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| DomainError::storage(format!("解析目录失败 {}: {e}", path.display())))?;
    strip_verbatim(&canonical)
        .ok_or_else(|| DomainError::user(format!("不支持 UNC/设备路径: {}", path.display())))
}

fn home_dir() -> Option<PathBuf> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(key)
        .map(PathBuf::from)
        .map(|p| canonicalize_dir(&p).unwrap_or(p))
}

// ─── 运行期统计 ────────────────────────────────────────────────────────

/// 单个 RDP 共享会话的运行期计数（后端写、会话主循环读）。
#[derive(Debug, Default)]
pub struct ShareStats {
    /// 服务器已发起 RDPDR 初始化（后端 `restore_drive` 被调用）。
    announced: AtomicBool,
    /// 服务器接受了设备公告。
    accepted: AtomicBool,
    /// 服务器拒绝了设备公告。
    rejected: AtomicBool,
    /// 处理的文件系统 IRP 数。
    irps: AtomicU64,
    /// 出错的 IRP 完成数。
    errors: AtomicU64,
    /// 因只读被拒绝的写/删/改操作数。
    read_only_denied: AtomicU64,
}

/// [`ShareStats`] 的只读快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShareSnapshot {
    pub announced: bool,
    pub accepted: bool,
    pub rejected: bool,
    pub irps: u64,
    pub errors: u64,
    pub read_only_denied: u64,
}

impl ShareStats {
    pub fn snapshot(&self) -> ShareSnapshot {
        ShareSnapshot {
            announced: self.announced.load(Ordering::Relaxed),
            accepted: self.accepted.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            irps: self.irps.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            read_only_denied: self.read_only_denied.load(Ordering::Relaxed),
        }
    }
}

/// 是否值得提示给用户：正常探测（文件不存在等）不打扰，
/// 权限/只读/磁盘/共享冲突/非法路径类必须提示。
pub fn is_noteworthy_ntstatus(status: ironrdp_rdpdr::pdu::efs::NtStatus) -> bool {
    use ironrdp_rdpdr::pdu::efs::NtStatus;
    status == NtStatus::MEDIA_WRITE_PROTECTED
        || status == NtStatus::ACCESS_DENIED
        || status == NtStatus::PRIVILEGE_NOT_HELD
        || status == NtStatus::DISK_FULL
        || status == NtStatus::SHARING_VIOLATION
        || status == NtStatus::NOT_SUPPORTED
        // 非法路径通常意味着远端尝试穿越/伪装的设备名，值得留痕。
        || status == NtStatus::OBJECT_NAME_INVALID
}

/// NTSTATUS → 可读中文提示（IRP 错误映射）。
pub fn describe_ntstatus(status: ironrdp_rdpdr::pdu::efs::NtStatus) -> &'static str {
    use ironrdp_rdpdr::pdu::efs::NtStatus;
    if status == NtStatus::SUCCESS {
        "成功"
    } else if status == NtStatus::ACCESS_DENIED {
        "访问被拒绝（本机权限不足或共享为只读）"
    } else if status == NtStatus::MEDIA_WRITE_PROTECTED {
        "共享目录为只读，远端修改被拒绝"
    } else if status == NtStatus::OBJECT_NAME_COLLISION {
        "同名文件已存在"
    } else if status == NtStatus::OBJECT_PATH_NOT_FOUND || status == NtStatus::NO_SUCH_FILE {
        "文件或目录不存在"
    } else if status == NtStatus::INVALID_HANDLE {
        "无效的文件句柄"
    } else if status == NtStatus::NOT_SUPPORTED {
        "该操作不被共享后端支持"
    } else if status == NtStatus::DISK_FULL {
        "磁盘空间不足"
    } else if status == NtStatus::SHARING_VIOLATION {
        "文件被其它程序占用"
    } else if status == NtStatus::DIRECTORY_NOT_EMPTY {
        "目录非空"
    } else if status == NtStatus::PRIVILEGE_NOT_HELD {
        "缺少所需权限"
    } else {
        "文件系统错误"
    }
}

/// 从 RDPDR 完成 PDU 中取出 `DeviceIoResponse.io_status`。
///
/// 所有完成类 PDU 都以 `[SharedHeader 4B][DeviceIoResponse 12B]` 开头，
/// 因此无需知道具体是哪种响应即可读取状态码。
pub fn completion_status(
    message: &ironrdp_svc::SvcMessage,
) -> Option<ironrdp_rdpdr::pdu::efs::NtStatus> {
    use ironrdp_core::ReadCursor;
    use ironrdp_rdpdr::pdu::efs::DeviceIoResponse;
    use ironrdp_rdpdr::pdu::SharedHeader;

    let bytes = message.encode_unframed_pdu().ok()?;
    let mut cursor = ReadCursor::new(&bytes);
    let _header = SharedHeader::decode(&mut cursor).ok()?;
    let response = DeviceIoResponse::decode(&mut cursor).ok()?;
    Some(response.io_status)
}

// ─── RDPDR 后端包装（Windows / macOS / Linux 共用）────────────────────

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod native {
    use super::{
        completion_status, describe_ntstatus, mpsc, Arc, DomainError, Ordering, PathBuf, RdpEvent,
        Result, ShareStats, SHARE_DEVICE_ID, SHARE_DISPLAY_NAME,
    };
    use ironrdp_core::impl_as_any;
    use ironrdp_pdu::PduResult;
    use ironrdp_rdpdr::backend::{RdpdrBackend, RdpdrBackendFactory};
    use ironrdp_rdpdr::pdu::efs::{
        AnyIoCtlCode, ClientDriveSetInformationResponse, CreateDisposition, CreateOptions,
        DecodedDeviceControlRequest, DesiredAccess, DeviceCreateResponse, DeviceIoResponse,
        DeviceWriteResponse, Information, NtStatus, PrinterIoRequest, ServerDeviceAnnounceResponse,
        ServerDriveIoRequest,
    };
    use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
    use ironrdp_rdpdr::pdu::esp::PortIoRequest;
    use ironrdp_rdpdr::pdu::RdpdrPdu;
    use ironrdp_rdpdr::Rdpdr;
    use ironrdp_svc::SvcMessage;
    use std::time::{Duration, Instant};
    use tracing::{info, warn};

    #[cfg(windows)]
    use ironrdp_rdpdr_native::{RedirectedDrive, WindowsRdpdrBackendFactory};

    /// 带诊断与错误提示的 RDPDR 后端包装。
    ///
    /// 文件系统隔离与路径校验由 rdpdr-native 的原生后端完成（Windows 为 Win32
    /// 句柄 + `OBJ_DONT_REPARSE`，macOS/Linux 为 `openat` + 不跟随链接）。只读：
    /// - Windows 原生后端自己拒绝写/删/改；
    /// - nix 后端不强制只读，由本包装层在 IRP 层拒绝（`enforce_read_only`）。
    ///
    /// 这里同时负责设备公告状态、IRP 计数和把 NTSTATUS 映射成可读消息。
    #[derive(Debug)]
    pub struct ShareBackend {
        /// 原生后端（由工厂返回的 trait 对象）。
        inner: Box<dyn RdpdrBackend>,
        /// 共享根目录：用于只读闸门判断 FILE_OPEN_IF 目标是否已存在。
        root: PathBuf,
        stats: Arc<ShareStats>,
        events: mpsc::Sender<RdpEvent>,
        read_only: bool,
        /// 是否由本包装层强制只读（nix 后端为 true；Windows 交给原生后端）。
        enforce_read_only: bool,
        last_error_notice: Option<Instant>,
        suppressed_errors: u32,
    }

    impl_as_any!(ShareBackend);

    impl ShareBackend {
        /// 构造包装层：注入原生后端、统计句柄与只读策略。
        pub(super) fn new(
            inner: Box<dyn RdpdrBackend>,
            root: PathBuf,
            stats: Arc<ShareStats>,
            events: mpsc::Sender<RdpEvent>,
            read_only: bool,
            enforce_read_only: bool,
        ) -> Self {
            Self {
                inner,
                root,
                stats,
                events,
                read_only,
                enforce_read_only,
                last_error_notice: None,
                suppressed_errors: 0,
            }
        }

        /// 远端路径在共享根内是否已存在（不跟随符号链接；非法/穿越路径按不存在处理）。
        fn share_path_exists(&self, remote_path: &str) -> bool {
            let Some(relative) = sanitize_remote_relative_path(remote_path) else {
                return false;
            };
            let candidate = if relative.as_os_str().is_empty() {
                self.root.clone()
            } else {
                self.root.join(relative)
            };
            std::fs::symlink_metadata(candidate).is_ok()
        }

        fn note_completions(&mut self, messages: &[SvcMessage]) {
            for message in messages {
                if let Some(status) = completion_status(message) {
                    self.note_status(status);
                }
            }
        }

        /// 统计并（节流地）提示一个非成功状态。
        fn note_status(&mut self, status: NtStatus) {
            if status == NtStatus::SUCCESS {
                return;
            }
            self.stats.errors.fetch_add(1, Ordering::Relaxed);
            if status == NtStatus::MEDIA_WRITE_PROTECTED {
                self.stats.read_only_denied.fetch_add(1, Ordering::Relaxed);
            }
            // 正常探测（文件不存在等）不打扰用户；权限/只读类必须提示。
            if !super::is_noteworthy_ntstatus(status) {
                return;
            }
            // 同一窗口内只提示一次，避免资源管理器重试刷屏。
            let now = Instant::now();
            if self
                .last_error_notice
                .is_some_and(|last| now.duration_since(last) < Duration::from_secs(15))
            {
                self.suppressed_errors = self.suppressed_errors.saturating_add(1);
                return;
            }
            self.last_error_notice = Some(now);
            let mode = if self.read_only { "只读" } else { "读写" };
            let hint = describe_ntstatus(status);
            let suppressed = std::mem::take(&mut self.suppressed_errors);
            let suffix = if suppressed > 0 {
                format!("（另有 {suppressed} 条同类错误已合并）")
            } else {
                String::new()
            };
            let _ = self.events.try_send(RdpEvent::Info(format!(
                "RDP 共享目录（{mode}）操作失败：{status:?} - {hint}{suffix}"
            )));
        }
    }

    /// 把远端 RDPDR 路径安全拆成相对共享根的分量；`..`、盘符/ADS冒号、
    /// 控制字符与 Windows 设备名一律拒绝（返回 None）。
    pub(super) fn sanitize_remote_relative_path(remote_path: &str) -> Option<PathBuf> {
        let trimmed = remote_path.trim();
        if trimmed.starts_with("\\\\") || trimmed.starts_with("//") {
            return None; // UNC / 设备路径
        }
        let mut out = PathBuf::new();
        for part in trimmed.trim_matches(['\\', '/']).split(['\\', '/']) {
            if part.is_empty() || part == "." {
                continue;
            }
            if part == ".."
                || part.contains(':')
                || part.chars().any(|c| c.is_control())
                || (cfg!(windows) && ironrdp_cliprdr::is_windows_device_name(part))
            {
                return None;
            }
            out.push(part);
        }
        Some(out)
    }

    /// 只读模式禁止的访问位（写/追加/删除/改属性/改 ACL/隐式全权）。
    const READ_ONLY_FORBIDDEN_ACCESS: DesiredAccess = DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
        .union(DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY)
        .union(DesiredAccess::FILE_WRITE_EA)
        .union(DesiredAccess::FILE_WRITE_ATTRIBUTES)
        .union(DesiredAccess::DELETE)
        .union(DesiredAccess::WRITE_DAC)
        .union(DesiredAccess::WRITE_OWNER)
        .union(DesiredAccess::ACCESS_SYSTEM_SECURITY)
        .union(DesiredAccess::MAXIMUM_ALLOWED)
        .union(DesiredAccess::GENERIC_ALL)
        .union(DesiredAccess::GENERIC_WRITE);

    /// 只读模式下应拒绝的 IRP 分类（纯逻辑，任何平台都能单测）。
    ///
    /// 与 `ironrdp-rdpdr-native` 的 Windows 只读策略保持一致：
    /// - create 带变更访问（写/追加/写 EA/写属性/删除/改 ACL/改 owner/
    ///   `MAXIMUM_ALLOWED`/`GENERIC_ALL`/`GENERIC_WRITE`）、会创建或截断的
    ///   disposition、或 delete-on-close；
    /// - `FILE_OPEN_IF`（OPEN_ALWAYS）用于正常只读打开：目标已存在且未请求
    ///   写/删除访问时允许（资源管理器打开已有文件/目录即此形态），
    ///   只有目标不存在（会创建）时才拒绝；
    /// - write；
    /// - set information（改名、删除、截断、改属性/时间）。
    ///
    /// 此变体假设目标不存在；生产包装层使用 [`read_only_denial_with`] 传入真实存在性。
    #[allow(dead_code)]
    pub fn read_only_denial(req: &ServerDriveIoRequest) -> Option<NtStatus> {
        read_only_denial_with(req, |_| false)
    }

    /// 带存在性判断的只读拒绝分类（`path_exists` 接收远端路径）。
    pub fn read_only_denial_with<F>(
        req: &ServerDriveIoRequest,
        mut path_exists: F,
    ) -> Option<NtStatus>
    where
        F: FnMut(&str) -> bool,
    {
        match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(create) => {
                let is_root = create.path.trim_matches(['\\', '/']).is_empty();
                let creates_or_truncates = match create.create_disposition {
                    CreateDisposition::FILE_SUPERSEDE
                    | CreateDisposition::FILE_CREATE
                    | CreateDisposition::FILE_OVERWRITE
                    | CreateDisposition::FILE_OVERWRITE_IF => true,
                    CreateDisposition::FILE_OPEN_IF => {
                        !is_root && !path_exists(&create.path)
                    }
                    _ => false,
                };
                let delete_on_close = create
                    .create_options
                    .contains(CreateOptions::FILE_DELETE_ON_CLOSE);
                (create.desired_access.intersects(READ_ONLY_FORBIDDEN_ACCESS)
                    || creates_or_truncates
                    || delete_on_close)
                    .then_some(NtStatus::MEDIA_WRITE_PROTECTED)
            }
            ServerDriveIoRequest::DeviceWriteRequest(_)
            | ServerDriveIoRequest::ServerDriveSetInformationRequest(_) => {
                Some(NtStatus::MEDIA_WRITE_PROTECTED)
            }
            _ => None,
        }
    }

    /// 为被只读拒绝的 IRP 构造协议要求的失败响应；类型不匹配时返回 `None`。
    fn read_only_response(
        req: &ServerDriveIoRequest,
        status: NtStatus,
    ) -> PduResult<Option<SvcMessage>> {
        let message = match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(create) => {
                SvcMessage::from(RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                    device_io_reply: DeviceIoResponse::new(
                        create.device_io_request.clone(),
                        status,
                    ),
                    file_id: 0,
                    information: Information::empty(),
                }))
            }
            ServerDriveIoRequest::DeviceWriteRequest(write) => {
                SvcMessage::from(RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(write.device_io_request.clone(), status),
                    length: 0,
                }))
            }
            ServerDriveIoRequest::ServerDriveSetInformationRequest(set) => {
                let response = ClientDriveSetInformationResponse::new(set, status)
                    .map_err(|error| ironrdp_pdu::encode_err!(error))?;
                SvcMessage::from(RdpdrPdu::ClientDriveSetInformationResponse(response))
            }
            _ => return Ok(None),
        };
        Ok(Some(message))
    }

    impl RdpdrBackend for ShareBackend {
        fn supports_drive_security(&self) -> bool {
            self.inner.supports_drive_security()
        }

        fn reset(&mut self) -> PduResult<()> {
            self.inner.reset()
        }

        fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
            self.stats.announced.store(true, Ordering::Relaxed);
            info!("RDPDR 服务器已发起初始化，恢复共享驱动器 device_id={device_id}");
            self.inner.restore_drive(device_id)
        }

        fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
            self.inner.add_drive(device_id)
        }

        fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
            self.inner.remove_drive(device_id)
        }

        fn handle_server_device_announce_response(
            &mut self,
            pdu: ServerDeviceAnnounceResponse,
        ) -> PduResult<()> {
            let (device_id, status) = (pdu.device_id, pdu.result_code);
            if status == NtStatus::SUCCESS {
                self.stats.accepted.store(true, Ordering::Relaxed);
                info!("远端已接受共享驱动器公告: {SHARE_DISPLAY_NAME} (device_id={device_id})");
                let _ = self.events.try_send(RdpEvent::Info(format!(
                    "RDP 共享目录已映射为远端共享 {SHARE_DISPLAY_NAME}（\\\\tsclient\\{SHARE_DISPLAY_NAME}，通常同时分配一个盘符）"
                )));
            } else {
                self.stats.rejected.store(true, Ordering::Relaxed);
                warn!("远端拒绝共享驱动器公告: {status:?}");
                let _ = self.events.try_send(RdpEvent::Info(format!(
                    "远端拒绝了 RDP 共享驱动器 {SHARE_DISPLAY_NAME}（{status:?}）；该目录在本会话不可用"
                )));
            }
            self.inner.handle_server_device_announce_response(pdu)
        }

        fn handle_scard_call(
            &mut self,
            req: ironrdp_rdpdr::pdu::efs::DeviceControlRequest<ScardIoCtlCode>,
            call: ScardCall,
        ) -> PduResult<Vec<SvcMessage>> {
            self.inner.handle_scard_call(req, call)
        }

        fn handle_drive_io_request(
            &mut self,
            mut req: ServerDriveIoRequest,
        ) -> PduResult<Vec<SvcMessage>> {
            self.stats.irps.fetch_add(1, Ordering::Relaxed);
            // nix 后端不强制只读：先在这里拒绝会修改共享目录的 IRP。
            let denial = if self.enforce_read_only {
                read_only_denial_with(&req, |path| self.share_path_exists(path))
            } else {
                None
            };
            if let Some(status) = denial {
                self.note_status(status);
                return Ok(read_only_response(&req, status)?.into_iter().collect());
            }
            // Windows 原生后端同样把非根 FILE_OPEN_IF 当作变更操作拒绝；若目标已存在
            // 且没有写/删除访问/delete-on-close，则改写为 FILE_OPEN 以支持正常只读
            // 打开（同时保留原生后端对 set security/device control 等的只读保护）。
            #[cfg(windows)]
            if self.read_only && !self.enforce_read_only {
                if let ServerDriveIoRequest::ServerCreateDriveRequest(create) = &mut req {
                    let is_root = create.path.trim_matches(['\\', '/']).is_empty();
                    if create.create_disposition == CreateDisposition::FILE_OPEN_IF
                        && !is_root
                        && !create
                            .desired_access
                            .intersects(READ_ONLY_FORBIDDEN_ACCESS)
                        && !create
                            .create_options
                            .contains(CreateOptions::FILE_DELETE_ON_CLOSE)
                        && self.share_path_exists(&create.path)
                    {
                        create.create_disposition = CreateDisposition::FILE_OPEN;
                    }
                }
            }
            let messages = self.inner.handle_drive_io_request(req)?;
            self.note_completions(&messages);
            Ok(messages)
        }

        fn handle_drive_device_control(
            &mut self,
            req: DecodedDeviceControlRequest<AnyIoCtlCode>,
        ) -> PduResult<Vec<SvcMessage>> {
            self.stats.irps.fetch_add(1, Ordering::Relaxed);
            let messages = self.inner.handle_drive_device_control(req)?;
            self.note_completions(&messages);
            Ok(messages)
        }

        fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
            let messages = self.inner.poll_deferred_messages()?;
            self.note_completions(&messages);
            Ok(messages)
        }

        fn handle_user_logged_on(&mut self, rdpdr: &mut Rdpdr) -> PduResult<Vec<SvcMessage>> {
            self.inner.handle_user_logged_on(rdpdr)
        }

        // 本客户端只重定向驱动器；打印机/端口没有对应设备，保留默认拒绝实现即可。
        fn handle_printer_io_request(
            &mut self,
            req: PrinterIoRequest,
        ) -> PduResult<Vec<SvcMessage>> {
            self.inner.handle_printer_io_request(req)
        }

        fn handle_port_io_request(&mut self, req: PortIoRequest) -> PduResult<Vec<SvcMessage>> {
            self.inner.handle_port_io_request(req)
        }
    }

    /// 把平台后端接入 RDPDR 客户端，并返回运行期统计句柄。
    fn finish(
        inner: Box<dyn RdpdrBackend>,
        drives: Vec<ironrdp_rdpdr::RdpdrDrive>,
        share: &super::ResolvedShare,
        computer_name: &str,
        events: mpsc::Sender<RdpEvent>,
        enforce_read_only: bool,
    ) -> (Rdpdr, Arc<ShareStats>) {
        let stats = Arc::new(ShareStats::default());
        let backend = ShareBackend::new(
            inner,
            share.root.clone(),
            Arc::clone(&stats),
            events,
            share.read_only,
            enforce_read_only,
        );
        let initial_drives: Vec<(u32, String)> = drives
            .into_iter()
            .map(ironrdp_rdpdr::RdpdrDrive::into_parts)
            .collect();
        let client = Rdpdr::new(Box::new(backend), computer_name.to_string())
            .with_drives(Some(initial_drives));
        info!(
            "RDP 共享目录已启用: {} → {} ({}，每会话隔离)",
            share.root.display(),
            share.display_name,
            if share.read_only { "只读" } else { "读写" }
        );
        (client, stats)
    }

    /// 构建接入会话的 RDPDR 客户端与统计句柄（Windows 原生后端）。
    #[cfg(windows)]
    pub fn build_rdpdr_client(
        share: &super::ResolvedShare,
        computer_name: &str,
        events: mpsc::Sender<RdpEvent>,
    ) -> Result<(Rdpdr, Arc<ShareStats>)> {
        let drive = RedirectedDrive::new(
            SHARE_DEVICE_ID,
            share.display_name.clone(),
            &share.root,
            // 只读由原生后端强制执行：create 的变更访问/写入式 disposition、
            // 写、删除、改名、改属性、改安全描述符都会被拒绝。
            share.read_only,
        )
        .map_err(|e| DomainError::user(format!("RDP 共享目录无效: {e}")))?;
        let factory = WindowsRdpdrBackendFactory::new(drive);
        let product = factory
            .build_rdpdr_backend()
            .map_err(|e| DomainError::user(format!("RDP 驱动器重定向后端初始化失败: {e}")))?;
        let (inner, drives) = product.into_parts();
        // Windows 原生后端已强制只读，包装层不再重复拦截（避免误伤只读浏览）。
        Ok(finish(inner, drives, share, computer_name, events, false))
    }

    /// 构建接入会话的 RDPDR 客户端与统计句柄（macOS/Linux 的 nix 后端）。
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn build_rdpdr_client(
        share: &super::ResolvedShare,
        computer_name: &str,
        events: mpsc::Sender<RdpEvent>,
    ) -> Result<(Rdpdr, Arc<ShareStats>)> {
        let root = share
            .root
            .to_str()
            .ok_or_else(|| DomainError::user("RDP 共享目录路径不是有效 UTF-8"))?;
        let factory = ironrdp_rdpdr_native::backend::NixRdpdrBackendFactory::new(root.to_string())
            .with_drive(SHARE_DEVICE_ID, share.display_name.clone());
        let product = factory
            .build_rdpdr_backend()
            .map_err(|e| DomainError::user(format!("RDP 驱动器重定向后端初始化失败: {e}")))?;
        let (inner, drives) = product.into_parts();
        // nix 后端不强制只读：由包装层拒绝写/删/改名（缺省只读是产品承诺）。
        Ok(finish(
            inner,
            drives,
            share,
            computer_name,
            events,
            share.read_only,
        ))
    }
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub use native::{build_rdpdr_client, ShareBackend};

/// 其它平台没有 RDPDR 文件系统后端：明确报错，不静默降级。
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn build_rdpdr_client(
    _share: &ResolvedShare,
    _computer_name: &str,
    _events: mpsc::Sender<RdpEvent>,
) -> Result<(ironrdp_rdpdr::Rdpdr, Arc<ShareStats>)> {
    Err(DomainError::user(
        "RDP 共享目录目前只支持 Windows / macOS / Linux 客户端",
    ))
}

// ─── 单元测试 ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "jsh-rdp-share-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn disabled_config_resolves_to_none() {
        let data = temp_dir("disabled");
        let config = RdpShareConfig::default();
        assert_eq!(config.resolve(&data), Ok(None));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn default_directory_is_created_and_read_only_preserved() {
        let data = temp_dir("default");
        let config = RdpShareConfig {
            enabled: true,
            directory: String::new(),
            read_only: true,
        };
        let share = config
            .resolve(&data)
            .expect("默认目录应可用")
            .expect("已启用");
        assert_eq!(share.display_name, SHARE_DISPLAY_NAME);
        assert!(share.read_only);
        assert!(share.root.is_dir());
        assert!(share
            .root
            .file_name()
            .is_some_and(|n| n == DEFAULT_SHARE_DIR_NAME));
        // 幂等：再次解析仍指向同一目录。
        let again = config.resolve(&data).expect("再次解析").expect("已启用");
        assert_eq!(again.root, share.root);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn relative_directory_resolves_under_program_dir() {
        let base = temp_dir("relative");
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let root = resolve_share_root(&data, "data/custom-share").expect("相对路径");
        assert!(root.ends_with("custom-share"));
        assert!(root.starts_with(&base));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn traversal_and_unc_paths_are_rejected() {
        let data = temp_dir("traversal");
        for bad in [r"..\secret", r"data\..\..\secret", r"\\server\share"] {
            let err = resolve_share_root(&data, bad).expect_err("必须拒绝: {bad}");
            let text = err.to_string();
            assert!(
                text.contains("..") || text.contains("UNC") || text.contains("盘符"),
                "错误应说明原因: {text}"
            );
        }
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn volume_root_is_rejected() {
        let data = temp_dir("volroot");
        #[cfg(windows)]
        let root = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string()) + "\\";
        #[cfg(not(windows))]
        let root = "/".to_string();
        let err = resolve_share_root(&data, &root).expect_err("盘符根必须拒绝");
        assert!(err.to_string().contains("盘符根"), "{err}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn share_root_cannot_cover_data_dir_or_home() {
        let raw_base = temp_dir("boundary");
        let base = std::fs::canonicalize(&raw_base).unwrap();
        let data = base.join("data");
        let home = base.join("home").join("user");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(home.join("docs")).unwrap();
        let data = std::fs::canonicalize(&data).unwrap();
        let home = std::fs::canonicalize(&home).unwrap();

        // 应用数据目录本身、以及它的上级（程序目录）都必须拒绝。
        for root in [data.clone(), base.clone()] {
            let err = validate_share_root(&root, &data, Some(&home)).expect_err("必须拒绝");
            assert!(err.to_string().contains("应用数据目录"), "{err}");
        }
        // 主目录与其上级同样拒绝。
        for root in [home.clone(), base.join("home")] {
            let err = validate_share_root(&root, &data, Some(&home)).expect_err("必须拒绝");
            assert!(err.to_string().contains("用户主目录"), "{err}");
        }
        // 主目录下的专用子目录可以接受。
        validate_share_root(&home.join("docs"), &data, Some(&home)).expect("专用子目录应允许");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn oversized_directory_is_rejected() {
        let data = temp_dir("large");
        let share = data.join("rdp-share");
        std::fs::create_dir_all(&share).unwrap();
        // 只验证阈值逻辑的有界扫描（真实创建 10001 个文件太慢）：
        // 一个很小的上限下，两个条目就应判定“超限”。
        std::fs::write(share.join("a.txt"), b"a").unwrap();
        std::fs::write(share.join("b.txt"), b"b").unwrap();
        assert_eq!(count_entries(&share, 1), 2, "超过上限后立即停止");
        assert_eq!(count_entries(&share, 10), 2);
        // 真正走拒绝分支（用很小的上限代替上万文件）。
        let err = ensure_small_directory_with_limit(&share, 1).expect_err("超过上限必须拒绝");
        assert!(err.to_string().contains("超过 1 个"), "{err}");
        ensure_small_directory_with_limit(&share, 10).expect("未超限应通过");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_root_is_rejected() {
        let base = temp_dir("symlink");
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = resolve_share_root(&base.join("data"), &link.to_string_lossy())
            .expect_err("符号链接根必须拒绝");
        assert!(err.to_string().contains("符号链接"), "{err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ntstatus_maps_to_readable_hints() {
        use ironrdp_rdpdr::pdu::efs::NtStatus;
        assert_eq!(describe_ntstatus(NtStatus::SUCCESS), "成功");
        assert!(describe_ntstatus(NtStatus::ACCESS_DENIED).contains("访问被拒绝"));
        assert!(describe_ntstatus(NtStatus::MEDIA_WRITE_PROTECTED).contains("只读"));
        assert!(describe_ntstatus(NtStatus::OBJECT_NAME_COLLISION).contains("同名"));
        assert!(describe_ntstatus(NtStatus::INVALID_HANDLE).contains("句柄"));
        assert_eq!(
            describe_ntstatus(NtStatus::from(0xDEAD_BEEF)),
            "文件系统错误"
        );
    }

    #[test]
    fn only_actionable_ntstatus_is_surfaced() {
        use ironrdp_rdpdr::pdu::efs::NtStatus;
        // 只读/权限/磁盘/非法路径必须提示。
        for status in [
            NtStatus::MEDIA_WRITE_PROTECTED,
            NtStatus::ACCESS_DENIED,
            NtStatus::PRIVILEGE_NOT_HELD,
            NtStatus::DISK_FULL,
            NtStatus::SHARING_VIOLATION,
            NtStatus::NOT_SUPPORTED,
            NtStatus::OBJECT_NAME_INVALID,
        ] {
            assert!(is_noteworthy_ntstatus(status), "{status:?}");
        }
        // 正常探测（不存在/已到末尾/成功）不打扰用户。
        for status in [
            NtStatus::SUCCESS,
            NtStatus::NO_SUCH_FILE,
            NtStatus::OBJECT_PATH_NOT_FOUND,
            NtStatus::NO_MORE_FILES,
            NtStatus::END_OF_FILE,
        ] {
            assert!(!is_noteworthy_ntstatus(status), "{status:?}");
        }
    }

    #[test]
    fn completion_status_reads_device_io_response() {
        use ironrdp_rdpdr::pdu::efs::{DeviceCloseResponse, DeviceIoResponse, NtStatus};
        use ironrdp_rdpdr::pdu::RdpdrPdu;
        use ironrdp_svc::SvcMessage;
        let response = RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
            device_io_response: DeviceIoResponse {
                device_id: SHARE_DEVICE_ID,
                completion_id: 7,
                io_status: NtStatus::MEDIA_WRITE_PROTECTED,
            },
        });
        let message = SvcMessage::from(response);
        assert_eq!(
            completion_status(&message),
            Some(NtStatus::MEDIA_WRITE_PROTECTED)
        );
    }
}

/// 原生后端行为测试（仅 Windows）：只读拒绝、读写可用、目录枚举、错误码。
#[cfg(all(test, windows))]
mod backend_tests {
    use super::native::{read_only_denial, read_only_denial_with, sanitize_remote_relative_path};
    use super::*;
    use ironrdp_rdpdr::backend::{RdpdrBackend as _, RdpdrBackendFactory as _};
    use ironrdp_rdpdr::pdu::efs::{
        CreateDisposition, CreateOptions, DesiredAccess, DeviceCreateRequest, DeviceIoRequest,
        DeviceReadRequest, DeviceWriteRequest, FileAttributes, FileInformationClassLevel,
        MajorFunction, MinorFunction, NtStatus, ServerDriveIoRequest,
        ServerDriveQueryDirectoryRequest, SharedAccess,
    };
    use ironrdp_rdpdr_native::{RedirectedDrive, WindowsRdpdrBackendFactory};
    use ironrdp_svc::SvcMessage;

    fn temp_share(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "jsh-rdpdr-native-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn share_backend(
        root: &Path,
        read_only: bool,
    ) -> (ShareBackend, Arc<ShareStats>, mpsc::Receiver<RdpEvent>) {
        share_backend_with(root, read_only, false)
    }

    /// `enforce_read_only` 用于单独验证包装层的只读闸门（生产 Windows 走原生后端）。
    fn share_backend_with(
        root: &Path,
        read_only: bool,
        enforce_read_only: bool,
    ) -> (ShareBackend, Arc<ShareStats>, mpsc::Receiver<RdpEvent>) {
        let (tx, rx) = mpsc::channel(32);
        // enforce_read_only=true 时让原生后端保持可写，以单独验证包装层只读闸门。
        let drive = RedirectedDrive::new(
            SHARE_DEVICE_ID,
            SHARE_DISPLAY_NAME,
            root.to_path_buf(),
            read_only && !enforce_read_only,
        )
        .expect("测试目录应是合法的重定向根");
        let factory = WindowsRdpdrBackendFactory::new(drive);
        let product = factory.build_rdpdr_backend().expect("构建后端");
        let (inner, _drives) = product.into_parts();
        let stats = Arc::new(ShareStats::default());
        let mut backend = ShareBackend::new(
            inner,
            root.to_path_buf(),
            Arc::clone(&stats),
            tx,
            read_only,
            enforce_read_only,
        );
        backend.restore_drive(SHARE_DEVICE_ID).expect("激活驱动器");
        (backend, stats, rx)
    }

    fn io_request(file_id: u32, major: MajorFunction) -> DeviceIoRequest {
        DeviceIoRequest {
            device_id: SHARE_DEVICE_ID,
            file_id,
            completion_id: file_id,
            major_function: major,
            minor_function: MinorFunction::from(0),
        }
    }

    fn create_request(
        file_id: u32,
        path: &str,
        access: DesiredAccess,
        disposition: CreateDisposition,
        options: CreateOptions,
    ) -> ServerDriveIoRequest {
        ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
            device_io_request: io_request(file_id, MajorFunction::Create),
            desired_access: access,
            allocation_size: 0,
            file_attributes: FileAttributes::empty(),
            // 与资源管理器一致的全共享：否则会与后端持有的根目录句柄冲突。
            shared_access: SharedAccess::FILE_SHARE_READ
                | SharedAccess::FILE_SHARE_WRITE
                | SharedAccess::FILE_SHARE_DELETE,
            create_disposition: disposition,
            create_options: options,
            path: path.to_string(),
        })
    }

    fn close_request(file_id: u32) -> ServerDriveIoRequest {
        ServerDriveIoRequest::DeviceCloseRequest(ironrdp_rdpdr::pdu::efs::DeviceCloseRequest {
            device_io_request: io_request(file_id, MajorFunction::Close),
        })
    }

    fn status(messages: &[SvcMessage]) -> NtStatus {
        messages
            .first()
            .and_then(completion_status)
            .expect("后端响应应带 DeviceIoResponse")
    }

    /// 从 create 响应里取出服务器分配的文件 id（DeviceIoResponse 之后 4 字节）。
    fn created_file_id(messages: &[SvcMessage]) -> u32 {
        let bytes = messages[0].encode_unframed_pdu().unwrap();
        // SharedHeader(4) + DeviceIoResponse(12) + FileId(4)
        let raw: [u8; 4] = bytes[16..20].try_into().unwrap();
        u32::from_le_bytes(raw)
    }

    #[test]
    fn read_only_backend_rejects_write_and_delete() {
        let root = temp_share("ro");
        std::fs::write(root.join("existing.txt"), b"hello").unwrap();
        let (mut backend, stats, _rx) = share_backend(&root, true);

        // 以写访问打开已有文件 → 只读拒绝。
        let write_open = create_request(
            1,
            r"\existing.txt",
            DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        );
        let messages = backend.handle_drive_io_request(write_open).unwrap();
        assert_eq!(status(&messages), NtStatus::MEDIA_WRITE_PROTECTED);
        assert!(stats.snapshot().errors >= 1);
        assert!(stats.snapshot().read_only_denied >= 1);

        // 以删除访问打开 → 同样拒绝。
        let delete_open = create_request(
            2,
            r"\existing.txt",
            DesiredAccess::DELETE,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        );
        let messages = backend.handle_drive_io_request(delete_open).unwrap();
        assert_eq!(status(&messages), NtStatus::MEDIA_WRITE_PROTECTED);

        // 只读打开 + 读取仍然成功。
        let read_open = create_request(
            3,
            r"\existing.txt",
            DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        );
        let messages = backend.handle_drive_io_request(read_open).unwrap();
        assert_eq!(status(&messages), NtStatus::SUCCESS);
        let file_id = created_file_id(&messages);
        let read = ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
            device_io_request: io_request(file_id, MajorFunction::Read),
            length: 5,
            offset: 0,
        });
        let messages = backend.handle_drive_io_request(read).unwrap();
        assert_eq!(status(&messages), NtStatus::SUCCESS);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_write_backend_allows_create_write_and_enumeration() {
        let root = temp_share("rw");
        let (mut backend, _stats, _rx) = share_backend(&root, false);

        // 创建并写入。
        let create = create_request(
            1,
            r"\new.txt",
            DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE,
            CreateDisposition::FILE_OPEN_IF,
            CreateOptions::empty(),
        );
        let messages = backend.handle_drive_io_request(create).unwrap();
        assert_eq!(status(&messages), NtStatus::SUCCESS);
        let file_id = created_file_id(&messages);
        let write = ServerDriveIoRequest::DeviceWriteRequest(DeviceWriteRequest {
            device_io_request: io_request(file_id, MajorFunction::Write),
            offset: 0,
            write_data: b"written-by-remote".to_vec(),
        });
        let messages = backend.handle_drive_io_request(write).unwrap();
        assert_eq!(status(&messages), NtStatus::SUCCESS);
        // 远端句柄默认不共享，关闭后才能从本机读取验证。
        let messages = backend
            .handle_drive_io_request(close_request(file_id))
            .unwrap();
        assert_eq!(status(&messages), NtStatus::SUCCESS);
        assert_eq!(
            std::fs::read(root.join("new.txt")).unwrap(),
            b"written-by-remote"
        );

        // 目录枚举：以目录方式打开根，再发 query directory。
        let open_root = create_request(
            2,
            r"\",
            DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
            CreateDisposition::FILE_OPEN,
            CreateOptions::FILE_DIRECTORY_FILE,
        );
        let messages = backend.handle_drive_io_request(open_root).unwrap();
        assert_eq!(status(&messages), NtStatus::SUCCESS);
        let dir_id = created_file_id(&messages);
        // 目录枚举是逐条返回的（return_single_entry）：首条可能是 "."，
        // 必须按 initial_query=1 → 0 继续查询，直到找到目标或 NO_MORE_FILES。
        let needle: Vec<u8> = "new.txt"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut initial = 1u8;
        let mut found = false;
        for _ in 0..16 {
            let mut query_io = io_request(dir_id, MajorFunction::DirectoryControl);
            query_io.minor_function = MinorFunction::IRP_MN_QUERY_DIRECTORY;
            let query = ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(
                ServerDriveQueryDirectoryRequest {
                    device_io_request: query_io,
                    file_info_class_lvl: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
                    initial_query: initial,
                    path: if initial == 1 {
                        "*".to_string()
                    } else {
                        String::new()
                    },
                },
            );
            let messages = backend.handle_drive_io_request(query).unwrap();
            if status(&messages) != NtStatus::SUCCESS {
                break;
            }
            let bytes = messages[0].encode_unframed_pdu().unwrap();
            if bytes.windows(needle.len()).any(|w| w == needle) {
                found = true;
                break;
            }
            initial = 0;
        }
        assert!(found, "目录枚举响应应包含 new.txt");
        let _ = backend.handle_drive_io_request(close_request(dir_id));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_file_id_maps_to_invalid_handle() {
        let root = temp_share("badid");
        let (mut backend, stats, _rx) = share_backend(&root, false);
        let read = ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
            device_io_request: io_request(0xDEAD, MajorFunction::Read),
            length: 4,
            offset: 0,
        });
        let messages = backend.handle_drive_io_request(read).unwrap();
        assert_eq!(status(&messages), NtStatus::INVALID_HANDLE);
        assert!(stats.snapshot().errors >= 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn traversal_path_is_rejected_by_backend() {
        let root = temp_share("escape");
        std::fs::write(root.join("inside.txt"), b"x").unwrap();
        let outside = root.parent().unwrap().join("outside.txt");
        std::fs::write(&outside, b"secret").unwrap();
        let (mut backend, _stats, _rx) = share_backend(&root, false);
        let create = create_request(
            1,
            r"\..\outside.txt",
            DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        );
        let messages = backend.handle_drive_io_request(create).unwrap();
        assert_eq!(status(&messages), NtStatus::OBJECT_NAME_INVALID);
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_only_gate_classifies_irps() {
        // 写/追加/删除访问、截断式 disposition、delete-on-close 都拒绝。
        for (access, disposition, options) in [
            (
                DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE,
                CreateDisposition::FILE_OPEN,
                CreateOptions::empty(),
            ),
            (
                DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY,
                CreateDisposition::FILE_OPEN,
                CreateOptions::empty(),
            ),
            (
                DesiredAccess::DELETE,
                CreateDisposition::FILE_OPEN,
                CreateOptions::empty(),
            ),
            (
                DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
                CreateDisposition::FILE_OVERWRITE_IF,
                CreateOptions::empty(),
            ),
            (
                DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
                CreateDisposition::FILE_CREATE,
                CreateOptions::empty(),
            ),
            (
                DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
                CreateDisposition::FILE_OPEN,
                CreateOptions::FILE_DELETE_ON_CLOSE,
            ),
        ] {
            let label = format!("{access:?} {disposition:?} {options:?}");
            let req = create_request(1, r"\a.txt", access, disposition, options);
            assert_eq!(
                read_only_denial(&req),
                Some(NtStatus::MEDIA_WRITE_PROTECTED),
                "{label}"
            );
        }

        // 纯读与查询类请求放行；根目录的 FILE_OPEN_IF 用于浏览共享盘本身。
        for (path, access, disposition) in [
            (
                r"\a.txt",
                DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
                CreateDisposition::FILE_OPEN,
            ),
            (
                r"\",
                DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
                CreateDisposition::FILE_OPEN_IF,
            ),
        ] {
            let label = format!("{access:?} {disposition:?}");
            let req = create_request(1, path, access, disposition, CreateOptions::empty());
            assert_eq!(read_only_denial(&req), None, "{label}");
        }

        // FILE_OPEN_IF（OPEN_ALWAYS）只读打开：目标已存在允许，目标不存在（会创建）拒绝。
        let read_access = DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY;
        let open_if_file = create_request(
            1,
            r"\existing.txt",
            read_access.clone(),
            CreateDisposition::FILE_OPEN_IF,
            CreateOptions::empty(),
        );
        assert_eq!(
            read_only_denial_with(&open_if_file, |path| path.contains("existing")),
            None,
            "已存在文件的 FILE_OPEN_IF 只读打开必须允许"
        );
        assert_eq!(
            read_only_denial_with(&open_if_file, |_| false),
            Some(NtStatus::MEDIA_WRITE_PROTECTED),
            "目标不存在时 FILE_OPEN_IF 会创建文件，必须拒绝"
        );
        let open_if_dir = create_request(
            1,
            r"\folder",
            read_access.clone(),
            CreateDisposition::FILE_OPEN_IF,
            CreateOptions::FILE_DIRECTORY_FILE,
        );
        assert_eq!(
            read_only_denial_with(&open_if_dir, |path| path.contains("folder")),
            None,
            "已存在目录的 FILE_OPEN_IF 只读打开必须允许"
        );
        assert_eq!(
            read_only_denial_with(&open_if_dir, |_| false),
            Some(NtStatus::MEDIA_WRITE_PROTECTED)
        );
        // 带写/删除访问的 FILE_OPEN_IF 即使目标已存在也拒绝。
        let write_open_if = create_request(
            1,
            r"\existing.txt",
            DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE,
            CreateDisposition::FILE_OPEN_IF,
            CreateOptions::empty(),
        );
        assert_eq!(
            read_only_denial_with(&write_open_if, |_| true),
            Some(NtStatus::MEDIA_WRITE_PROTECTED)
        );

        // 路径清洗：只接受共享根内的相对路径。
        assert_eq!(
            sanitize_remote_relative_path(r"\a\b.txt"),
            Some(PathBuf::from("a").join("b.txt"))
        );
        assert_eq!(sanitize_remote_relative_path(r"\"), Some(PathBuf::new()));
        assert_eq!(sanitize_remote_relative_path(r"\..\secret"), None);
        assert_eq!(sanitize_remote_relative_path(r"\a\..\b"), None);
        assert_eq!(sanitize_remote_relative_path(r"C:\windows\x"), None);
        assert_eq!(sanitize_remote_relative_path("//server/share"), None);
        // MAXIMUM_ALLOWED 与 Windows 只读后端一样被拒绝（它隐含全部访问位）。
        let req = create_request(
            1,
            r"\a.txt",
            DesiredAccess::MAXIMUM_ALLOWED,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        );
        assert_eq!(
            read_only_denial(&req),
            Some(NtStatus::MEDIA_WRITE_PROTECTED)
        );
        let read = ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
            device_io_request: io_request(1, MajorFunction::Read),
            length: 4,
            offset: 0,
        });
        assert_eq!(read_only_denial(&read), None);

        // write 请求拒绝。
        let write = ServerDriveIoRequest::DeviceWriteRequest(DeviceWriteRequest {
            device_io_request: io_request(1, MajorFunction::Write),
            offset: 0,
            write_data: vec![1, 2, 3],
        });
        assert_eq!(
            read_only_denial(&write),
            Some(NtStatus::MEDIA_WRITE_PROTECTED)
        );
    }

    #[test]
    fn read_only_gate_denies_writes_but_keeps_reads_working() {
        let root = temp_share("gate");
        std::fs::write(root.join("existing.txt"), b"hello").unwrap();
        // 即使原生后端以读写方式打开，包装层也必须拒绝写/删。
        let (mut backend, stats, _rx) = share_backend_with(&root, true, true);

        let write_open = create_request(
            1,
            r"\existing.txt",
            DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        );
        let messages = backend.handle_drive_io_request(write_open).unwrap();
        assert_eq!(status(&messages), NtStatus::MEDIA_WRITE_PROTECTED);
        assert!(stats.snapshot().errors >= 1);
        assert!(stats.snapshot().read_only_denied >= 1);

        // 只读打开与读取仍然成功。
        let read_open = create_request(
            2,
            r"\existing.txt",
            DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        );
        let messages = backend.handle_drive_io_request(read_open).unwrap();
        assert_eq!(status(&messages), NtStatus::SUCCESS);
        let file_id = created_file_id(&messages);
        let read = ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
            device_io_request: io_request(file_id, MajorFunction::Read),
            length: 5,
            offset: 0,
        });
        let messages = backend.handle_drive_io_request(read).unwrap();
        assert_eq!(status(&messages), NtStatus::SUCCESS);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 只读共享的正常浏览形态：FILE_OPEN_IF 打开已存在的文件/目录（无写/删除访问）
    /// 必须成功；目标不存在（将创建）才返回 MEDIA_WRITE_PROTECTED。
    /// 同时覆盖 Windows 原生只读后端（生产路径）与包装层只读闸门。
    #[test]
    fn read_only_open_if_allows_existing_and_denies_creation() {
        let root = temp_share("open-if");
        std::fs::write(root.join("existing.txt"), b"hello").unwrap();
        std::fs::create_dir_all(root.join("subdir")).unwrap();
        let read_access = DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY;

        // 生产 Windows 路径（原生只读后端）+ 包装层只读闸门两种形态。
        for (mut backend, _stats, _rx, label) in [
            {
                let (b, s, r) = share_backend(&root, true);
                (b, s, r, "native")
            },
            {
                let (b, s, r) = share_backend_with(&root, true, true);
                (b, s, r, "wrapper")
            },
        ] {
            let open_existing = create_request(
                11,
                r"\existing.txt",
                read_access.clone(),
                CreateDisposition::FILE_OPEN_IF,
                CreateOptions::empty(),
            );
            let messages = backend.handle_drive_io_request(open_existing).unwrap();
            assert_eq!(
                status(&messages),
                NtStatus::SUCCESS,
                "{label}: 已存在文件的 FILE_OPEN_IF 只读打开应成功"
            );
            let file_id = created_file_id(&messages);
            let _ = backend.handle_drive_io_request(close_request(file_id));

            let open_existing_dir = create_request(
                12,
                r"\subdir",
                read_access.clone(),
                CreateDisposition::FILE_OPEN_IF,
                CreateOptions::FILE_DIRECTORY_FILE,
            );
            let messages = backend.handle_drive_io_request(open_existing_dir).unwrap();
            assert_eq!(
                status(&messages),
                NtStatus::SUCCESS,
                "{label}: 已存在目录的 FILE_OPEN_IF 只读打开应成功"
            );
            let dir_id = created_file_id(&messages);
            let _ = backend.handle_drive_io_request(close_request(dir_id));

            let create_missing = create_request(
                13,
                r"\would-create.txt",
                read_access.clone(),
                CreateDisposition::FILE_OPEN_IF,
                CreateOptions::empty(),
            );
            let messages = backend.handle_drive_io_request(create_missing).unwrap();
            assert_eq!(
                status(&messages),
                NtStatus::MEDIA_WRITE_PROTECTED,
                "{label}: 不存在目标的 FILE_OPEN_IF 只读打开会创建文件，必须拒绝"
            );

            let write_existing = create_request(
                14,
                r"\existing.txt",
                DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE,
                CreateDisposition::FILE_OPEN_IF,
                CreateOptions::empty(),
            );
            let messages = backend.handle_drive_io_request(write_existing).unwrap();
            assert_eq!(
                status(&messages),
                NtStatus::MEDIA_WRITE_PROTECTED,
                "{label}: 带写访问的 FILE_OPEN_IF 必须拒绝"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
