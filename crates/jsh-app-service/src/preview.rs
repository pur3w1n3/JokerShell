//! 内置多模态文件查看器与嵌套压缩包解析器（本地 / SFTP / FTP / SMB 统一支持）：
//! - 图片预览（PNG / JPEG / GIF / WebP / BMP / ICO / AVIF / SVG）
//! - 压缩包与任意层级嵌套压缩包查看（ZIP / JAR / WAR / APK / WHL / NUPKG / VSIX / DOCX / XLSX / PPTX / TAR / TAR.GZ / TGZ / GZ）
//! - 文本/代码编辑与渲染
//! - 未知二进制文件的十六进制 + ASCII 视图

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use flate2::read::{DeflateDecoder, GzDecoder};
use jsh_core::FileSystem;

use crate::commands::validate_local_path;
use crate::state::AppState;

const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_NESTED_DEPTH: usize = 6;
const MAX_ARCHIVE_ENTRIES: usize = 2000;
const MAX_HEX_PREVIEW_BYTES: usize = 32 * 1024;
/// 大文件按需分段预览：只读取首尾各 128 KB，无需下载完整文件即可秒开 GB 级日志/文本。
const LARGE_PREVIEW_WINDOW: usize = 128 * 1024;
/// 超过 512 KB 的 ZIP/JAR/APK 优先走远程 Range 读取尾部 EOCD + 中央目录，无需下载整包。
const ZIP_RANGE_THRESHOLD: u64 = 512 * 1024;
const MAX_ZIP_CD_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEntryDto {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub compressed_size: u64,
    pub is_archive: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInspectDto {
    /// "text" | "image" | "archive" | "hex"
    pub kind: String,
    pub size: u64,
    pub mime: String,
    pub editable: bool,
    /// 文本源码（kind == "text"）或十六进制视图（kind == "hex"）
    pub content: String,
    /// 图片 data URL（kind == "image"）
    pub data_url: Option<String>,
    /// 压缩包格式标识（ZIP / TAR / TAR.GZ / GZIP）
    pub archive_format: Option<String>,
    /// 压缩包条目列表
    pub entries: Vec<ArchiveEntryDto>,
    /// 内容或条目是否已截断
    pub truncated: bool,
}

pub async fn inspect_file(
    state: &AppState,
    kind: String,
    sid: String,
    path: String,
    nested_path: Option<Vec<String>>,
) -> Result<FileInspectDto, String> {
    let nested = nested_path.unwrap_or_default();
    if nested.len() > MAX_NESTED_DEPTH {
        return Err(format!(
            "压缩包嵌套层级过深（最多支持 {MAX_NESTED_DEPTH} 层）"
        ));
    }

    let outer_name = file_basename(&path);

    // 优先走按需 Range 读取（支持 Local 与 SFTP）：
    // 1) > 512 KB 的 ZIP/JAR/WAR/APK：仅读取尾部 EOCD + 中央目录即可秒列全部条目，
    //    点击内部单文件时也仅按偏移读取该条目压缩区，无需下载整包；
    // 2) > 4 MB 的文本/日志/二进制文件：不再报错拒绝，文本只读首尾各 128 KB 分段预览，
    //    二进制只读前 32 KB 即时进入 HEX 视图。
    if let Some(source) = open_range_source(state, &kind, &sid, &path).await? {
        if let Ok(file_size) = source.size().await {
            if is_zip_like_ext(&outer_name)
                && file_size > ZIP_RANGE_THRESHOLD
                && nested.len() <= 1
            {
                if let Some(dto) =
                    try_inspect_zip_range(&source, file_size, &outer_name, &nested).await
                {
                    return Ok(dto);
                }
            }
            if nested.is_empty()
                && !is_archive_ext(&outer_name)
                && detect_image_mime_by_ext(&outer_name).is_none()
                && file_size > MAX_TEXT_BYTES
            {
                return inspect_large_range(&source, file_size).await;
            }
        }
    }

    let max_bytes = max_bytes_for_name(&path, !nested.is_empty());
    let raw = load_raw_bytes(&state, &kind, &sid, &path, max_bytes).await?;

    if nested.is_empty() {
        return inspect_bytes(&raw, &outer_name, true);
    }

    let (current_bytes, current_name) = resolve_nested_bytes(&raw, &outer_name, &nested)?;
    inspect_bytes(&current_bytes, &current_name, false)
}

enum RangeSource {
    Local(String),
    Sftp {
        fs: Arc<dyn FileSystem>,
        path: String,
    },
}

async fn open_range_source(
    state: &AppState,
    kind: &str,
    sid: &str,
    path: &str,
) -> Result<Option<RangeSource>, String> {
    match kind {
        "local" => {
            validate_local_path(path)?;
            Ok(Some(RangeSource::Local(path.to_string())))
        }
        "ftp" | "smb" => Ok(None),
        _ => {
            let Ok(sid_num) = sid.parse::<u64>().map(jsh_core::SessionId) else {
                return Ok(None);
            };
            if state.smb_sessions.contains_key(&sid_num) {
                return Ok(None);
            }
            // 容器会话使用容器文件通道（整文件读取有上限），不走 Range/SFTP。
            if state.runtime.is_container_session(sid_num) {
                return Ok(None);
            }
            Ok(state
                .runtime
                .ensure_sftp(sid_num)
                .await
                .map(|fs| RangeSource::Sftp {
                    fs,
                    path: path.to_string(),
                }))
        }
    }
}

impl RangeSource {
    async fn size(&self) -> Result<u64, String> {
        match self {
            RangeSource::Local(p) => std::fs::metadata(p)
                .map(|m| m.len())
                .map_err(|e| format!("读取文件信息失败: {e}")),
            RangeSource::Sftp { fs, path } => fs
                .stat(path)
                .await
                .map(|m| m.size)
                .map_err(|e| e.to_string()),
        }
    }

    async fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        match self {
            RangeSource::Local(p) => {
                let mut f =
                    std::fs::File::open(p).map_err(|e| format!("打开本地文件失败: {e}"))?;
                f.seek(SeekFrom::Start(offset))
                    .map_err(|e| format!("定位本地文件失败: {e}"))?;
                let mut buf = Vec::with_capacity(len);
                f.take(len as u64)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("读取本地文件失败: {e}"))?;
                Ok(buf)
            }
            RangeSource::Sftp { fs, path } => {
                const CHUNK: usize = 256 * 1024;
                let mut out = Vec::with_capacity(len.min(1024 * 1024));
                let mut cur = offset;
                let mut remaining = len;
                while remaining > 0 {
                    let want = remaining.min(CHUNK);
                    let chunk = fs
                        .read(path, cur, want)
                        .await
                        .map_err(|e| e.to_string())?;
                    if chunk.is_empty() {
                        break;
                    }
                    cur += chunk.len() as u64;
                    remaining = remaining.saturating_sub(chunk.len());
                    out.extend_from_slice(&chunk);
                }
                Ok(out)
            }
        }
    }
}

/// 大文件（> 4 MB）按需分段预览：二进制仅读前 32 KB 进 HEX；文本仅读首尾各 128 KB 拼接省略分隔线。
async fn inspect_large_range(
    source: &RangeSource,
    file_size: u64,
) -> Result<FileInspectDto, String> {
    let head = source.read_range(0, LARGE_PREVIEW_WINDOW).await?;
    let is_binary = head.iter().take(8192).any(|&b| b == 0);
    if is_binary {
        let slice = &head[..head.len().min(MAX_HEX_PREVIEW_BYTES)];
        return Ok(FileInspectDto {
            kind: "hex".to_string(),
            size: file_size,
            mime: "application/octet-stream".to_string(),
            editable: false,
            content: format_hex_dump(slice),
            data_url: None,
            archive_format: None,
            entries: Vec::new(),
            truncated: true,
        });
    }
    let tail_offset = file_size.saturating_sub(LARGE_PREVIEW_WINDOW as u64);
    let tail = if tail_offset > head.len() as u64 {
        source.read_range(tail_offset, LARGE_PREVIEW_WINDOW).await?
    } else {
        Vec::new()
    };
    let head_str = String::from_utf8_lossy(&head);
    // 尽量在换行处截齐，避免头部末尾与尾部开头出现半截乱码行。
    let head_clean = head_str
        .rfind('\n')
        .map(|i| &head_str[..i])
        .unwrap_or(&head_str);
    let content = if tail.is_empty() {
        head_clean.to_string()
    } else {
        let tail_str = String::from_utf8_lossy(&tail);
        let tail_clean = tail_str
            .find('\n')
            .map(|i| &tail_str[i + 1..])
            .unwrap_or(&tail_str);
        let skipped_bytes = file_size.saturating_sub((head.len() + tail.len()) as u64);
        let skipped_mb = skipped_bytes as f64 / 1048576.0;
        let total_mb = file_size as f64 / 1048576.0;
        format!(
            "{head_clean}\n\n────────── 已省略中间 {skipped_mb:.1} MB（文件总大小 {total_mb:.1} MB；大文件只读首尾分段预览，完整内容请下载） ──────────\n\n{tail_clean}"
        )
    };
    Ok(FileInspectDto {
        kind: "text".to_string(),
        size: file_size,
        mime: "text/plain".to_string(),
        editable: false,
        content,
        data_url: None,
        archive_format: None,
        entries: Vec::new(),
        truncated: true,
    })
}

fn is_zip_like_ext(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".zip", ".jar", ".war", ".ear", ".apk", ".ipa", ".whl", ".nupkg", ".vsix", ".epub", ".xpi",
        ".docx", ".xlsx", ".pptx",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// 远程/本地按需 Range 解析 ZIP/JAR：只读尾部 EOCD + 中央目录，不下载整包。
async fn try_inspect_zip_range(
    source: &RangeSource,
    file_size: u64,
    _outer_name: &str,
    nested: &[String],
) -> Option<FileInspectDto> {
    let tail_len = (file_size.min(65557)) as usize;
    let tail_offset = file_size - tail_len as u64;
    let tail = source.read_range(tail_offset, tail_len).await.ok()?;
    let (cd_offset, cd_size) = find_zip_eocd(&tail)?;
    // ZIP64 哨兵值（0xFFFF_FFFF）或超大中央目录回退到常规路径。
    if cd_offset == u32::MAX as u64
        || cd_size == u32::MAX as u64
        || cd_size == 0
        || cd_size > MAX_ZIP_CD_BYTES
        || cd_offset.saturating_add(cd_size) > file_size
    {
        return None;
    }
    let cd_bytes = source.read_range(cd_offset, cd_size as usize).await.ok()?;
    let records = parse_zip_cd_slice(&cd_bytes);
    if records.is_empty() {
        return None;
    }

    if nested.is_empty() {
        let truncated = records.len() > MAX_ARCHIVE_ENTRIES;
        let mut entries: Vec<ArchiveEntryDto> = records
            .into_iter()
            .take(MAX_ARCHIVE_ENTRIES)
            .map(|r| {
                let name = file_basename(&r.path);
                ArchiveEntryDto {
                    is_archive: !r.is_dir && is_archive_ext(&name),
                    path: r.path,
                    name,
                    is_dir: r.is_dir,
                    size: r.uncompressed_size,
                    compressed_size: r.compressed_size,
                }
            })
            .collect();
        sort_archive_entries(&mut entries);
        return Some(FileInspectDto {
            kind: "archive".to_string(),
            size: file_size,
            mime: "application/x-archive".to_string(),
            editable: false,
            content: String::new(),
            data_url: None,
            archive_format: Some("ZIP".to_string()),
            entries,
            truncated,
        });
    }

    // 单层条目提取：仅按 local_header_offset + compressed_size 范围读取该条目。
    let want = nested[0].trim_start_matches("./").trim_end_matches('/');
    let rec = records.into_iter().find(|r| r.path == want)?;
    if rec.is_dir || rec.compressed_size > MAX_ARCHIVE_BYTES {
        return None;
    }
    let lh_head = source.read_range(rec.local_header_offset, 30).await.ok()?;
    if lh_head.len() < 30 || &lh_head[0..4] != b"PK\x03\x04" {
        return None;
    }
    let flags = u16_le(&lh_head, 6);
    if flags & 0x0001 != 0 {
        return None;
    }
    let name_len = u16_le(&lh_head, 26) as u64;
    let extra_len = u16_le(&lh_head, 28) as u64;
    let data_start = rec.local_header_offset + 30 + name_len + extra_len;
    let compressed = source
        .read_range(data_start, rec.compressed_size as usize)
        .await
        .ok()?;
    let entry_bytes = decompress_zip_payload(rec.method, &compressed).ok()?;
    let entry_name = file_basename(&rec.path);
    inspect_bytes(&entry_bytes, &entry_name, false).ok()
}

fn max_bytes_for_name(path: &str, has_nested: bool) -> u64 {
    if has_nested || is_archive_ext(path) {
        MAX_ARCHIVE_BYTES
    } else if detect_image_mime_by_ext(path).is_some() {
        MAX_IMAGE_BYTES
    } else {
        MAX_TEXT_BYTES
    }
}

fn file_basename(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

fn too_large_message(len: u64, max_bytes: u64) -> String {
    format!(
        "文件过大（{} MB），超过内置查看器上限（{} MB）",
        len / 1048576,
        max_bytes / 1048576
    )
}

/// 按上限读取本地文件：先看元数据快速拒绝，再用 `take(max+1)` 兜住元数据后被改大的竞态。
fn read_local_file_capped(path: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("读取文件信息失败: {e}"))?;
    if meta.len() > max_bytes {
        return Err(too_large_message(meta.len(), max_bytes));
    }
    let file = std::fs::File::open(path).map_err(|e| format!("读取文件失败: {e}"))?;
    let mut bytes = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取文件失败: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(too_large_message(bytes.len() as u64, max_bytes));
    }
    Ok(bytes)
}

/// 流式接收分块时按上限累计；超出立即返回错误而不是先全量入内存再校验。
fn push_capped_bytes(buf: &mut Vec<u8>, chunk: &[u8], max_bytes: u64) -> Result<(), String> {
    let total = (buf.len() as u64).saturating_add(chunk.len() as u64);
    if total > max_bytes {
        return Err(too_large_message(total, max_bytes));
    }
    buf.extend_from_slice(chunk);
    Ok(())
}

async fn load_raw_bytes(
    state: &AppState,
    kind: &str,
    sid: &str,
    path: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    match kind {
        "local" => {
            validate_local_path(path)?;
            read_local_file_capped(path, max_bytes)
        }
        "ftp" => {
            crate::ftp::ftp_read_raw_bytes(state, sid.to_string(), path.to_string(), max_bytes)
                .await
        }
        "smb" => {
            crate::smb::smb_read_raw_bytes(state, sid.to_string(), path.to_string(), max_bytes)
                .await
        }
        _ => {
            let sid_num = sid
                .parse::<u64>()
                .map(jsh_core::SessionId)
                .map_err(|_| "无效会话")?;
            if state.smb_sessions.contains_key(&sid_num) {
                return crate::smb::smb_read_raw_bytes(
                    state,
                    sid.to_string(),
                    path.to_string(),
                    max_bytes,
                )
                .await;
            }
            if let Some(cfs) = state.runtime.container_fs(sid_num) {
                let meta = cfs.stat(path).await.map_err(|e| e.to_string())?;
                if meta.size > max_bytes {
                    return Err(too_large_message(meta.size, max_bytes));
                }
                let bytes = cfs.read_file(path).await.map_err(|e| e.to_string())?;
                if bytes.len() as u64 > max_bytes {
                    return Err(too_large_message(bytes.len() as u64, max_bytes));
                }
                return Ok(bytes);
            }
            let fs = state
                .runtime
                .ensure_sftp(sid_num)
                .await
                .ok_or("当前会话不支持 SFTP，无法在内置查看器中打开")?;
            let meta = fs.stat(path).await.map_err(|e| e.to_string())?;
            if meta.size > max_bytes {
                return Err(too_large_message(meta.size, max_bytes));
            }
            let mut bytes = Vec::with_capacity(meta.size as usize);
            let mut offset = 0u64;
            loop {
                let chunk = fs
                    .read(path, offset, 256 * 1024)
                    .await
                    .map_err(|e| e.to_string())?;
                if chunk.is_empty() {
                    break;
                }
                push_capped_bytes(&mut bytes, &chunk, max_bytes)?;
                offset += chunk.len() as u64;
            }
            Ok(bytes)
        }
    }
}

fn is_archive_ext(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".zip", ".jar", ".war", ".ear", ".apk", ".ipa", ".whl", ".nupkg", ".vsix", ".epub", ".xpi",
        ".docx", ".xlsx", ".pptx", ".tar", ".tgz", ".tar.gz", ".gz",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn detect_archive_kind(bytes: &[u8], name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        return Some("TAR.GZ");
    }
    if lower.ends_with(".tar") {
        return Some("TAR");
    }
    if lower.ends_with(".gz") {
        return Some("GZIP");
    }
    if [
        ".zip", ".jar", ".war", ".ear", ".apk", ".ipa", ".whl", ".nupkg", ".vsix", ".epub", ".xpi",
        ".docx", ".xlsx", ".pptx",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
    {
        return Some("ZIP");
    }
    // 魔数兜底识别（即便没有扩展名也能解析）
    if bytes.len() >= 4 && (&bytes[0..4] == b"PK\x03\x04" || &bytes[0..4] == b"PK\x05\x06") {
        return Some("ZIP");
    }
    if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        return Some("GZIP");
    }
    if bytes.len() > 265 && &bytes[257..262] == b"ustar" {
        return Some("TAR");
    }
    None
}

fn detect_image_mime_by_ext(name: &str) -> Option<&'static str> {
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" | "jfif" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "avif" => Some("image/avif"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

fn detect_image_mime_by_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 2 && &bytes[0..2] == b"BM" {
        return Some("image/bmp");
    }
    if bytes.len() >= 4 && bytes[0] == 0 && bytes[1] == 0 && bytes[2] == 1 && bytes[3] == 0 {
        return Some("image/x-icon");
    }
    None
}

fn resolve_nested_bytes(
    outer_bytes: &[u8],
    outer_name: &str,
    nested_path: &[String],
) -> Result<(Vec<u8>, String), String> {
    let mut cur_bytes = outer_bytes.to_vec();
    let mut cur_name = outer_name.to_string();
    for entry_path in nested_path {
        let kind = detect_archive_kind(&cur_bytes, &cur_name)
            .ok_or_else(|| format!("「{cur_name}」不是受支持的压缩包格式"))?;
        cur_bytes = extract_archive_entry(&cur_bytes, &cur_name, kind, entry_path)?;
        cur_name = file_basename(entry_path);
    }
    Ok((cur_bytes, cur_name))
}

fn inspect_bytes(bytes: &[u8], name: &str, editable_outer: bool) -> Result<FileInspectDto, String> {
    // 1. 压缩包优先识别（支持 ZIP / JAR / APK / TAR / TAR.GZ / GZ，含嵌套）
    if let Some(fmt) = detect_archive_kind(bytes, name) {
        if let Ok((entries, truncated, actual_fmt)) = list_archive_entries(bytes, name, fmt) {
            return Ok(FileInspectDto {
                kind: "archive".to_string(),
                size: bytes.len() as u64,
                mime: "application/x-archive".to_string(),
                editable: false,
                content: String::new(),
                data_url: None,
                archive_format: Some(actual_fmt.to_string()),
                entries,
                truncated,
            });
        }
    }

    // 2. SVG 同时具备文本源码与矢量图形能力：按 text 返回并标记 mime = image/svg+xml，前端可切换渲染/源码
    let ext_img = detect_image_mime_by_ext(name);
    if ext_img == Some("image/svg+xml") && !bytes.iter().take(8192).any(|&b| b == 0) {
        return Ok(FileInspectDto {
            kind: "text".to_string(),
            size: bytes.len() as u64,
            mime: "image/svg+xml".to_string(),
            editable: editable_outer && bytes.len() as u64 <= MAX_TEXT_BYTES,
            content: String::from_utf8_lossy(bytes).into_owned(),
            data_url: None,
            archive_format: None,
            entries: Vec::new(),
            truncated: false,
        });
    }

    // 3. 位图图片预览（按扩展名或魔数识别）
    if let Some(mime) = ext_img
        .filter(|m| *m != "image/svg+xml")
        .or_else(|| detect_image_mime_by_magic(bytes))
    {
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        return Ok(FileInspectDto {
            kind: "image".to_string(),
            size: bytes.len() as u64,
            mime: mime.to_string(),
            editable: false,
            content: String::new(),
            data_url: Some(format!("data:{mime};base64,{b64}")),
            archive_format: None,
            entries: Vec::new(),
            truncated: false,
        });
    }

    // 4. 文本文件
    let is_binary = bytes.iter().take(8192).any(|&b| b == 0);
    if !is_binary {
        let truncated = bytes.len() as u64 > MAX_TEXT_BYTES;
        let slice = if truncated {
            &bytes[..MAX_TEXT_BYTES as usize]
        } else {
            bytes
        };
        return Ok(FileInspectDto {
            kind: "text".to_string(),
            size: bytes.len() as u64,
            mime: "text/plain".to_string(),
            editable: editable_outer && !truncated,
            content: String::from_utf8_lossy(slice).into_owned(),
            data_url: None,
            archive_format: None,
            entries: Vec::new(),
            truncated,
        });
    }

    // 5. 未知二进制文件 → 十六进制 + ASCII 转储预览
    let truncated = bytes.len() > MAX_HEX_PREVIEW_BYTES;
    let slice = &bytes[..bytes.len().min(MAX_HEX_PREVIEW_BYTES)];
    Ok(FileInspectDto {
        kind: "hex".to_string(),
        size: bytes.len() as u64,
        mime: "application/octet-stream".to_string(),
        editable: false,
        content: format_hex_dump(slice),
        data_url: None,
        archive_format: None,
        entries: Vec::new(),
        truncated,
    })
}

fn format_hex_dump(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 4);
    for (row, chunk) in bytes.chunks(16).enumerate() {
        let offset = row * 16;
        out.push_str(&format!("{offset:08x}  "));
        for i in 0..16 {
            if i == 8 {
                out.push(' ');
            }
            if i < chunk.len() {
                out.push_str(&format!("{:02x} ", chunk[i]));
            } else {
                out.push_str("   ");
            }
        }
        out.push_str(" |");
        for &b in chunk {
            let ch = if (0x20..=0x7e).contains(&b) {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push('|');
        out.push('\n');
    }
    out
}

// ─── 压缩包解析（ZIP / TAR / TAR.GZ / GZIP）────────────────────────────────

fn list_archive_entries(
    bytes: &[u8],
    name: &str,
    fmt: &'static str,
) -> Result<(Vec<ArchiveEntryDto>, bool, &'static str), String> {
    match fmt {
        "ZIP" => {
            let (entries, trunc) = list_zip_entries(bytes)?;
            Ok((entries, trunc, "ZIP"))
        }
        "TAR" => {
            let (entries, trunc) = list_tar_entries(bytes)?;
            Ok((entries, trunc, "TAR"))
        }
        "TAR.GZ" => {
            let decompressed = gunzip_limited(bytes, MAX_ARCHIVE_BYTES)?;
            let (entries, trunc) = list_tar_entries(&decompressed)?;
            Ok((entries, trunc, "TAR.GZ"))
        }
        "GZIP" => {
            let decompressed = gunzip_limited(bytes, MAX_ARCHIVE_BYTES)?;
            // 如果 .gz 解压后本身是 tar 归档（魔数 ustar），自动升级为 TAR.GZ 展示全部条目
            if decompressed.len() > 265 && &decompressed[257..262] == b"ustar" {
                let (entries, trunc) = list_tar_entries(&decompressed)?;
                return Ok((entries, trunc, "TAR.GZ"));
            }
            let inner_name = name
                .strip_suffix(".gz")
                .or_else(|| name.strip_suffix(".GZ"))
                .filter(|s| !s.is_empty())
                .unwrap_or("payload")
                .to_string();
            let entry = ArchiveEntryDto {
                path: inner_name.clone(),
                name: inner_name.clone(),
                is_dir: false,
                size: decompressed.len() as u64,
                compressed_size: bytes.len() as u64,
                is_archive: is_archive_ext(&inner_name),
            };
            Ok((vec![entry], false, "GZIP"))
        }
        _ => Err("不支持的压缩包格式".to_string()),
    }
}

fn extract_archive_entry(
    bytes: &[u8],
    name: &str,
    fmt: &'static str,
    target_path: &str,
) -> Result<Vec<u8>, String> {
    match fmt {
        "ZIP" => extract_zip_entry(bytes, target_path),
        "TAR" => extract_tar_entry(bytes, target_path),
        "TAR.GZ" => {
            let decompressed = gunzip_limited(bytes, MAX_ARCHIVE_BYTES)?;
            extract_tar_entry(&decompressed, target_path)
        }
        "GZIP" => {
            let decompressed = gunzip_limited(bytes, MAX_ARCHIVE_BYTES)?;
            if decompressed.len() > 265 && &decompressed[257..262] == b"ustar" {
                return extract_tar_entry(&decompressed, target_path);
            }
            let _ = name;
            Ok(decompressed)
        }
        _ => Err("不支持的压缩包格式".to_string()),
    }
}

fn gunzip_limited(bytes: &[u8], limit: u64) -> Result<Vec<u8>, String> {
    let mut decoder = GzDecoder::new(Cursor::new(bytes));
    let mut out = Vec::new();
    decoder
        .by_ref()
        .take(limit + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("GZIP 解压失败: {e}"))?;
    if out.len() as u64 > limit {
        return Err(format!(
            "解压后体积超过安全上限（{} MB），已中止读取",
            limit / 1048576
        ));
    }
    Ok(out)
}

fn list_tar_entries(tar_bytes: &[u8]) -> Result<(Vec<ArchiveEntryDto>, bool), String> {
    let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
    let iter = archive
        .entries()
        .map_err(|e| format!("读取 TAR 目录失败: {e}"))?;
    let mut entries = Vec::new();
    let mut truncated = false;
    for item in iter {
        let entry = item.map_err(|e| format!("解析 TAR 条目失败: {e}"))?;
        let raw_path = entry
            .path()
            .map_err(|e| format!("读取 TAR 路径失败: {e}"))?
            .to_string_lossy()
            .replace('\\', "/");
        let norm = raw_path
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_string();
        if norm.is_empty() {
            continue;
        }
        if entries.len() >= MAX_ARCHIVE_ENTRIES {
            truncated = true;
            break;
        }
        let is_dir = entry.header().entry_type().is_dir();
        let size = entry.header().size().unwrap_or(0);
        let name = file_basename(&norm);
        entries.push(ArchiveEntryDto {
            is_archive: !is_dir && is_archive_ext(&name),
            path: norm,
            name,
            is_dir,
            size,
            compressed_size: size,
        });
    }
    sort_archive_entries(&mut entries);
    Ok((entries, truncated))
}

fn extract_tar_entry(tar_bytes: &[u8], target_path: &str) -> Result<Vec<u8>, String> {
    let want = target_path.trim_start_matches("./").trim_end_matches('/');
    let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
    let iter = archive
        .entries()
        .map_err(|e| format!("读取 TAR 目录失败: {e}"))?;
    for item in iter {
        let mut entry = item.map_err(|e| format!("解析 TAR 条目失败: {e}"))?;
        let raw_path = entry
            .path()
            .map_err(|e| format!("读取 TAR 路径失败: {e}"))?
            .to_string_lossy()
            .replace('\\', "/");
        let norm = raw_path.trim_start_matches("./").trim_end_matches('/');
        if norm == want {
            if entry.header().entry_type().is_dir() {
                return Err("不能将目录作为文件打开".to_string());
            }
            let mut out = Vec::new();
            entry
                .by_ref()
                .take(MAX_ARCHIVE_BYTES + 1)
                .read_to_end(&mut out)
                .map_err(|e| format!("读取 TAR 条目内容失败: {e}"))?;
            if out.len() as u64 > MAX_ARCHIVE_BYTES {
                return Err(format!(
                    "条目解压后超过安全上限（{} MB）",
                    MAX_ARCHIVE_BYTES / 1048576
                ));
            }
            return Ok(out);
        }
    }
    Err(format!("压缩包中未找到条目: {target_path}"))
}

// ─── 轻量纯 Rust ZIP 解析（零新增外部依赖，支持 Stored + Deflate）─────────

struct ZipCdRecord {
    path: String,
    is_dir: bool,
    method: u16,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

fn u16_le(buf: &[u8], pos: usize) -> u16 {
    u16::from_le_bytes([buf[pos], buf[pos + 1]])
}

fn u32_le(buf: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]])
}

fn find_zip_eocd(tail: &[u8]) -> Option<(u64, u64)> {
    if tail.len() < 22 {
        return None;
    }
    let search_start = tail.len().saturating_sub(65557);
    for i in (search_start..=tail.len() - 22).rev() {
        if &tail[i..i + 4] == b"PK\x05\x06" {
            let comment_len = u16_le(tail, i + 20) as usize;
            if i + 22 + comment_len == tail.len() {
                let cd_size = u32_le(tail, i + 12) as u64;
                let cd_offset = u32_le(tail, i + 16) as u64;
                return Some((cd_offset, cd_size));
            }
        }
    }
    None
}

fn parse_zip_cd_slice(cd: &[u8]) -> Vec<ZipCdRecord> {
    let mut records = Vec::new();
    let mut pos = 0usize;
    let end = cd.len();
    while pos + 46 <= end {
        if &cd[pos..pos + 4] != b"PK\x01\x02" {
            break;
        }
        let method = u16_le(cd, pos + 10);
        let compressed_size = u32_le(cd, pos + 20) as u64;
        let uncompressed_size = u32_le(cd, pos + 24) as u64;
        let name_len = u16_le(cd, pos + 28) as usize;
        let extra_len = u16_le(cd, pos + 30) as usize;
        let comment_len = u16_le(cd, pos + 32) as usize;
        let local_header_offset = u32_le(cd, pos + 42) as u64;
        let next = pos + 46 + name_len + extra_len + comment_len;
        if next > end {
            break;
        }
        let raw_name =
            String::from_utf8_lossy(&cd[pos + 46..pos + 46 + name_len]).replace('\\', "/");
        let is_dir = raw_name.ends_with('/');
        let norm = raw_name
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_string();
        if !norm.is_empty() {
            records.push(ZipCdRecord {
                path: norm,
                is_dir,
                method,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
        }
        pos = next;
    }
    records
}

fn decompress_zip_payload(method: u16, compressed: &[u8]) -> Result<Vec<u8>, String> {
    match method {
        0 => {
            if compressed.len() as u64 > MAX_ARCHIVE_BYTES {
                return Err(format!(
                    "条目体积超过安全上限（{} MB）",
                    MAX_ARCHIVE_BYTES / 1048576
                ));
            }
            Ok(compressed.to_vec())
        }
        8 => {
            let mut decoder = DeflateDecoder::new(Cursor::new(compressed));
            let mut out = Vec::new();
            decoder
                .by_ref()
                .take(MAX_ARCHIVE_BYTES + 1)
                .read_to_end(&mut out)
                .map_err(|e| format!("解压 ZIP Deflate 条目失败: {e}"))?;
            if out.len() as u64 > MAX_ARCHIVE_BYTES {
                return Err(format!(
                    "解压后条目体积超过安全上限（{} MB）",
                    MAX_ARCHIVE_BYTES / 1048576
                ));
            }
            Ok(out)
        }
        other => Err(format!("暂不支持的 ZIP 压缩算法 ({other})")),
    }
}

fn parse_zip_central_directory(bytes: &[u8]) -> Result<Vec<ZipCdRecord>, String> {
    if bytes.len() < 22 {
        return Err("无效的 ZIP 文件（长度不足）".to_string());
    }
    let (cd_offset, cd_size) = find_zip_eocd(bytes)
        .ok_or_else(|| "未找到 ZIP 目录尾（文件可能已损坏或非标准 ZIP）".to_string())?;
    let cd_offset = cd_offset as usize;
    let cd_size = cd_size as usize;
    if cd_offset.saturating_add(cd_size) > bytes.len() {
        return Err("ZIP 中央目录偏移越界".to_string());
    }
    Ok(parse_zip_cd_slice(&bytes[cd_offset..cd_offset + cd_size]))
}

fn list_zip_entries(bytes: &[u8]) -> Result<(Vec<ArchiveEntryDto>, bool), String> {
    let records = parse_zip_central_directory(bytes)?;
    let truncated = records.len() > MAX_ARCHIVE_ENTRIES;
    let mut entries: Vec<ArchiveEntryDto> = records
        .into_iter()
        .take(MAX_ARCHIVE_ENTRIES)
        .map(|r| {
            let name = file_basename(&r.path);
            ArchiveEntryDto {
                is_archive: !r.is_dir && is_archive_ext(&name),
                path: r.path,
                name,
                is_dir: r.is_dir,
                size: r.uncompressed_size,
                compressed_size: r.compressed_size,
            }
        })
        .collect();
    sort_archive_entries(&mut entries);
    Ok((entries, truncated))
}

fn extract_zip_entry(bytes: &[u8], target_path: &str) -> Result<Vec<u8>, String> {
    let want = target_path.trim_start_matches("./").trim_end_matches('/');
    let records = parse_zip_central_directory(bytes)?;
    let rec = records
        .into_iter()
        .find(|r| r.path == want)
        .ok_or_else(|| format!("ZIP 中未找到条目: {target_path}"))?;
    if rec.is_dir {
        return Err("不能将目录作为文件打开".to_string());
    }
    let lh = rec.local_header_offset as usize;
    if lh + 30 > bytes.len() || &bytes[lh..lh + 4] != b"PK\x03\x04" {
        return Err("ZIP 本地文件头损坏".to_string());
    }
    let flags = u16_le(bytes, lh + 6);
    if flags & 0x0001 != 0 {
        return Err("该 ZIP 条目已加密，暂不支持在内置查看器中解密".to_string());
    }
    let name_len = u16_le(bytes, lh + 26) as usize;
    let extra_len = u16_le(bytes, lh + 28) as usize;
    let data_start = lh + 30 + name_len + extra_len;
    let data_end = data_start.saturating_add(rec.compressed_size as usize);
    if data_end > bytes.len() {
        return Err("ZIP 条目数据区越界".to_string());
    }
    let compressed = &bytes[data_start..data_end];
    match rec.method {
        0 => {
            if compressed.len() as u64 > MAX_ARCHIVE_BYTES {
                return Err(format!(
                    "条目体积超过安全上限（{} MB）",
                    MAX_ARCHIVE_BYTES / 1048576
                ));
            }
            Ok(compressed.to_vec())
        }
        8 => {
            let mut decoder = DeflateDecoder::new(Cursor::new(compressed));
            let mut out = Vec::new();
            decoder
                .by_ref()
                .take(MAX_ARCHIVE_BYTES + 1)
                .read_to_end(&mut out)
                .map_err(|e| format!("ZIP Deflate 解压失败: {e}"))?;
            if out.len() as u64 > MAX_ARCHIVE_BYTES {
                return Err(format!(
                    "条目解压后超过安全上限（{} MB）",
                    MAX_ARCHIVE_BYTES / 1048576
                ));
            }
            Ok(out)
        }
        other => Err(format!("不支持的 ZIP 压缩算法（method={other}）")),
    }
}

fn sort_archive_entries(entries: &mut [ArchiveEntryDto]) {
    entries.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            a.path
                .to_ascii_lowercase()
                .cmp(&b.path.to_ascii_lowercase())
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::{DeflateEncoder, GzEncoder};
    use flate2::Compression;
    use std::io::Write;

    /// 构造一个最小合法 ZIP（用于单测验证 Stored / Deflate 与嵌套压缩包）。
    fn build_test_zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, deflate) in files {
            let local_offset = out.len() as u32;
            let (method, payload): (u16, Vec<u8>) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(data).unwrap();
                (8, enc.finish().unwrap())
            } else {
                (0, data.to_vec())
            };
            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // crc
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&payload);

            // Central directory header
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn build_test_targz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            for &(name, data) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, data).unwrap();
            }
            builder.finish().unwrap();
        }
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_buf).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn nested_zip_inside_targz_and_json_inspection() {
        let inner_tgz = build_test_targz(&[("conf/app.json", br#"{"ok":true}"#)]);
        let outer_zip = build_test_zip(&[
            ("readme.txt", b"hello", false),
            ("nested/bundle.tar.gz", &inner_tgz, true),
        ]);

        let outer = inspect_bytes(&outer_zip, "outer.zip", true).unwrap();
        assert_eq!(outer.kind, "archive");
        assert_eq!(outer.archive_format.as_deref(), Some("ZIP"));
        assert_eq!(outer.entries.len(), 2);
        assert!(outer
            .entries
            .iter()
            .any(|e| e.path == "nested/bundle.tar.gz" && e.is_archive));

        let (mid_bytes, mid_name) = resolve_nested_bytes(
            &outer_zip,
            "outer.zip",
            &["nested/bundle.tar.gz".to_string()],
        )
        .unwrap();
        let mid = inspect_bytes(&mid_bytes, &mid_name, false).unwrap();
        assert_eq!(mid.kind, "archive");
        assert_eq!(mid.archive_format.as_deref(), Some("TAR.GZ"));

        let (leaf_bytes, leaf_name) = resolve_nested_bytes(
            &outer_zip,
            "outer.zip",
            &[
                "nested/bundle.tar.gz".to_string(),
                "conf/app.json".to_string(),
            ],
        )
        .unwrap();
        let leaf = inspect_bytes(&leaf_bytes, &leaf_name, false).unwrap();
        assert_eq!(leaf.kind, "text");
        assert!(!leaf.editable);
        assert_eq!(leaf.content, r#"{"ok":true}"#);
    }

    #[test]
    fn image_magic_and_hex_fallback() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR";
        let img = inspect_bytes(png, "photo.png", true).unwrap();
        assert_eq!(img.kind, "image");
        assert_eq!(img.mime, "image/png");
        assert!(img
            .data_url
            .as_deref()
            .unwrap()
            .starts_with("data:image/png;base64,"));

        let bin = b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00";
        let hex = inspect_bytes(bin, "binary.bin", true).unwrap();
        assert_eq!(hex.kind, "hex");
        assert!(hex.content.contains("7f 45 4c 46"));
        assert!(hex.content.contains(".ELF"));
    }

    #[test]
    fn capped_local_and_chunk_reads_reject_oversize() {
        let path =
            std::env::temp_dir().join(format!("jsh-preview-capped-{}.bin", std::process::id()));
        std::fs::write(&path, vec![b'a'; 2048]).unwrap();
        let ok = read_local_file_capped(path.to_str().unwrap(), 4096).unwrap();
        assert_eq!(ok.len(), 2048);
        let err = read_local_file_capped(path.to_str().unwrap(), 1024).unwrap_err();
        assert!(err.contains("文件过大"), "{err}");
        let _ = std::fs::remove_file(&path);

        let mut buf = Vec::new();
        push_capped_bytes(&mut buf, &[1u8; 100], 128).unwrap();
        assert_eq!(buf.len(), 100);
        let err = push_capped_bytes(&mut buf, &[2u8; 100], 128).unwrap_err();
        assert!(err.contains("文件过大"), "{err}");
        assert_eq!(buf.len(), 100, "超限分块不应再写入缓冲");
    }

    #[tokio::test]
    async fn large_text_and_binary_range_preview_without_full_read() {
        // 5 MB 文本日志：应走首尾各 128 KB 分段只读预览，不再报错拒绝
        let log_path =
            std::env::temp_dir().join(format!("jsh-preview-large-{}.log", std::process::id()));
        let mut data = Vec::with_capacity(5 * 1024 * 1024);
        data.extend_from_slice(b"FIRST-LINE-MARKER\n");
        while data.len() < 5 * 1024 * 1024 - 64 {
            data.extend_from_slice(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n");
        }
        data.extend_from_slice(b"\nLAST-LINE-MARKER\n");
        std::fs::write(&log_path, &data).unwrap();
        let src = RangeSource::Local(log_path.to_string_lossy().to_string());
        let dto = inspect_large_range(&src, data.len() as u64).await.unwrap();
        assert_eq!(dto.kind, "text");
        assert!(!dto.editable);
        assert!(dto.truncated);
        assert!(dto.content.contains("FIRST-LINE-MARKER"));
        assert!(dto.content.contains("LAST-LINE-MARKER"));
        assert!(dto.content.contains("已省略中间"));
        let _ = std::fs::remove_file(&log_path);

        // 5 MB 二进制文件：仅读前 32 KB 即时进 HEX 视图
        let bin_path =
            std::env::temp_dir().join(format!("jsh-preview-large-{}.bin", std::process::id()));
        let mut bin = vec![0u8; 5 * 1024 * 1024];
        bin[0..4].copy_from_slice(b"\x7fELF");
        std::fs::write(&bin_path, &bin).unwrap();
        let bsrc = RangeSource::Local(bin_path.to_string_lossy().to_string());
        let bdto = inspect_large_range(&bsrc, bin.len() as u64).await.unwrap();
        assert_eq!(bdto.kind, "hex");
        assert!(!bdto.editable);
        assert!(bdto.truncated);
        assert_eq!(bdto.size, bin.len() as u64);
        assert!(bdto.content.contains("7f 45 4c 46"));
        let _ = std::fs::remove_file(&bin_path);
    }
}
