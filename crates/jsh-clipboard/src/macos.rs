//! macOS：NSPasteboard。
//!
//! - 文件列表：读取 `public.file-url` 字符串（每项一个 file URL），写入时
//!   `clearContents` + `writeObjects`（NSURL 数组，系统据此生成文件列表）；
//! - 文本：`public.utf8-plain-text`（NSPasteboardTypeString）。
//!
//! 只在本机 macOS 上真机验证；Windows 开发机只能做 cfg 隔离与静态检查。

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardTypeString, NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSString, NSURL};

use crate::{dedupe_paths, file_uri_to_path, normalize_paths, PathFlavor};

/// UTI 常量是 extern static：地址由 AppKit 提供且在进程内恒定，
/// 访问需要 unsafe（Rust 2024 的 extern static 规则）。
fn file_url_type() -> &'static objc2_app_kit::NSPasteboardType {
    // SAFETY: NSPasteboardTypeFileURL 由 AppKit 初始化的静态字符串指针，
    // 只读且生命周期为整个进程。
    unsafe { NSPasteboardTypeFileURL }
}

fn string_type() -> &'static objc2_app_kit::NSPasteboardType {
    // SAFETY: 同上，NSPasteboardTypeString 是 AppKit 的只读静态常量。
    unsafe { NSPasteboardTypeString }
}

pub fn read_files() -> Result<Vec<String>, String> {
    autoreleasepool(|_| {
        let pasteboard = NSPasteboard::generalPasteboard();
        let Some(items) = pasteboard.pasteboardItems() else {
            return Ok(Vec::new());
        };
        let mut paths = Vec::new();
        for item in items.iter() {
            // 只要 file URL；字符串形式的 URL 交给统一解析器过滤/解码/去重。
            if let Some(url) = item.stringForType(file_url_type()) {
                if let Some(path) = file_uri_to_path(&url.to_string(), PathFlavor::Unix) {
                    paths.push(path);
                }
            }
        }
        Ok(dedupe_paths(paths, false))
    })
}

/// 用 `clearContents` + `writeObjects` 写入一组剪贴板对象。
///
/// `writeObjects` 是 AppKit 的现代写入口：它同时完成类型声明与数据持有，
/// 避免 `clearContents` 之后直接 `setString:forType:` 在部分系统版本上失败。
fn write_objects(objects: &[&ProtocolObject<dyn NSPasteboardWriting>]) -> Result<(), String> {
    let array = NSArray::from_slice(objects);
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    if !pasteboard.writeObjects(&array) {
        return Err("写入 macOS 剪贴板失败（writeObjects 返回 false）".into());
    }
    Ok(())
}

pub fn write_files(paths: &[String]) -> Result<usize, String> {
    let files = normalize_paths(paths.iter().cloned());
    if files.is_empty() {
        return Err("没有可写入剪贴板的文件路径（路径不存在或为空）".into());
    }
    autoreleasepool(|_| {
        let urls: Vec<Retained<NSURL>> = files
            .iter()
            .map(|path| NSURL::fileURLWithPath(&NSString::from_str(path)))
            .collect();
        // NSURL 在 AppKit 里遵循 NSPasteboardWriting；ProtocolObject 只做协议视图，
        // 不改变对象本身的所有权。
        let objects: Vec<&ProtocolObject<dyn NSPasteboardWriting>> = urls
            .iter()
            .map(|url| ProtocolObject::from_ref(&**url))
            .collect();
        write_objects(&objects)?;
        Ok(files.len())
    })
}

pub fn read_text() -> Result<Option<String>, String> {
    autoreleasepool(|_| {
        let pasteboard = NSPasteboard::generalPasteboard();
        Ok(pasteboard
            .stringForType(string_type())
            .map(|text| text.to_string()))
    })
}

pub fn write_text(text: &str) -> Result<(), String> {
    autoreleasepool(|_| {
        let string = NSString::from_str(text);
        write_objects(&[ProtocolObject::from_ref(&*string)])
    })
}
