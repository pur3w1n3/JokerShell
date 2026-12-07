//! X11 剪贴板：`text/uri-list`（文件）与 UTF8_STRING（文本）。
//!
//! 所有权：`x11-clipboard` 内部有一个后台线程持有 CLIPBOARD selection 并响应
//! SelectionRequest（支持 INCR 大对象）。它随 [`Clipboard`] 的 drop 结束，因此把
//! Clipboard 存进进程级 `OnceLock`，保证写入后数据不会立刻失效。
//! 读取使用独立的 getter 连接，不会与所有者线程互相等待。

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use x11_clipboard::Clipboard;

use crate::{build_uri_list, normalize_paths, parse_uri_list, PathFlavor};

const URI_LIST: &str = "text/uri-list";
/// 读取超时：所有者无响应时不要无限阻塞 Tauri 命令。
const READ_TIMEOUT: Duration = Duration::from_millis(1500);

/// 进程级单例：Clipboard 活着，X11 selection 的所有权才活着。
fn clipboard_cell() -> &'static Mutex<Option<Clipboard>> {
    static CELL: OnceLock<Mutex<Option<Clipboard>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

fn display_hint() -> String {
    std::env::var("DISPLAY").unwrap_or_else(|_| "<未设置>".to_string())
}

fn with_clipboard<T>(f: impl FnOnce(&Clipboard) -> Result<T, String>) -> Result<T, String> {
    let cell = clipboard_cell();
    let mut guard = cell
        .lock()
        .map_err(|_| "X11 剪贴板状态锁已损坏".to_string())?;
    if guard.is_none() {
        let clipboard = Clipboard::new()
            .map_err(|e| format!("连接 X11 剪贴板失败（DISPLAY={}）: {e}", display_hint()))?;
        *guard = Some(clipboard);
    }
    f(guard.as_ref().expect("剪贴板刚初始化"))
}

fn clipboard_atom(clipboard: &Clipboard, name: &str) -> Result<u32, String> {
    clipboard
        .getter
        .get_atom(name)
        .map_err(|e| format!("解析 X11 剪贴板原子 {name} 失败: {e}"))
}

/// 读取指定 target；没有内容（所有者拒绝或剪贴板为空）返回空字节。
fn load_target(target: u32) -> Result<Vec<u8>, String> {
    with_clipboard(|clipboard| {
        let selection = clipboard.getter.atoms.clipboard;
        let property = clipboard.getter.atoms.property;
        match clipboard.load(selection, target, property, READ_TIMEOUT) {
            Ok(bytes) => Ok(bytes),
            Err(x11_clipboard::error::Error::UnexpectedType(_)) => Ok(Vec::new()),
            Err(x11_clipboard::error::Error::Timeout) => {
                Err("读取 X11 剪贴板超时：所有者没有响应（可能已挂起或剪贴板被占用）".to_string())
            }
            Err(e) => Err(format!("读取 X11 剪贴板失败: {e}")),
        }
    })
}

pub fn read_files() -> Result<Vec<String>, String> {
    let target = with_clipboard(|clipboard| clipboard_atom(clipboard, URI_LIST))?;
    let bytes = load_target(target)?;
    Ok(parse_uri_list(
        &String::from_utf8_lossy(&bytes),
        PathFlavor::Unix,
    ))
}

pub fn write_files(paths: &[String]) -> Result<usize, String> {
    let files = normalize_paths(paths.iter().cloned());
    if files.is_empty() {
        return Err("没有可写入剪贴板的文件路径（路径不存在或为空）".into());
    }
    let data = build_uri_list(&files, PathFlavor::Unix);
    with_clipboard(|clipboard| {
        let selection = clipboard.getter.atoms.clipboard;
        let target = clipboard_atom(clipboard, URI_LIST)?;
        clipboard
            .store(selection, target, data.as_bytes().to_vec())
            .map_err(|e| format!("写入 X11 文件剪贴板失败: {e}"))
    })?;
    Ok(files.len())
}

pub fn read_text() -> Result<Option<String>, String> {
    let target = with_clipboard(|clipboard| Ok(clipboard.getter.atoms.utf8_string))?;
    let bytes = load_target(target)?;
    if bytes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }
}

pub fn write_text(text: &str) -> Result<(), String> {
    with_clipboard(|clipboard| {
        let selection = clipboard.getter.atoms.clipboard;
        let target = clipboard.getter.atoms.utf8_string;
        clipboard
            .store(selection, target, text.as_bytes().to_vec())
            .map_err(|e| format!("写入 X11 文本剪贴板失败: {e}"))
    })
}
