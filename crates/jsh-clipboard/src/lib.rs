//! 跨平台文件 / 文本剪贴板。
//!
//! | 平台 | 文件列表 | 文本 |
//! |---|---|---|
//! | Windows | CF_HDROP（DROPFILES） | CF_UNICODETEXT |
//! | macOS | NSPasteboard `public.file-url` | `public.utf8-plain-text` |
//! | Linux | `text/uri-list`（Wayland 优先，X11 回退） | UTF8_STRING / text |
//!
//! 纯逻辑（`text/uri-list` 编解码、`file://` URI ↔ 本地路径、去重与校验）不依赖
//! 平台 API，在任何操作系统上都能单测；平台后端按 `cfg` 隔离，Windows 构建不会
//! 引入 macOS / Linux 依赖。
//!
//! 平台专属依赖只在对应目标的 `[target.'cfg(...)'.dependencies]` 中出现：
//! - macOS：`objc2` / `objc2-app-kit` / `objc2-foundation`；
//! - Linux：`x11-clipboard`（X11）与 `wl-clipboard-rs`（Wayland）。

mod paths;
mod uri;

pub use paths::{dedupe_paths, normalize_paths, path_key};
pub use uri::{
    build_uri_list, file_uri_to_path, parse_uri_list, path_to_file_uri, percent_decode,
    percent_encode, validate_paths, PathFlavor,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

/// 其它平台：明确报错，不静默失败。
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod platform {
    fn unsupported(what: &str) -> String {
        format!("当前平台暂不支持{what}（已支持 Windows / macOS / Linux）")
    }

    pub fn read_files() -> Result<Vec<String>, String> {
        Err(unsupported("读取文件剪贴板"))
    }

    pub fn write_files(_paths: &[String]) -> Result<usize, String> {
        Err(unsupported("写入文件剪贴板"))
    }

    pub fn read_text() -> Result<Option<String>, String> {
        Err(unsupported("读取文本剪贴板"))
    }

    pub fn write_text(_text: &str) -> Result<(), String> {
        Err(unsupported("写入文本剪贴板"))
    }
}

/// 读取本机剪贴板文件列表（无文件返回空列表）。
pub fn read_files() -> Result<Vec<String>, String> {
    platform::read_files()
}

/// 写入本机剪贴板文件列表；返回实际写入（存在且去重后）的文件数。
pub fn write_files(paths: &[String]) -> Result<usize, String> {
    platform::write_files(paths)
}

/// 读取本机剪贴板文本；无文本返回 `None`。
pub fn read_text() -> Result<Option<String>, String> {
    platform::read_text()
}

/// 写入本机剪贴板文本。
pub fn write_text(text: &str) -> Result<(), String> {
    platform::write_text(text)
}

/// 发起系统原生文件拖出（Windows OLE `DoDragDrop`；其它平台暂返回不支持错误）。
pub fn start_file_drag(paths: &[String]) -> Result<bool, String> {
    #[cfg(windows)]
    {
        windows::start_file_drag(paths)
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        Err("当前平台暂不支持原生窗口文件拖出，请直接按 Ctrl+V 粘贴".into())
    }
}

/// 检查鼠标左键当前是否处于按下状态（仅 Windows 支持，用于判断远端拖出是否仍在进行）。
pub fn is_left_mouse_button_down() -> bool {
    #[cfg(windows)]
    {
        windows::is_left_mouse_button_down()
    }
    #[cfg(not(windows))]
    {
        false
    }
}
