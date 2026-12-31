//! Wayland 剪贴板：`text/uri-list`（文件）与 text（文本），基于 `wl-clipboard-rs`。
//!
//! 所有权 / 生命周期：`copy::Options::copy` 默认在后台线程持有 `wl_data_source`
//! 并持续响应粘贴请求，直到下一次复制替换它（`foreground()` 才会阻塞调用方）。
//! 因此这里不设置 `foreground`，写入返回后数据仍然有效；进程退出时剪贴板内容
//! 随数据源一起消失，这是 Wayland 剪贴板的正常语义（需要持久化时由剪贴板管理器负责）。
//!
//! 依赖合成器的 data-control 协议（wlr-data-control 或 ext-data-control）。
//! GNOME 等不提供该协议的会话会失败，`linux` 模块在 `DISPLAY` 存在时回退到 XWayland/X11。

use std::io::Read;

use wl_clipboard_rs::copy::{MimeType as CopyMimeType, Options, Source};
use wl_clipboard_rs::paste::{
    get_contents, ClipboardType, Error as PasteError, MimeType as PasteMimeType, Seat,
};

use crate::{build_uri_list, normalize_paths, parse_uri_list, PathFlavor};

const URI_LIST: &str = "text/uri-list";
/// 单次剪贴板读取上限，防止异常剪贴板所有者无限输出导致 OOM。
const MAX_CLIPBOARD_BYTES: u64 = 16 * 1024 * 1024;

/// 读取指定 MIME；剪贴板为空或没有该类型时视为“没有内容”，不算错误。
fn read_mime(mime: PasteMimeType<'_>) -> Result<Option<String>, String> {
    match get_contents(ClipboardType::Regular, Seat::Unspecified, mime) {
        Ok((pipe, _mime)) => {
            let mut bytes = Vec::new();
            pipe.take(MAX_CLIPBOARD_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("读取 Wayland 剪贴板数据失败: {e}"))?;
            if bytes.len() as u64 > MAX_CLIPBOARD_BYTES {
                return Err(format!(
                    "Wayland 剪贴板内容超过上限（{} MB），已拒绝读取",
                    MAX_CLIPBOARD_BYTES / (1024 * 1024)
                ));
            }
            Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
        }
        Err(PasteError::ClipboardEmpty | PasteError::NoMimeType) => Ok(None),
        Err(e) => Err(format!("读取 Wayland 剪贴板失败: {e}")),
    }
}

fn write_mime(data: Vec<u8>, mime: CopyMimeType) -> Result<(), String> {
    Options::new()
        .copy(Source::Bytes(data.into()), mime)
        .map_err(|e| format!("写入 Wayland 剪贴板失败: {e}"))
}

pub fn read_files() -> Result<Vec<String>, String> {
    match read_mime(PasteMimeType::Specific(URI_LIST))? {
        Some(text) => Ok(parse_uri_list(&text, PathFlavor::Unix)),
        None => Ok(Vec::new()),
    }
}

pub fn write_files(paths: &[String]) -> Result<usize, String> {
    let files = normalize_paths(paths.iter().cloned());
    if files.is_empty() {
        return Err("没有可写入剪贴板的文件路径（路径不存在或为空）".into());
    }
    let data = build_uri_list(&files, PathFlavor::Unix);
    write_mime(
        data.into_bytes(),
        CopyMimeType::Specific(URI_LIST.to_string()),
    )?;
    Ok(files.len())
}

pub fn read_text() -> Result<Option<String>, String> {
    read_mime(PasteMimeType::Text)
}

pub fn write_text(text: &str) -> Result<(), String> {
    write_mime(text.as_bytes().to_vec(), CopyMimeType::Text)
}
