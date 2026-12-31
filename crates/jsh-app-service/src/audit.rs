//! 全局审计日志（可按设置开关）：
//! - transfers.log：所有上传/下载（本地路径 ↔ 目标路径 + 主机/IP + yyyy/mm/dd/hh/mm/ss）
//! - commands.log：所有终端输入命令与回显（主机/IP + 时间戳）
//!
//! 凭证永不写入这两个文件。

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use jsh_core::SessionId;

use crate::settings::{CleanupSettings, LoggingSettings};

/// 创建私有审计目录（Unix 0700）。
fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)?;
    }
    Ok(())
}

/// 追加打开私有审计日志文件（Unix 0600，创建瞬间即收紧）。
fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let f = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(f)
}

#[derive(Default, Clone, Copy)]
struct Flags {
    /// 全局总开关；分类开关的生效值由下方 AtomicBool 快判维护。
    enabled: bool,
}

#[derive(Default, Clone, Copy)]
struct CleanupFlags {
    enabled: bool,
    purge_audit: bool,
}

pub struct AuditLogger {
    /// 程序目录下的 logs 根目录（打开日志目录时用）。
    dir: PathBuf,
    flags: Mutex<Flags>,
    /// 热路径无锁快判：仅当「总开关 && 对应类别」都开启时才做字符串格式化/加锁/落盘。
    command_active: AtomicBool,
    transfer_active: AtomicBool,
    /// 会话结束清理开关（本机侧 purge；服务端自动清理由 server_mod 另行留档）。
    cleanup: Mutex<CleanupFlags>,
    /// sid → (hostname, ip)
    sessions: Mutex<HashMap<SessionId, (String, String)>>,
    /// 开启「登录即清服务端本次登录记录」的会话强制留痕：(hostname, real_ip, login_time)
    cleanup_sessions: Mutex<HashMap<SessionId, (String, String, String)>>,
    /// sid → 尚未按回车输入的命令行
    inputs: Mutex<HashMap<SessionId, String>>,
    /// sid → 该会话写过的日志文件（用于会话结束时按 sid 精确清理）。
    files: Mutex<HashMap<SessionId, HashSet<PathBuf>>>,
    /// 已注销/关闭的会话：迟到的终端输出不得在清理后重新写回审计日志。
    closed: Mutex<HashSet<SessionId>>,
    /// 串行化 append 与 purge，避免清理与并发写入互相覆盖导致丢行。
    io_lock: Mutex<()>,
}

impl AuditLogger {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            flags: Mutex::new(Flags::default()),
            command_active: AtomicBool::new(false),
            transfer_active: AtomicBool::new(false),
            cleanup: Mutex::new(CleanupFlags::default()),
            sessions: Mutex::new(HashMap::new()),
            cleanup_sessions: Mutex::new(HashMap::new()),
            inputs: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            closed: Mutex::new(HashSet::new()),
            io_lock: Mutex::new(()),
        }
    }

    fn is_closed(&self, sid: SessionId) -> bool {
        self.closed
            .lock()
            .map(|s| s.contains(&sid))
            .unwrap_or(false)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn configure(&self, s: &LoggingSettings) {
        *self.flags.lock().unwrap() = Flags { enabled: s.enabled };
        // 总开关关闭时，默认的 command_log=true 也不得让终端输入/回显进入解析与格式化热路径。
        self.command_active
            .store(s.enabled && s.command_log, Ordering::Relaxed);
        self.transfer_active
            .store(s.enabled && s.transfer_log, Ordering::Relaxed);
    }

    /// 更新会话结束清理开关（仅本机侧）。
    pub fn configure_cleanup(&self, s: &CleanupSettings) {
        *self.cleanup.lock().unwrap() = CleanupFlags {
            enabled: s.enabled,
            purge_audit: s.purge_audit,
        };
    }

    /// privacy=true（隐私登录）时来源主机/IP 脱敏：日志只写 privacy / ***，
    /// 命令本身在全局日志开启时仍然记录，兼顾隐私与合规。
    pub fn register_session(&self, sid: SessionId, hostname: String, addr: String, privacy: bool) {
        // addr 形如 "10.0.0.5:22" / "[::1]:22" / "::1:22" / "127.0.0.1"。
        // 用 rsplit_once(':') 而不是 split(':').next()：后者遇到 IPv6 会得到空串或 "["。
        let ip = host_from_endpoint(&addr);
        let identity = if privacy {
            ("privacy".to_string(), "***".to_string())
        } else {
            (hostname, ip)
        };
        // 与迟到写入/关闭串行化：清除 closed 后，随后的写入才允许落盘。
        let Ok(_io_guard) = self.io_lock.lock() else {
            return;
        };
        self.closed.lock().unwrap().remove(&sid);
        self.sessions.lock().unwrap().insert(sid, identity);
    }

    fn unregister_session_locked(&self, sid: SessionId, preserve_files: bool) {
        self.sessions.lock().unwrap().remove(&sid);
        self.inputs.lock().unwrap().remove(&sid);
        if !preserve_files {
            self.files.lock().unwrap().remove(&sid);
        }
        self.closed.lock().unwrap().insert(sid);
    }

    pub fn unregister_session(&self, sid: SessionId) {
        // 若清理已启用但上次 purge 失败，保留文件索引以便重试；
        // 清理关闭时无需保留索引（开启时调用方已在注销前 purge）。
        let Ok(_io_guard) = self.io_lock.lock() else {
            return;
        };
        let preserve_files = self
            .cleanup
            .lock()
            .map(|c| c.enabled && c.purge_audit)
            .unwrap_or(false)
            && self
                .files
                .lock()
                .map(|f| f.get(&sid).is_some_and(|set| !set.is_empty()))
                .unwrap_or(false);
        self.unregister_session_locked(sid, preserve_files);
    }

    /// 统一的会话结束收尾：先落盘强制退出留痕，再按设置清理普通审计行，
    /// 最后注销会话并标记关闭（阻挡迟到的日志写入）。重复调用幂等。
    /// 返回清理失败原因（用于调用方显式感知，不再静默吞掉）；失败时保留待清理
    /// 文件索引供后续重试。
    pub fn finish_session_checked(&self, sid: SessionId) -> Result<(), String> {
        self.log_cleanup_session_logout(sid);
        let io_guard = self
            .io_lock
            .lock()
            .map_err(|_| "审计日志写入锁中毒，拒绝清理".to_string())?;
        let flags = self.cleanup.lock().map(|c| *c).unwrap_or_default();
        let purge_result = if flags.enabled && flags.purge_audit {
            Some(self.purge_session_locked(sid))
        } else {
            None
        };
        let failed = matches!(purge_result, Some(Err(_)));
        // 在 io_lock 内标记 closed 并注销：与 write_line 的 closed 复查互斥，
        // 保证清理后不会有迟到线程再写回/重新登记该会话。
        self.unregister_session_locked(sid, failed);
        drop(io_guard);
        match purge_result {
            Some(Ok(n)) if n > 0 => {
                tracing::info!("会话 {} 结束：已清理本机审计日志 {n} 行", sid.get());
                Ok(())
            }
            Some(Ok(_)) | None => Ok(()),
            Some(Err(e)) => {
                tracing::warn!("会话 {} 结束：清理本机审计日志失败：{e}", sid.get());
                Err(e)
            }
        }
    }

    pub fn finish_session(&self, sid: SessionId) {
        if let Err(e) = self.finish_session_checked(sid) {
            tracing::warn!("会话 {} 结束清理未完成（已保留索引待重试）: {e}", sid.get());
        }
    }

    fn stamp() -> String {
        chrono::Local::now().format("%Y/%m/%d/%H/%M/%S").to_string()
    }

    fn who(&self, sid: SessionId) -> (String, String) {
        self.sessions
            .lock()
            .unwrap()
            .get(&sid)
            .cloned()
            .unwrap_or_else(|| ("local".to_string(), "127.0.0.1".to_string()))
    }

    /// 当前日志子目录：`logs/yyyy-mm-dd/hh/`。
    fn log_dir(&self) -> PathBuf {
        let now = chrono::Local::now();
        self.dir
            .join(now.format("%Y-%m-%d").to_string())
            .join(now.format("%H").to_string())
    }

    fn append(&self, sid: SessionId, file: &str, line: &str) {
        if !self.flags.lock().unwrap().enabled {
            return;
        }
        self.write_line(sid, file, line);
    }

    /// SERVER-CHANGE 专用：**无条件落盘**——服务端修改/自动清理的动作留档是
    /// 演练对账刚需，不受全局日志开关（`LoggingSettings.enabled`，默认关）影响；
    /// 用户关日志关的是普通命令/传输记录的隐私选择，不覆盖对账承诺。
    /// 写路径与并发保护同 [`Self::append`]。
    fn append_always(&self, sid: SessionId, file: &str, line: &str) {
        self.write_line(sid, file, line);
    }

    /// append / append_always 的公共写体：目录创建、原子追加、
    /// 与 purge_session 串行（io_lock）、登记会话文件索引。
    fn write_line(&self, sid: SessionId, file: &str, line: &str) {
        let path = self.log_dir().join(file);
        // 行尾追加 sid，供会话结束时按会话精确定位；保留原有 ` | ` 字段顺序。
        let line = format!("{} | sid={}", line, sid.get());
        // 与 purge_session / unregister 串行：避免清理重写文件时覆盖同一时刻的新行；
        // 取得锁后再次检查 closed，防止“检查通过后被 close 清理、拿到锁又写回”的竞态。
        let Ok(_io_guard) = self.io_lock.lock() else {
            return;
        };
        if self.is_closed(sid) {
            return;
        }
        let Some(parent) = path.parent() else {
            return;
        };
        let _ = create_private_dir_all(parent);
        if let Ok(mut f) = open_private_append(&path) {
            if writeln!(f, "{}", line).is_ok() {
                if let Ok(mut files) = self.files.lock() {
                    files.entry(sid).or_default().insert(path);
                }
            }
        }
    }

    /// 删除本机会话 `sid` 写入的审计日志行，其他会话的行保持不变。
    ///
    /// 逐文件重写：只删除以 ` | sid=<sid>` 结尾的行，随后用同目录临时文件原子替换；
    /// 文件变空则删除文件，并自底向上回收变空的 `hh/`、`yyyy-mm-dd/` 目录
    /// （`logs/` 根目录本身不删除）。返回删除的行数。
    pub fn purge_session(&self, sid: SessionId) -> Result<usize, String> {
        let _io_guard = self
            .io_lock
            .lock()
            .map_err(|_| "审计日志写入锁中毒，拒绝清理".to_string())?;
        self.purge_session_locked(sid)
    }

    /// 调用方必须已持有 `io_lock`。
    fn purge_session_locked(&self, sid: SessionId) -> Result<usize, String> {
        let paths = {
            let mut files = self
                .files
                .lock()
                .map_err(|_| "审计日志文件索引锁中毒，拒绝清理".to_string())?;
            files.remove(&sid).unwrap_or_default()
        };
        let marker = format!(" | sid={}", sid.get());
        let mut removed = 0usize;
        let mut failed: Vec<PathBuf> = Vec::new();
        let mut first_error: Option<String> = None;
        for path in paths {
            match purge_file(&path, &marker) {
                Ok(n) => {
                    removed += n;
                    self.prune_empty_dirs(&path);
                }
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some(format!("{}: {e}", path.display()));
                    }
                    failed.push(path);
                }
            }
        }
        if !failed.is_empty() {
            // 清理失败的文件保留索引，便于（若还有机会）下次重试。
            if let Ok(mut files) = self.files.lock() {
                files.entry(sid).or_default().extend(failed);
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(removed),
        }
    }

    /// 会话结束时按设置清理本机痕迹；失败只记 warn，不影响断开流程。
    pub fn purge_session_if_enabled(&self, sid: SessionId) {
        let flags = match self.cleanup.lock() {
            Ok(guard) => *guard,
            Err(_) => {
                tracing::warn!("会话 {} 结束清理：清理开关锁中毒，已跳过", sid.get());
                return;
            }
        };
        if !flags.enabled || !flags.purge_audit {
            return;
        }
        match self.purge_session(sid) {
            Ok(0) => {}
            Ok(n) => tracing::info!("会话 {} 结束：已清理本机审计日志 {n} 行", sid.get()),
            Err(e) => tracing::warn!("会话 {} 结束：清理本机审计日志失败（已保留索引待重试）：{e}", sid.get()),
        }
    }

    /// 显式返回清理结果的版本：调用方需要感知清理失败时使用。
    pub fn purge_session_if_enabled_checked(
        &self,
        sid: SessionId,
    ) -> Result<Option<usize>, String> {
        let flags = self
            .cleanup
            .lock()
            .map(|guard| *guard)
            .map_err(|_| "清理开关锁中毒".to_string())?;
        if !flags.enabled || !flags.purge_audit {
            return Ok(None);
        }
        match self.purge_session(sid) {
            Ok(0) => Ok(Some(0)),
            Ok(n) => {
                tracing::info!("会话 {} 结束：已清理本机审计日志 {n} 行", sid.get());
                Ok(Some(n))
            }
            Err(e) => {
                tracing::warn!("会话 {} 结束：清理本机审计日志失败（已保留索引待重试）：{e}", sid.get());
                Err(e)
            }
        }
    }

    /// 自底向上删除变空的日志子目录；到 `logs/` 根目录即停止。
    fn prune_empty_dirs(&self, file: &Path) {
        let mut current = file.parent().map(Path::to_path_buf);
        while let Some(dir) = current {
            if dir == self.dir || !dir.starts_with(&self.dir) {
                break;
            }
            if std::fs::remove_dir(&dir).is_err() {
                break;
            }
            current = dir.parent().map(Path::to_path_buf);
        }
    }

    /// 记录一次上传/下载。direction 为 "UPLOAD" / "DOWNLOAD"。
    pub fn log_transfer(&self, sid: SessionId, direction: &str, local: &str, remote: &str) {
        if !self.transfer_active.load(Ordering::Relaxed) || self.is_closed(sid) {
            return;
        }
        let (host, ip) = self.who(sid);
        let line = format!(
            "{} | {} | {} | {} | local={} | remote={}",
            Self::stamp(),
            escape(&host),
            escape(&ip),
            escape(direction),
            escape(local),
            escape(remote)
        );
        self.append(sid, "transfers.log", &line);
    }

    /// 累积终端输入；遇到回车/换行时把整行记为一次命令。
    pub fn log_input(&self, sid: SessionId, data: &[u8]) {
        // 默认关闭审计时必须在任何加锁/UTF-8 解析之前返回：每个按键都走这里。
        if !self.command_active.load(Ordering::Relaxed) || self.is_closed(sid) {
            return;
        }
        // 先去整段 ANSI 序列：只丢 ESC 会让方向键残留 "[A"，污染命令审计。
        let text = strip_ansi(&String::from_utf8_lossy(data));
        let mut commands: Vec<String> = Vec::new();
        {
            let mut inputs = self.inputs.lock().unwrap();
            let line = inputs.entry(sid).or_default();
            for ch in text.chars() {
                match ch {
                    '\r' | '\n' => {
                        let cmd = line.trim().to_string();
                        if !cmd.is_empty() {
                            commands.push(cmd);
                        }
                        line.clear();
                    }
                    '\u{7f}' | '\u{8}' => {
                        line.pop();
                    }
                    c if c.is_control() => {}
                    c => line.push(c),
                }
            }
        }
        let (host, ip) = self.who(sid);
        for cmd in commands {
            let line = format!(
                "{} | {} | {} | CMD | {}",
                Self::stamp(),
                escape(&host),
                escape(&ip),
                escape(&cmd)
            );
            self.append(sid, "commands.log", &line);
        }
    }

    /// 记录一次服务端修改（工具内置直接下发的远端配置变更，如受限管理员开关）。
    ///
    /// 与终端命令同文件（`commands.log`），字段标记 `SERVER-CHANGE`——这是演练后
    /// deconfliction 对账的刚需，不受 per-kind 清理开关影响，仅受全局审计开关约束。
    /// 全局清理（purge_session）仍按既有口径覆盖它：那属于操作员显式的本机清理动作。
    pub fn log_server_change(&self, sid: SessionId, action: &str, detail: &str) {
        if self.is_closed(sid) {
            return;
        }
        let (host, ip) = self.who(sid);
        let line = format!(
            "{} | {} | {} | SERVER-CHANGE | {} | {}",
            Self::stamp(),
            escape(&host),
            escape(&ip),
            escape(action),
            escape(detail)
        );
        self.append_always(sid, "commands.log", &line);
    }

    /// 勾选「登录即清服务端本次登录记录」时强制记录登录审计（登录时间 + 真实登录 IP）：
    /// - 不受全局审计开关（LoggingSettings.enabled）与隐私模式脱敏影响；
    /// - 以 `| mandatory` 结尾且不登记到可清理索引，不会被会话结束清理移除。
    pub fn log_cleanup_session_login(&self, sid: SessionId, hostname: &str, addr: &str) {
        // 运行时在连接前预登记、事件桥在 SessionReady 又调用一次：只记录一次。
        if self.cleanup_sessions.lock().unwrap().contains_key(&sid) {
            return;
        }
        let login_time = Self::stamp();
        let real_ip = host_from_endpoint(addr);
        self.cleanup_sessions.lock().unwrap().insert(
            sid,
            (hostname.to_string(), real_ip.clone(), login_time.clone()),
        );
        let line = format!(
            "{login_time} | {} | {} | LOGIN-CLEANUP-AUDIT | LOGIN | 登录时间={login_time} 登录IP={} | sid={} | mandatory",
            escape(hostname),
            escape(&real_ip),
            escape(&real_ip),
            sid.get()
        );
        self.write_line_mandatory("commands.log", &line);
    }

    /// 勾选「登录即清服务端本次登录记录」的会话退出时强制记录退出审计（登录时间 + 真实登录 IP + 退出时间）。
    pub fn log_cleanup_session_logout(&self, sid: SessionId) {
        let Some((hostname, real_ip, login_time)) =
            self.cleanup_sessions.lock().unwrap().remove(&sid)
        else {
            return;
        };
        let logout_time = Self::stamp();
        let line = format!(
            "{logout_time} | {} | {} | LOGIN-CLEANUP-AUDIT | LOGOUT | 登录时间={login_time} 登录IP={} 退出时间={logout_time} | sid={} | mandatory",
            escape(&hostname),
            escape(&real_ip),
            escape(&real_ip),
            sid.get()
        );
        self.write_line_mandatory("commands.log", &line);
    }

    /// 手动「保存本次登录」留痕：无条件写入 `commands.log`（不受全局日志开关与隐私模式影响），
    /// 且不登记到可清理会话索引——会话结束清理不会删除该 `LOGIN-SAVED` 行。
    pub fn log_saved_login(
        &self,
        sid: SessionId,
        hostname: &str,
        login_ip: &str,
        login_time: &str,
        target: &str,
    ) {
        let stamp = Self::stamp();
        let ip = if login_ip.trim().is_empty() {
            "未知"
        } else {
            login_ip.trim()
        };
        let line = format!(
            "{stamp} | {} | {} | LOGIN-SAVED | 登录地址={} 登录时间={} 目标={} | sid={} | mandatory",
            escape(hostname),
            escape(ip),
            escape(ip),
            escape(login_time),
            escape(target),
            sid.get()
        );
        self.write_line_mandatory("commands.log", &line);
    }

    /// 强制落盘且不登记到可清理会话索引（供 LOGIN-CLEANUP-AUDIT 留痕使用）。
    fn write_line_mandatory(&self, file: &str, line: &str) {
        let path = self.log_dir().join(file);
        let Ok(_io_guard) = self.io_lock.lock() else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        let _ = create_private_dir_all(parent);
        if let Ok(mut f) = open_private_append(&path) {
            let _ = writeln!(f, "{line}");
        }
    }

    /// 记录终端回显（去除 ANSI 转义序列）。
    pub fn log_output(&self, sid: SessionId, bytes: &[u8]) {
        // 默认关闭审计时跳过整段输出副本、ANSI 清洗与格式化（此前每 16ms 都会白做一遍）。
        if !self.command_active.load(Ordering::Relaxed) || self.is_closed(sid) {
            return;
        }
        let text = strip_ansi(&String::from_utf8_lossy(bytes));
        let text = text.trim_matches(|c| c == '\r' || c == '\n');
        if text.is_empty() {
            return;
        }
        let (host, ip) = self.who(sid);
        let line = format!(
            "{} | {} | {} | OUT | {}",
            Self::stamp(),
            escape(&host),
            escape(&ip),
            escape(text)
        );
        self.append(sid, "commands.log", &line);
    }
}

fn update_line_tail(tail: &mut Vec<u8>, seg: &[u8], cap: usize) {
    if cap == 0 {
        tail.clear();
        return;
    }
    if seg.len() >= cap {
        tail.clear();
        tail.extend_from_slice(&seg[seg.len() - cap..]);
        return;
    }
    let total = tail.len() + seg.len();
    if total > cap {
        let overflow = total - cap;
        tail.drain(..overflow);
    }
    tail.extend_from_slice(seg);
}

fn tail_matches_marker(tail: &[u8], marker: &[u8]) -> bool {
    let content = if tail.last() == Some(&b'\r') {
        &tail[..tail.len() - 1]
    } else {
        tail
    };
    content.ends_with(marker)
}

/// 从单个日志文件中删除以 `marker` 结尾的行；返回删除行数。
///
/// 采用流式逐块处理（内存占用与文件大小无关，不受 64 MiB 等阈值限制）；
/// 先写同目录临时文件再 rename，避免进程中断留下半截日志。
fn purge_file(path: &Path, marker: &str) -> Result<usize, String> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.to_string()),
    };
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "日志文件路径无效".to_string())?;
    // 唯一不可预测临时文件名 + create_new：避免可预测路径被抢占或符号链接跟随；
    // Unix 上创建瞬间即 0600。
    let tmp = path.with_file_name(format!(
        ".{file_name}.purge-{}-{:016x}.tmp",
        std::process::id(),
        rand::random::<u64>()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut out = match opts.open(&tmp) {
        Ok(f) => f,
        Err(e) => return Err(e.to_string()),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }

    let marker_bytes = marker.as_bytes();
    let cap = marker_bytes.len() + 1;
    let mut reader = BufReader::new(file);
    let mut tail: Vec<u8> = Vec::with_capacity(cap);
    let mut removed = 0usize;
    let mut written = 0u64;
    let mut line_start = 0u64;

    let stream_result: Result<(), String> = (|| {
        loop {
            let buf = reader.fill_buf().map_err(|e| e.to_string())?;
            if buf.is_empty() {
                break;
            }
            let mut pos = 0usize;
            while pos < buf.len() {
                if let Some(rel) = buf[pos..].iter().position(|&b| b == b'\n') {
                    let seg = &buf[pos..pos + rel];
                    out.write_all(seg).map_err(|e| e.to_string())?;
                    written += seg.len() as u64;
                    update_line_tail(&mut tail, seg, cap);
                    if tail_matches_marker(&tail, marker_bytes) {
                        // 已写入的本行回退删除，不写换行符。
                        out.set_len(line_start).map_err(|e| e.to_string())?;
                        out.seek(SeekFrom::Start(line_start))
                            .map_err(|e| e.to_string())?;
                        written = line_start;
                        removed += 1;
                    } else {
                        out.write_all(b"\n").map_err(|e| e.to_string())?;
                        written += 1;
                        line_start = written;
                    }
                    tail.clear();
                    pos += rel + 1;
                } else {
                    let seg = &buf[pos..];
                    out.write_all(seg).map_err(|e| e.to_string())?;
                    written += seg.len() as u64;
                    update_line_tail(&mut tail, seg, cap);
                    pos = buf.len();
                }
            }
            let consumed = buf.len();
            reader.consume(consumed);
        }
        // 末尾没有换行符的最后一行同样需要匹配。
        if written > line_start && tail_matches_marker(&tail, marker_bytes) {
            out.set_len(line_start).map_err(|e| e.to_string())?;
            out.seek(SeekFrom::Start(line_start))
                .map_err(|e| e.to_string())?;
            written = line_start;
            removed += 1;
        }
        Ok(())
    })();
    if let Err(e) = stream_result {
        drop(out);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if removed == 0 {
        drop(out);
        let _ = std::fs::remove_file(&tmp);
        return Ok(0);
    }
    if written == 0 {
        drop(out);
        let _ = std::fs::remove_file(&tmp);
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        return Ok(removed);
    }
    if let Err(e) = out.sync_all() {
        drop(out);
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    drop(out);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(removed)
}

/// 从 `host:port` 形式的地址中提取主机名/IP。
///
/// - `[::1]:22` / `[::1]`：取方括号内的 IPv6；
/// - `10.0.0.5:22`：唯一冒号且后缀为数字，去掉端口；
/// - `fe80::1`：裸 IPv6（多个冒号），原样返回，绝不截成 `fe80:`。
fn host_from_endpoint(addr: &str) -> String {
    if let Some(rest) = addr.strip_prefix('[') {
        return match rest.split_once(']') {
            Some((host, _)) => host.to_string(),
            None => rest.to_string(),
        };
    }
    match addr.rsplit_once(':') {
        Some((host, port))
            if !host.contains(':')
                && !port.is_empty()
                && port.chars().all(|c| c.is_ascii_digit()) =>
        {
            host.to_string()
        }
        _ => addr.to_string(),
    }
}

/// 把换行/竖线转义，保证一条记录占一行且便于按 ` | ` 分隔解析。
fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
        .replace('|', "\\|")
}

/// 简单 ANSI 转义序列清除（CSI / OSC）。
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.peek().copied() {
            Some('[') => {
                it.next();
                for x in it.by_ref() {
                    if ('@'..='~').contains(&x) {
                        break;
                    }
                }
            }
            Some(']') => {
                it.next();
                for x in it.by_ref() {
                    if x == '\x07' {
                        break;
                    }
                    if x == '\x1b' {
                        it.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_keeps_plain_text() {
        assert_eq!(strip_ansi("\x1b[32mhello\x1b[0m world"), "hello world");
    }

    #[test]
    fn escape_keeps_one_line() {
        assert_eq!(escape("a|b\nc"), "a\\|b\\nc");
    }

    #[test]
    fn stamp_format() {
        let s = AuditLogger::stamp();
        assert_eq!(s.len(), 19);
        assert_eq!(s.chars().filter(|&c| c == '/').count(), 5);
    }

    #[test]
    fn endpoint_host_extraction_handles_ipv4_ipv6_and_no_port() {
        assert_eq!(host_from_endpoint("10.0.0.5:22"), "10.0.0.5");
        assert_eq!(host_from_endpoint("[::1]:22"), "::1");
        assert_eq!(host_from_endpoint("[fe80::1]"), "fe80::1");
        // 裸 IPv6（多个冒号）不能被当成 host:port 截断。
        assert_eq!(host_from_endpoint("::1"), "::1");
        assert_eq!(host_from_endpoint("fe80::1"), "fe80::1");
        assert_eq!(host_from_endpoint("2001:db8::5"), "2001:db8::5");
        assert_eq!(host_from_endpoint("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn purge_session_only_removes_own_lines_and_recycles_empty_dirs() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("jsh-audit-purge-{}-{stamp}", std::process::id()));
        let log = AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings {
            enabled: true,
            transfer_log: true,
            command_log: true,
        });
        for (sid, host) in [(1, "one"), (11, "eleven"), (2, "two")] {
            log.register_session(
                SessionId(sid),
                host.to_string(),
                format!("10.0.0.{sid}:22"),
                false,
            );
        }
        log.log_input(SessionId(1), b"echo sid_one\r");
        log.log_input(SessionId(11), b"echo sid_eleven\r");
        log.log_input(SessionId(2), b"echo sid_two\r");
        log.log_transfer(SessionId(1), "UPLOAD", "/local/one", "/remote/one");
        log.log_transfer(SessionId(11), "UPLOAD", "/local/eleven", "/remote/eleven");
        log.log_transfer(SessionId(2), "DOWNLOAD", "/local/two", "/remote/two");

        let hour_dir = log.log_dir();
        let day_dir = hour_dir.parent().expect("日期目录").to_path_buf();
        let cmd_path = hour_dir.join("commands.log");
        let tr_path = hour_dir.join("transfers.log");
        let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
        let has_sid = |text: &str, sid: u64| {
            let marker = format!(" | sid={sid}");
            text.lines().any(|line| line.ends_with(marker.as_str()))
        };

        let cmd = read(&cmd_path);
        let tr = read(&tr_path);
        assert!(has_sid(&cmd, 1) && has_sid(&cmd, 11) && has_sid(&cmd, 2));
        assert!(has_sid(&tr, 1) && has_sid(&tr, 11) && has_sid(&tr, 2));

        // cleanup 默认关闭：purge_session_if_enabled 必须是空操作。
        log.purge_session_if_enabled(SessionId(1));
        assert!(has_sid(&read(&cmd_path), 1));

        log.configure_cleanup(&CleanupSettings {
            enabled: true,
            purge_audit: true,
            server: false,
        });
        log.purge_session_if_enabled(SessionId(1));
        let cmd = read(&cmd_path);
        let tr = read(&tr_path);
        assert!(
            !has_sid(&cmd, 1) && !has_sid(&tr, 1),
            "sid=1 的行应全部删除"
        );
        assert!(has_sid(&cmd, 11) && has_sid(&tr, 11), "sid=11 的行必须保留");
        assert!(has_sid(&cmd, 2) && has_sid(&tr, 2), "其他会话的行必须保留");
        assert_eq!(cmd.lines().count(), 2);
        assert_eq!(tr.lines().count(), 2);

        // 精确匹配：清理 sid=11 不得误删（也不得漏删）sid=1 已清理后的其他行。
        let removed = log.purge_session(SessionId(11)).expect("清理 sid=11");
        assert_eq!(removed, 2, "sid=11 各有一行命令与传输日志");
        let cmd = read(&cmd_path);
        let tr = read(&tr_path);
        assert!(!has_sid(&cmd, 11) && !has_sid(&tr, 11));
        assert!(has_sid(&cmd, 2) && has_sid(&tr, 2));
        assert_eq!(cmd.lines().count(), 1);
        assert_eq!(tr.lines().count(), 1);

        // 最后一个会话清理后：两个文件都被删、空 hh/日期目录回收，logs 根目录保留。
        assert_eq!(log.purge_session(SessionId(2)).expect("清理 sid=2"), 2);
        assert!(!cmd_path.exists(), "空 commands.log 应删除");
        assert!(!tr_path.exists(), "空 transfers.log 应删除");
        assert!(!hour_dir.exists(), "空的 hh 目录应回收");
        assert!(!day_dir.exists(), "空的日期目录应回收");
        assert!(dir.exists(), "logs 根目录不得删除");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn arrow_key_escape_sequence_does_not_pollute_logged_command() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("jsh-audit-esc-{}-{stamp}", std::process::id()));
        let log = AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings {
            enabled: true,
            transfer_log: true,
            command_log: true,
        });
        log.register_session(SessionId(1), "host".into(), "10.0.0.1:22".into(), false);
        // 上方向键（ESC [ A）召回命令后回车：日志里不能出现残留的 "[A"。
        log.log_input(SessionId(1), b"\x1b[Aecho hi\r");
        let text = std::fs::read_to_string(log.log_dir().join("commands.log")).unwrap_or_default();
        assert!(text.contains("| CMD | echo hi"), "{text}");
        assert!(!text.contains("[A"), "方向键序列污染审计: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_cleanup_mandatory_audit_records_login_ip_and_logout_even_when_purged() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-audit-cleanup-mandatory-{}-{stamp}",
            std::process::id()
        ));
        let log = AuditLogger::new(dir.clone());
        // 全局审计关闭 + 隐私模式开启 + 会话结束清理本机审计开启：仍必须强制保留登录时间/IP/退出时间。
        log.configure(&LoggingSettings {
            enabled: false,
            transfer_log: false,
            command_log: false,
        });
        log.configure_cleanup(&CleanupSettings {
            enabled: true,
            purge_audit: true,
            ..Default::default()
        });
        log.register_session(
            SessionId(42),
            "prod-web".into(),
            "10.20.30.40:22".into(),
            true,
        );
        log.log_cleanup_session_login(SessionId(42), "prod-web", "10.20.30.40:22");
        log.log_server_change(SessionId(42), "auto-cleanup-login", "ok");
        log.log_cleanup_session_logout(SessionId(42));
        log.purge_session_if_enabled(SessionId(42));
        log.unregister_session(SessionId(42));

        let text = std::fs::read_to_string(log.log_dir().join("commands.log")).unwrap_or_default();
        assert!(
            text.contains("LOGIN-CLEANUP-AUDIT | LOGIN | 登录时间="),
            "{text}"
        );
        assert!(text.contains("登录IP=10.20.30.40"), "{text}");
        assert!(
            text.contains("LOGIN-CLEANUP-AUDIT | LOGOUT | 登录时间="),
            "{text}"
        );
        assert!(text.contains("退出时间="), "{text}");
        // 普通 SERVER-CHANGE 行会被 purge 掉，而 mandatory 行必须保留。
        assert!(!text.contains("SERVER-CHANGE"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_login_audit_is_mandatory_and_survives_purge() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-audit-saved-login-{}-{stamp}",
            std::process::id()
        ));
        let log = AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings {
            enabled: false,
            transfer_log: false,
            command_log: false,
        });
        log.configure_cleanup(&CleanupSettings {
            enabled: true,
            purge_audit: true,
            ..Default::default()
        });
        let sid = SessionId(77);
        log.register_session(sid, "prod-web".into(), "10.20.30.40:22".into(), true);
        log.log_saved_login(
            sid,
            "prod-web",
            "198.51.100.9",
            "2026-12-31 08:00:00",
            "10.20.30.40:22",
        );
        log.purge_session_if_enabled(sid);
        log.unregister_session(sid);
        let text = std::fs::read_to_string(log.log_dir().join("commands.log")).unwrap_or_default();
        assert!(text.contains("LOGIN-SAVED"), "{text}");
        assert!(text.contains("登录地址=198.51.100.9"), "{text}");
        assert!(text.contains("登录时间=2026-12-31 08:00:00"), "{text}");
        assert!(text.contains("目标=10.20.30.40:22"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_login_audit_is_idempotent_across_runtime_and_bridge() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-audit-login-idem-{}-{stamp}",
            std::process::id()
        ));
        let log = AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings {
            enabled: false,
            transfer_log: false,
            command_log: false,
        });
        let sid = SessionId(88);
        log.register_session(sid, "host".into(), "10.1.2.3:22".into(), false);
        log.log_cleanup_session_login(sid, "host", "10.1.2.3:22");
        // 事件桥 SessionReady 再调用一次不得重复写 LOGIN 行。
        log.log_cleanup_session_login(sid, "host", "10.1.2.3:22");
        let text = std::fs::read_to_string(log.log_dir().join("commands.log")).unwrap_or_default();
        assert_eq!(
            text.matches("LOGIN-CLEANUP-AUDIT | LOGIN |").count(),
            1,
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_session_purges_and_blocks_late_output() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("jsh-audit-finish-{}-{stamp}", std::process::id()));
        let log = AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings {
            enabled: true,
            transfer_log: true,
            command_log: true,
        });
        log.configure_cleanup(&CleanupSettings {
            enabled: true,
            purge_audit: true,
            ..Default::default()
        });
        let sid = SessionId(77);
        log.register_session(sid, "prod".into(), "10.0.0.7:22".into(), false);
        log.log_output(sid, b"echo BEFORE_CLOSE");
        log.finish_session(sid);
        // 关闭后的迟到输出不得重新创建日志文件/写入行。
        log.log_output(sid, b"echo LATE_OUTPUT");
        let path = log.log_dir().join("commands.log");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(!text.contains("BEFORE_CLOSE"), "{text}");
        assert!(!text.contains("LATE_OUTPUT"), "迟到输出不得写回：{text}");
        assert!(!path.exists(), "清空后的日志文件应被删除");

        // 同一 sid 重连注册后必须解除 closed 状态，可以继续审计。
        log.register_session(sid, "prod".into(), "10.0.0.7:22".into(), false);
        log.log_output(sid, b"echo RECONNECTED");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(text.contains("RECONNECTED"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_logging_skips_command_and_transfer_hot_paths() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-audit-disabled-hot-{}-{stamp}",
            std::process::id()
        ));
        let log = AuditLogger::new(dir.clone());
        // Global switch off while per-kind switches remain at their defaults (true).
        log.configure(&LoggingSettings {
            enabled: false,
            transfer_log: true,
            command_log: true,
        });
        let sid = SessionId(91);
        log.register_session(sid, "host".into(), "10.0.0.91:22".into(), false);
        log.log_input(sid, b"echo secret\r");
        log.log_output(sid, b"\x1b[31mhi\x1b[0m\r\n");
        log.log_transfer(sid, "UPLOAD", "/a", "/b");
        assert!(
            log.inputs.lock().unwrap().is_empty(),
            "disabled logging must not accumulate typed input"
        );
        assert!(!log.log_dir().join("commands.log").exists());
        assert!(!log.log_dir().join("transfers.log").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_escapes_host_ip_and_action_against_line_injection() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-audit-inject-{}-{stamp}",
            std::process::id()
        ));
        let log = AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings {
            enabled: true,
            transfer_log: true,
            command_log: true,
        });
        let sid = SessionId(7);
        // 主机名与地址中含换行与竖线：写入时必须转义，不能伪造新日志行/新字段。
        log.register_session(
            sid,
            "evil\nHOST | fakehost".into(),
            "10.0.0.1\nEVIL:22".into(),
            false,
        );
        log.log_transfer(sid, "UPLOAD|INJ\nLINE", "/a|b", "/c\nd");
        log.log_input(sid, b"echo hi\r");
        log.log_output(sid, b"output");
        log.log_server_change(sid, "act|ion\nx", "det\nail|y");

        let cmd_path = log.log_dir().join("commands.log");
        let tr_path = log.log_dir().join("transfers.log");
        let cmd = std::fs::read_to_string(&cmd_path).unwrap();
        let tr = std::fs::read_to_string(&tr_path).unwrap();
        // 任何注入换行都变为字面量 "\\n"，不会产生额外的物理行。
        assert!(!tr.contains("\nEVIL"));
        assert!(!tr.contains("HOST | fakehost"));
        assert!(tr.contains("evil\\nHOST \\| fakehost"), "{tr}");
        assert!(tr.contains("10.0.0.1\\nEVIL"), "{tr}");
        assert!(tr.contains("UPLOAD\\|INJ\\nLINE"), "{tr}");
        assert_eq!(tr.lines().count(), 1, "{tr}");
        // commands.log 共 3 行（CMD / OUT / SERVER-CHANGE），每行都以 sid=7 结尾。
        assert_eq!(cmd.lines().count(), 3, "{cmd}");
        for line in cmd.lines() {
            assert!(line.ends_with(" | sid=7"), "{line}");
            assert!(line.contains("evil\\nHOST \\| fakehost"), "{line}");
            assert!(line.contains("10.0.0.1\\nEVIL"), "{line}");
        }
        assert!(cmd.contains("act\\|ion\\nx"), "{cmd}");
        assert!(cmd.contains("det\\nail\\|y"), "{cmd}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_file_streams_large_file_over_64mib() {
        use std::io::{Seek, SeekFrom};
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "jsh-audit-big-{}-{stamp}.log",
            std::process::id()
        ));
        {
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(b"keep-line\n").unwrap();
            // 稀疏地跳到 64 MiB 之后，再写一条包含目标 sid 的长行。
            f.seek(SeekFrom::Start(64 * 1024 * 1024 + 4096)).unwrap();
            f.write_all(b" | sid=1\n").unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() > 64 * 1024 * 1024);
        let removed = purge_file(&path, " | sid=1").expect("大文件必须可流式清理");
        assert_eq!(removed, 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep-line\n");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn finish_session_failure_preserves_retry_index_and_blocks_late_writes() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-audit-retry-{}-{stamp}",
            std::process::id()
        ));
        let log = AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings {
            enabled: true,
            transfer_log: true,
            command_log: true,
        });
        log.configure_cleanup(&CleanupSettings {
            enabled: true,
            purge_audit: true,
            ..Default::default()
        });
        let sid = SessionId(123);
        log.register_session(sid, "host".into(), "10.0.0.123:22".into(), false);
        log.log_output(sid, b"first");
        let path = log.log_dir().join("commands.log");
        assert!(path.is_file());
        // 用同名目录替代日志文件，强制清理失败。
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let err = log
            .finish_session_checked(sid)
            .expect_err("清理失败必须显式返回错误");
        assert!(!err.is_empty());
        assert!(log.is_closed(sid));
        assert!(
            log.files
                .lock()
                .unwrap()
                .get(&sid)
                .is_some_and(|files| files.contains(&path)),
            "失败后必须保留文件索引以便重试"
        );
        // 关闭后的迟到写入仍被丢弃，且不重新登记文件。
        log.write_line(sid, "commands.log", "late line");
        assert!(std::fs::read_dir(&path)
            .map(|mut it| it.next().is_none())
            .unwrap_or(true));
        // 恢复文件后重试清理成功。
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, format!("old | sid={}\n", sid.get())).unwrap();
        let removed = log.purge_session(sid).expect("重试清理应成功");
        assert_eq!(removed, 1);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn late_write_after_finish_is_dropped_under_io_lock() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-audit-late-race-{}-{stamp}",
            std::process::id()
        ));
        let log = AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings {
            enabled: true,
            transfer_log: true,
            command_log: true,
        });
        log.configure_cleanup(&CleanupSettings {
            enabled: true,
            purge_audit: true,
            ..Default::default()
        });
        let sid = SessionId(321);
        log.register_session(sid, "host".into(), "10.0.0.1:22".into(), false);
        log.log_output(sid, b"before");
        log.finish_session(sid);
        let path = log.log_dir().join("commands.log");
        // 模拟“检查 closed 通过后、写锁前”被关闭清理的迟到线程：write_line 内部
        // 在 io_lock 下复查 closed，必须丢弃且不得把 closed 会话重新登记回索引。
        log.write_line(sid, "commands.log", "late-after-close");
        assert!(!path.exists(), "迟到写入不得重建已清理日志文件");
        assert!(log.files.lock().unwrap().get(&sid).is_none());
        assert!(!std::fs::read_to_string(log.dir().join("commands.log"))
            .unwrap_or_default()
            .contains("late-after-close"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn audit_dirs_and_files_are_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-audit-perm-{}-{stamp}",
            std::process::id()
        ));
        let log = AuditLogger::new(dir.clone());
        log.configure(&LoggingSettings {
            enabled: true,
            transfer_log: true,
            command_log: true,
        });
        let sid = SessionId(3);
        log.register_session(sid, "host".into(), "10.0.0.3:22".into(), false);
        log.log_output(sid, b"hello");
        let file = log.log_dir().join("commands.log");
        assert!(file.exists());
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(log.log_dir())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        // 清理 sid3 后会重写保留 sid4 行：重写后的临时替换文件仍须保持 0600。
        let sid2 = SessionId(4);
        log.register_session(sid2, "host".into(), "10.0.0.4:22".into(), false);
        log.log_input(sid2, b"echo keep2\r");
        // sid3 有 OUT + CMD 两行。
        assert_eq!(log.purge_session(sid).unwrap(), 2);
        assert!(file.exists());
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
