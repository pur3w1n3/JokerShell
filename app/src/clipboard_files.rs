//! RDP 文件剪贴板 / 拖入的 Tauri 命令层。
//!
//! 平台文件剪贴板（Windows CF_HDROP、macOS NSPasteboard、Linux X11/Wayland 的
//! `text/uri-list`）与纯逻辑在 `jsh-clipboard` crate；这里只保留 RDP 专用的
//! 目录收集、拖入路径展开，以及命令注册。

pub use jsh_clipboard::write_files;
use jsh_clipboard::{normalize_paths, read_files};

/// 收集落地目录的顶层条目（普通文件与目录，不递归展开、不跟随符号链接、排序）。
/// 用于 RDP 远端剪贴板文件/目录落盘后写回本机剪贴板，保留远端复制的目录结构。
pub fn collect_top_level_entries(dir: &str) -> Vec<String> {
    const MAX_ENTRIES: usize = 2000;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if out.len() >= MAX_ENTRIES {
            break;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        // 符号链接一律跳过：不跟随，避免把临时目录外的目标写进剪贴板。
        if ft.is_symlink() {
            continue;
        }
        if ft.is_file() || ft.is_dir() {
            out.push(entry.path().to_string_lossy().to_string());
        }
    }
    out.sort();
    out
}

/// 收集目录下的普通文件（递归、不跟随符号链接、排序、数量上限）。
/// 用于 RDP 远端剪贴板文件落到临时目录后写回本机剪贴板。
#[allow(dead_code)]
pub fn collect_files_in_dir(dir: &str) -> Vec<String> {
    const MAX_FILES: usize = 1000;
    let mut out = Vec::new();
    let mut stack = vec![std::path::PathBuf::from(dir)];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= MAX_FILES {
                out.sort();
                return out;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            // 符号链接一律跳过：不跟随，避免把临时目录外的目标写进剪贴板。
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                out.push(entry.path().to_string_lossy().to_string());
            }
        }
    }
    out.sort();
    out
}

/// 一次拖入展开的最大文件数：防止误拖整块磁盘把内存/剪贴板撑爆。
pub const MAX_EXPANDED_FILES: usize = 2000;
/// 目录递归深度上限：与共享目录的防护一致，避免链接循环。
const MAX_EXPAND_DEPTH: usize = 16;

/// 把拖入的本机路径展开成文件列表：
/// - 普通文件原样保留；
/// - 目录递归列出（不跟随符号链接，深度/数量有上限）；
/// - 不存在的路径、链接本身（指向文件或目录）一律跳过，绝不跟随。
pub fn expand_drop_paths(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    expand_drop_paths_limited(paths, MAX_EXPANDED_FILES)
}

fn expand_drop_paths_limited(paths: impl IntoIterator<Item = String>, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack: Vec<(std::path::PathBuf, usize)> = Vec::new();
    for raw in paths {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let path = std::path::PathBuf::from(raw);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue; // 不跟随链接
        }
        if meta.is_dir() {
            stack.push((path, 0));
        } else if meta.is_file() {
            out.push(path.to_string_lossy().to_string());
        }
        if out.len() >= limit {
            break;
        }
    }
    while let Some((dir, depth)) = stack.pop() {
        if out.len() >= limit || depth > MAX_EXPAND_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= limit {
                break;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push((entry.path(), depth + 1));
            } else if file_type.is_file() {
                out.push(entry.path().to_string_lossy().to_string());
            }
        }
    }
    let mut out = normalize_paths(out);
    out.sort();
    out.truncate(limit);
    out
}

/// RDP 画布拖入：校验顶层路径（保留目录本身，不压平，由 RDP CLIPRDR 按目录树传输），
/// 跳过不存在的路径与符号链接。
#[tauri::command]
pub fn rdp_validate_drop_paths(paths: Vec<String>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = std::path::PathBuf::from(trimmed);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() || meta.is_dir() {
            out.push(path.to_string_lossy().to_string());
        }
    }
    Ok(normalize_paths(out))
}

/// 发起系统原生文件拖出（Windows OLE `DoDragDrop`）：把远端已落盘的文件/目录拖到本机资源管理器或桌面。
///
/// `only_if_button_down = true` 时仅在鼠标左键仍处于按下状态才触发（用于从 RDP 窗口拖出后
/// 异步下载完成的自动接续拖放）。
#[tauri::command]
pub async fn clipboard_start_file_drag(
    window: tauri::WebviewWindow,
    paths: Vec<String>,
    only_if_button_down: Option<bool>,
) -> Result<bool, String> {
    if only_if_button_down.unwrap_or(false) && !jsh_clipboard::is_left_mouse_button_down() {
        return Ok(false);
    }
    let normalized = normalize_paths(paths);
    if normalized.is_empty() {
        return Err("没有可拖出的本地文件或目录".into());
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<bool, String>>();
    window
        .run_on_main_thread(move || {
            let res = if only_if_button_down.unwrap_or(false)
                && !jsh_clipboard::is_left_mouse_button_down()
            {
                Ok(false)
            } else {
                jsh_clipboard::start_file_drag(&normalized)
            };
            let _ = tx.send(res);
        })
        .map_err(|e| format!("调度原生拖出失败: {e}"))?;
    rx.await.map_err(|_| "原生拖出任务意外中断".to_string())?
}

/// RDP 画布拖入：把本机路径（含目录）展开成文件列表，交给文件剪贴板通道。
#[tauri::command]
pub fn rdp_share_expand_paths(paths: Vec<String>) -> Result<Vec<String>, String> {
    Ok(expand_drop_paths(paths))
}

/// 读取本机剪贴板文件列表；无文件返回空列表。
/// 路径会校验存在、绝对化并去重（不跟随符号链接）。
#[tauri::command]
pub fn clipboard_read_files() -> Result<Vec<String>, String> {
    Ok(normalize_paths(read_files()?))
}

/// 把文件列表写入本机剪贴板；返回实际写入的文件数。
#[tauri::command]
pub fn clipboard_write_files(paths: Vec<String>) -> Result<usize, String> {
    write_files(&paths)
}

/// 读取本机剪贴板文本；无文本返回 null。
#[tauri::command]
pub fn clipboard_read_text() -> Result<Option<String>, String> {
    jsh_clipboard::read_text()
}

/// 写入本机剪贴板文本（Rust 侧实现，窗口失焦时也能写）。
#[tauri::command]
pub fn clipboard_write_text(text: String) -> Result<(), String> {
    jsh_clipboard::write_text(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_files_walks_directory_and_skips_missing() {
        let dir = std::env::temp_dir().join(format!("jsh-clip-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("sub/b.txt"), b"b").unwrap();
        let files = collect_files_in_dir(&dir.to_string_lossy());
        assert_eq!(files.len(), 2, "{files:?}");
        assert!(files.iter().any(|f| f.ends_with("a.txt")));
        assert!(files.iter().any(|f| f.ends_with("b.txt")));
        // 不存在的目录 → 空列表，不 panic。
        assert!(collect_files_in_dir(&dir.join("nope").to_string_lossy()).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn expand_drop_paths_walks_directories_and_keeps_files() {
        let dir = std::env::temp_dir().join(format!("jsh-clip-expand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("sub/b.txt"), b"b").unwrap();
        let single = dir.join("a.txt").to_string_lossy().to_string();

        let files = expand_drop_paths(vec![
            dir.to_string_lossy().to_string(),
            single.clone(),
            dir.join("missing.txt").to_string_lossy().to_string(),
        ]);
        assert_eq!(files.len(), 2, "{files:?}");
        assert!(files.iter().any(|f| f.ends_with("a.txt")));
        assert!(files.iter().any(|f| f.ends_with("b.txt")));
        // 去重：同一文件经目录展开和显式路径只出现一次。
        assert_eq!(files.iter().filter(|f| f.ends_with("a.txt")).count(), 1);

        // 数量上限：目录里两个文件 + limit=1 只返回一个。
        assert_eq!(
            expand_drop_paths_limited(vec![dir.to_string_lossy().to_string()], 1).len(),
            1
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn expand_drop_paths_skips_symlinks() {
        let dir = std::env::temp_dir().join(format!("jsh-clip-expand-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::write(dir.join("real/x.txt"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        #[cfg(windows)]
        {
            // Windows 创建符号链接需要开发者模式/特权：不可创建时跳过该断言。
            if std::os::windows::fs::symlink_dir(dir.join("real"), dir.join("link")).is_err() {
                std::fs::remove_dir_all(&dir).ok();
                return;
            }
        }
        let files = expand_drop_paths(vec![
            dir.join("link").to_string_lossy().to_string(),
            dir.join("real").to_string_lossy().to_string(),
        ]);
        // 只有 real 下的文件，link 不被跟随（否则同一文件会以 link 路径再出现）。
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(files[0].ends_with("x.txt"));
        assert!(!files[0].contains("link"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
