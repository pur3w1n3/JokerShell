//! 全局日志：文件（按等级分类）+ 可选控制台输出。
//!
//! - 默认级别为 ERROR，可用环境变量 `JSH_LOG_LEVEL` 覆盖：
//!   `off|error|warn|info|debug|trace`。
//! - 所有日志写入 `<data_dir>/logs/jokershell-<日期>.log`，ERROR 额外单独写入
//!   `<data_dir>/logs/error-<日期>.log`，便于崩溃后定位。
//! - Windows 上启动时自动尝试 `AttachConsole(ATTACH_PARENT_PROCESS)`：
//!   从 cmd/PowerShell 启动时日志直接打印到该控制台；双击启动时无父控制台，
//!   不弹窗、不影响 GUI。

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex};

use tracing::Level;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer as _;

/// 解析日志级别，非法值回退为 ERROR。
pub fn parse_level(value: Option<&str>) -> Level {
    match value
        .unwrap_or("error")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "off" => Level::ERROR, // off 用 LevelFilter::OFF 单独处理，见 init
        "warn" | "warning" => Level::WARN,
        "info" => Level::INFO,
        "debug" => Level::DEBUG,
        "trace" => Level::TRACE,
        _ => Level::ERROR,
    }
}

fn is_off(value: Option<&str>) -> bool {
    matches!(
        value.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("off")
    )
}

#[cfg(windows)]
fn attach_parent_console() {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_uint, c_void};

    const ATTACH_PARENT_PROCESS: c_uint = u32::MAX;
    const STD_ERROR_HANDLE: i32 = -12;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const FILE_TYPE_DISK: u32 = 1;
    const FILE_TYPE_PIPE: u32 = 3;

    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(dwProcessId: c_uint) -> i32;
        fn GetStdHandle(n_std_handle: i32) -> *mut c_void;
        fn GetFileType(h_handle: *mut c_void) -> u32;
        fn CreateFileA(
            lp_file_name: *const c_char,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn SetStdHandle(n_std_handle: i32, h_handle: *mut c_void) -> i32;
    }

    unsafe {
        // stderr 已被重定向到文件/管道时（例如 `app.exe 2> log.txt`），不要覆盖它。
        let current = GetStdHandle(STD_ERROR_HANDLE);
        let file_type = GetFileType(current);
        if file_type == FILE_TYPE_DISK || file_type == FILE_TYPE_PIPE {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return; // 无父控制台（双击启动）：静默忽略
        }
        let name = CString::new("CONOUT$").unwrap();
        let handle = CreateFileA(
            name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if handle as isize != -1 {
            SetStdHandle(STD_ERROR_HANDLE, handle);
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

/// 共享文件句柄的 writer（配合两层 filter 分别写主日志 / error 日志）。
#[derive(Clone)]
struct SharedFile(Arc<Mutex<File>>);

struct FileGuard(Arc<Mutex<File>>);

impl io::Write for FileGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut f = self
            .0
            .lock()
            .map_err(|_| io::Error::other("日志锁被占用"))?;
        f.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // 不能用 unwrap()：锁若被污染（上一轮 panic 发生在持锁期间），
        // 这里再 panic 会让 panic hook 递归调用、直接栈溢出。
        match self.0.try_lock() {
            Ok(mut f) => f.flush(),
            Err(_) => Ok(()), // 锁竞争/污染时跳过 flush，绝不 panic
        }
    }
}

impl<'a> MakeWriter<'a> for SharedFile {
    type Writer = FileGuard;

    fn make_writer(&'a self) -> Self::Writer {
        FileGuard(self.0.clone())
    }
}

/// 创建目录并在 Unix 上收紧为 0700（日志/审计等私有目录）。
/// 供 service 初始化数据目录/日志目录复用；忽略已存在目录的既有内容。
pub fn secure_dir_all(path: &Path) -> io::Result<()> {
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

/// 追加打开文件：Unix 上创建瞬间即 0600，打开后也收紧已存在文件的权限。
fn append_options() -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

#[cfg(unix)]
fn enforce_file_0600(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn enforce_file_0600(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn open_append(path: &Path) -> io::Result<File> {
    let file = append_options().open(path)?;
    enforce_file_0600(path)?;
    Ok(file)
}

/// panic hook 专用的 error 日志路径（构造失败返回 None，hook 里静默跳过）。
fn error_file_path_for_hook(log_dir: &Path, date: &str) -> Option<std::path::PathBuf> {
    let p = log_dir.join(format!("error-{date}.log"));
    if p.exists() || append_options().open(&p).is_ok() {
        let _ = enforce_file_0600(&p);
        Some(p)
    } else {
        None
    }
}

/// 初始化全局日志。返回实际生效的级别过滤值。
pub fn init(data_dir: &Path) -> LevelFilter {
    attach_parent_console();

    let raw = std::env::var("JSH_LOG_LEVEL").ok();
    let level = parse_level(raw.as_deref());
    let filter = if is_off(raw.as_deref()) {
        LevelFilter::OFF
    } else {
        LevelFilter::from_level(level)
    };

    let log_dir = data_dir.join("logs");
    let _ = secure_dir_all(&log_dir);
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    // 日志文件打不开时降级到 stderr-only，不要在初始化阶段 panic。
    let main_file = open_append(&log_dir.join(format!("jokershell-{date}.log")))
        .or_else(|_| open_append(&log_dir.join("jokershell.log")));
    let error_file = open_append(&log_dir.join(format!("error-{date}.log")))
        .or_else(|_| open_append(&log_dir.join("error.log")));

    // 根据文件是否成功打开来装配 layer，绝不在初始化时 panic。
    let registry = tracing_subscriber::registry().with(filter);
    if let (Ok(main_file), Ok(error_file)) = (main_file, error_file) {
        let _ = registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(SharedFile(Arc::new(Mutex::new(main_file))))
                    .with_ansi(false)
                    .with_target(true),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(SharedFile(Arc::new(Mutex::new(error_file))))
                    .with_ansi(false)
                    .with_target(true)
                    .with_filter(LevelFilter::ERROR),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .with_ansi(false)
                    .with_target(true),
            )
            .try_init();
    } else {
        let _ = registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .with_ansi(false)
                    .with_target(true),
            )
            .try_init();
    }

    // 捕获 panic：闪退时即使控制台没开也能从 error-*.log 找到原因。
    // 关键：绝不能在这里调用 tracing::error! —— 日志层用的是 Mutex<File>，
    // 若锁被上一轮 panic 污染，tracing 写入会再次 panic → 再次进入 hook →
    // 无限递归 → STATUS_STACK_OVERFLOW（0xC00000FD）。这是之前多次诡异闪退的根因。
    // 这里只做「无锁、无 tracing、不 panic」的最简处理：直接同步写 error 文件 + stderr。
    let panic_log_path = error_file_path_for_hook(&log_dir, &date);
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<String>()
            .map(|s| s.as_str())
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("未知 panic");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "?".to_string());
        let line = format!(
            "{} JokerShell panic at {}: {}\n",
            chrono::Local::now().to_rfc3339(),
            location,
            message
        );
        // 直接写文件，不经过任何锁/tracing；失败也静默，绝不 panic。
        if let Some(p) = &panic_log_path {
            if let Ok(mut f) = append_options().open(p) {
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
            }
        }
        eprint!("{}", line);
    }));

    filter
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-logging-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn secure_dir_all_creates_private_dir() {
        let dir = temp_dir("secure");
        let nested = dir.join("a").join("logs");
        secure_dir_all(&nested).unwrap();
        assert!(nested.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&nested)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_append_enforces_private_file_mode() {
        let dir = temp_dir("append");
        let path = dir.join("test.log");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&path, b"existing\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let mut f = open_append(&path).unwrap();
        f.write_all(b"line\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "既有日志文件权限应被收紧为 0600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
