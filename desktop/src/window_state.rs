//! 原生桌面主窗口几何持久化（纯函数校验 + 原子写入，无 UI / 无外部依赖）。
//!
//! 对齐旧端 `app/src/window_state.rs`：保存 `window-state.json`（x/y/width/height/maximized），
//! 启动时按当前显示器工作区校验：
//! - 至少与某块显示器工作区重叠 120×120 物理像素，否则视为副屏已拔掉/越界并使用默认尺寸；
//! - 尺寸按显示器缩放比例夹紧到最小逻辑 960×600（且不超过工作区）；
//! - 位置夹紧在所选显示器工作区内，避免还原到不可见区域；
//! - 最大化状态保留，普通尺寸继续用于后续取消最大化。
//!
//! 后续接线（`desktop/src/app.rs` / `main.rs` 由其他 agent 完成）：
//! - `mod window_state;`
//! - 用 `MonitorRect::from_work_area(...)` 收集 `available_monitors()` 的工作区与 scale；
//! - 启动时 `let g = resolve_geometry(load_window_state(path), &monitors, primary_idx);`
//!   再 `set_size(LogicalSize::new(g.width as f32 / scale, ...))` / `set_position` / `maximize()`；
//! - 退出/移动/缩放防抖时 `save_window_state_atomic(path, &g)`。
//!
//! 当前 Slint 固定尺寸/未恢复主窗口几何的问题需在 main.rs/app.rs 完成上述调用后才生效。

#![allow(dead_code)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::time::{SystemTime, UNIX_EPOCH};

pub const WINDOW_STATE_FILE: &str = "window-state.json";
pub const DEFAULT_WIDTH: f64 = 1440.0;
pub const DEFAULT_HEIGHT: f64 = 900.0;
pub const MIN_WIDTH: f64 = 960.0;
pub const MIN_HEIGHT: f64 = 600.0;
pub const WORK_AREA_RATIO: f64 = 0.90;
pub const MIN_VISIBLE: i64 = 120;
pub const MAX_STATE_BYTES: usize = 4096;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
}

impl MonitorRect {
    pub fn new(x: i32, y: i32, width: u32, height: u32, scale_factor: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
            scale_factor: if scale_factor.is_finite() && scale_factor > 0.0 {
                scale_factor
            } else {
                1.0
            },
        }
    }

    fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    fn overlap(&self, g: &WindowGeometry) -> (i64, i64) {
        let w = (i64::from(g.x) + i64::from(g.width)).min(self.right())
            - i64::from(g.x).max(i64::from(self.x));
        let h = (i64::from(g.y) + i64::from(g.height)).min(self.bottom())
            - i64::from(g.y).max(i64::from(self.y));
        (w.max(0), h.max(0))
    }
}

fn sanity_geometry(g: WindowGeometry) -> Option<WindowGeometry> {
    if g.width == 0 || g.height == 0 || g.width > 100_000 || g.height > 100_000 {
        return None;
    }
    Some(g)
}

/// 校验并修正已保存的窗口几何；若窗口已不在任何显示器可见区域（例如拔掉副屏）返回 None。
pub fn sanitize_geometry(
    saved: WindowGeometry,
    monitors: &[MonitorRect],
) -> Option<WindowGeometry> {
    let mut g = sanity_geometry(saved)?;
    let monitor = monitors
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            let (w, h) = m.overlap(&g);
            w >= MIN_VISIBLE && h >= MIN_VISIBLE
        })
        .max_by(|(_, a), (_, b)| {
            let (aw, ah) = a.overlap(&g);
            let (bw, bh) = b.overlap(&g);
            (aw as i128 * ah as i128).cmp(&(bw as i128 * bh as i128))
        })
        .map(|(_, m)| *m)?;

    let scale = monitor.scale_factor;
    let min_w = (MIN_WIDTH * scale).round() as u32;
    let min_h = (MIN_HEIGHT * scale).round() as u32;
    g.width = g.width.max(min_w).min(monitor.width.max(min_w));
    g.height = g.height.max(min_h).min(monitor.height.max(min_h));
    let max_x = monitor.x + monitor.width as i32 - g.width as i32;
    let max_y = monitor.y + monitor.height as i32 - g.height as i32;
    g.x = g.x.clamp(monitor.x, max_x.max(monitor.x));
    g.y = g.y.clamp(monitor.y, max_y.max(monitor.y));
    Some(g)
}

/// 某显示器上的默认窗口几何（1200/1440×900 的 90% 工作区与最小尺寸约束）。
pub fn default_geometry(monitor: &MonitorRect) -> WindowGeometry {
    let scale = monitor.scale_factor;
    let max_w = ((f64::from(monitor.width) * WORK_AREA_RATIO).round() as u32).max(1);
    let max_h = ((f64::from(monitor.height) * WORK_AREA_RATIO).round() as u32).max(1);
    let min_w = ((MIN_WIDTH * scale).round() as u32).min(max_w.max(1));
    let min_h = ((MIN_HEIGHT * scale).round() as u32).min(max_h.max(1));
    let width = ((DEFAULT_WIDTH * scale).round() as u32).clamp(min_w, max_w.max(min_w));
    let height = ((DEFAULT_HEIGHT * scale).round() as u32).clamp(min_h, max_h.max(min_h));
    WindowGeometry {
        x: monitor.x + (monitor.width.saturating_sub(width) / 2) as i32,
        y: monitor.y + (monitor.height.saturating_sub(height) / 2) as i32,
        width,
        height,
        maximized: false,
    }
}

/// 综合恢复结果：优先使用通过校验的已保存几何，否则回退到主显示器默认尺寸。
pub fn resolve_geometry(
    saved: Option<WindowGeometry>,
    monitors: &[MonitorRect],
    primary_index: usize,
) -> WindowGeometry {
    if let Some(g) = saved.and_then(|g| sanitize_geometry(g, monitors)) {
        return g;
    }
    if monitors.is_empty() {
        // 无法枚举显示器时使用保守的 1920×1080@1 合成工作区。
        return default_geometry(&MonitorRect::new(0, 0, 1920, 1080, 1.0));
    }
    let idx = primary_index.min(monitors.len() - 1);
    default_geometry(&monitors[idx])
}

/// 记录移动/缩放事件：最大化期间不覆盖普通几何，只更新标记。
pub fn track_geometry(
    last_normal: Option<WindowGeometry>,
    observed: WindowGeometry,
    maximized: bool,
) -> Option<WindowGeometry> {
    let observed = sanity_geometry(observed)?;
    if maximized {
        let mut g = last_normal.unwrap_or(observed);
        g.maximized = true;
        return Some(g);
    }
    Some(WindowGeometry {
        maximized: last_normal.map(|g| g.maximized).unwrap_or(false),
        ..observed
    })
}

/// 保存前记录最终最大化状态：最大化时保留之前记录的普通尺寸。
pub fn geometry_for_save(
    last: Option<WindowGeometry>,
    fallback: WindowGeometry,
    maximized: bool,
) -> Option<WindowGeometry> {
    let mut g = sanity_geometry(last.unwrap_or(fallback))?;
    g.maximized = maximized;
    Some(g)
}

fn parse_u32_json(raw: &str) -> Option<u32> {
    let v: u64 = raw.trim().parse().ok()?;
    if v > u64::from(u32::MAX) {
        return None;
    }
    Some(v as u32)
}

fn parse_i32_json(raw: &str) -> Option<i32> {
    raw.trim().parse::<i32>().ok()
}

fn json_field<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let start = raw.find(&needle)?;
    let rest = raw[start + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| c == ',' || c == '}' || c.is_whitespace())
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(&rest[..end])
    }
}

/// 严格解析旧端 `window-state.json`（扁平对象，字段 camelCase）；任何缺失/非法值返回 None。
pub fn parse_window_state(json: &str) -> Option<WindowGeometry> {
    let trimmed = json.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let x = parse_i32_json(json_field(trimmed, "x")?)?;
    let y = parse_i32_json(json_field(trimmed, "y")?)?;
    let width = parse_u32_json(json_field(trimmed, "width")?)?;
    let height = parse_u32_json(json_field(trimmed, "height")?)?;
    let maximized = match json_field(trimmed, "maximized").unwrap_or("false") {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    sanity_geometry(WindowGeometry {
        x,
        y,
        width,
        height,
        maximized,
    })
}

pub fn serialize_window_state(g: &WindowGeometry) -> String {
    format!(
        "{{\n  \"x\": {},\n  \"y\": {},\n  \"width\": {},\n  \"height\": {},\n  \"maximized\": {}\n}}\n",
        g.x, g.y, g.width, g.height, g.maximized
    )
}

pub fn load_window_state(path: &Path) -> Option<WindowGeometry> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_STATE_BYTES as u64 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    if text.len() > MAX_STATE_BYTES {
        return None;
    }
    parse_window_state(&text)
}

fn replace_file(tmp: &Path, dest: &Path, seq: u64) -> std::io::Result<()> {
    match fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if !dest.exists() || !dest.is_file() {
                return Err(first_err);
            }
            let parent = dest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let name = dest
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "window-state.json".to_string());
            let backup = parent.join(format!(".{name}.bak-{}-{seq}", std::process::id()));
            fs::rename(dest, &backup)?;
            match fs::rename(tmp, dest) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup);
                    Ok(())
                }
                Err(second_err) => {
                    let _ = fs::rename(&backup, dest);
                    Err(second_err)
                }
            }
        }
    }
}

/// 原子保存窗口几何：同目录临时文件写完并 `sync_all` 后替换，失败时清理临时文件且保留原文件。
pub fn save_window_state_atomic(path: &Path, g: &WindowGeometry) -> std::io::Result<()> {
    let g = sanity_geometry(*g).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid window geometry")
    })?;
    if path.exists() && !path.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "window state destination is not a regular file",
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name")
        })?
        .to_string();
    let bytes = serialize_window_state(&g);
    let mut tmp_path: Option<PathBuf> = None;
    let mut seq = 0u64;
    for _ in 0..8 {
        seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(mut f) => {
                tmp_path = Some(tmp.clone());
                let res = f.write_all(bytes.as_bytes()).and_then(|_| f.sync_all());
                drop(f);
                if let Err(e) = res {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let Some(tmp) = tmp_path else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create window-state temp file",
        ));
    };
    if let Err(e) = replace_file(&tmp, path, seq) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// 便捷状态句柄：`new(data_dir)` 默认使用 `<data_dir>/window-state.json`。
#[derive(Debug, Clone)]
pub struct WindowState {
    path: PathBuf,
}

impl WindowState {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(WINDOW_STATE_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Option<WindowGeometry> {
        load_window_state(&self.path)
    }

    pub fn restore(&self, monitors: &[MonitorRect], primary_index: usize) -> WindowGeometry {
        resolve_geometry(self.load(), monitors, primary_index)
    }

    pub fn save(&self, g: &WindowGeometry) -> std::io::Result<()> {
        save_window_state_atomic(&self.path, g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jsh-window-state-test-{}-{}-{}",
            std::process::id(),
            name,
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join(WINDOW_STATE_FILE)
    }

    #[test]
    fn json_roundtrip_and_invalid_rejected() {
        let g = WindowGeometry {
            x: -120,
            y: 40,
            width: 1010,
            height: 633,
            maximized: true,
        };
        let text = serialize_window_state(&g);
        assert_eq!(parse_window_state(&text), Some(g));
        assert_eq!(parse_window_state("{\"x\":1}"), None);
        assert_eq!(
            parse_window_state("{\"x\":0,\"y\":0,\"width\":0,\"height\":600,\"maximized\":false}"),
            None
        );
        assert_eq!(
            parse_window_state(
                "{\"x\":0,\"y\":0,\"width\":960,\"height\":600,\"maximized\":\"yes\"}"
            ),
            None
        );
        assert_eq!(parse_window_state("not json"), None);
        assert_eq!(parse_window_state("[]"), None);
    }

    #[test]
    fn saves_1010x633_and_restores_instead_of_fixed_default() {
        let monitors = vec![MonitorRect::new(0, 0, 1920, 1080, 1.0)];
        let saved = WindowGeometry {
            x: 200,
            y: 120,
            width: 1010,
            height: 633,
            maximized: false,
        };
        let restored = resolve_geometry(Some(saved), &monitors, 0);
        assert_eq!(restored, saved);

        let path = temp_path("save");
        let state = WindowState::new(path.parent().unwrap());
        state.save(&saved).unwrap();
        assert_eq!(state.load(), Some(saved));
        assert_eq!(state.restore(&monitors, 0), saved);
        // No leftover temp / backup files.
        let names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![WINDOW_STATE_FILE.to_string()]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn clamps_min_size_offscreen_and_removed_monitor() {
        let monitors = vec![
            MonitorRect::new(0, 0, 1920, 1040, 1.0),
            MonitorRect::new(1920, 0, 2560, 1400, 1.0),
        ];
        // Tiny saved size clamps up to 960x600.
        let tiny = resolve_geometry(
            Some(WindowGeometry {
                x: 50,
                y: 50,
                width: 300,
                height: 200,
                maximized: false,
            }),
            &monitors,
            0,
        );
        assert_eq!((tiny.width, tiny.height), (960, 600));

        // Saved entirely on second monitor: kept on that monitor.
        let on_second = resolve_geometry(
            Some(WindowGeometry {
                x: 2200,
                y: 100,
                width: 1200,
                height: 800,
                maximized: false,
            }),
            &monitors,
            0,
        );
        assert_eq!((on_second.x, on_second.y), (2200, 100));

        // Second monitor unplugged -> fallback to primary default (not off-screen).
        let single = vec![MonitorRect::new(0, 0, 1920, 1040, 1.0)];
        let fallback = resolve_geometry(
            Some(WindowGeometry {
                x: 2600,
                y: 100,
                width: 1200,
                height: 800,
                maximized: false,
            }),
            &single,
            0,
        );
        assert_eq!(fallback.x, 240);
        assert_eq!(fallback.y, 70);
        assert_eq!((fallback.width, fallback.height), (1440, 900));
        assert!(!fallback.maximized);

        // Partially overlapping windows get clamped inside the work area.
        let clamped = sanitize_geometry(
            WindowGeometry {
                x: 1800,
                y: 900,
                width: 1000,
                height: 700,
                maximized: true,
            },
            &single,
        )
        .unwrap();
        assert!(clamped.x <= 920 && clamped.y <= 340);
        assert!(clamped.x + clamped.width as i32 <= 1920);
        assert!(clamped.y + clamped.height as i32 <= 1040);
        assert!(clamped.maximized);
    }

    #[test]
    fn high_dpi_and_default_centering() {
        let hidpi = vec![MonitorRect::new(0, 0, 3840, 2160, 2.0)];
        let saved = sanitize_geometry(
            WindowGeometry {
                x: 200,
                y: 100,
                width: 1400,
                height: 900,
                maximized: false,
            },
            &hidpi,
        )
        .unwrap();
        assert_eq!((saved.width, saved.height), (1920, 1200));
        let default = resolve_geometry(None, &hidpi, 0);
        assert_eq!((default.width, default.height), (2880, 1800));
        assert_eq!(default.x, (3840 - 2880) / 2);
        assert_eq!(default.y, (2160 - 1800) / 2);
    }

    #[test]
    fn maximize_tracking_preserves_normal_geometry() {
        let normal = WindowGeometry {
            x: 100,
            y: 80,
            width: 1010,
            height: 633,
            maximized: false,
        };
        let observed_max = WindowGeometry {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
            maximized: false,
        };
        let tracked = track_geometry(Some(normal), observed_max, true).unwrap();
        assert_eq!(
            tracked,
            WindowGeometry {
                maximized: true,
                ..normal
            }
        );
        let for_save = geometry_for_save(Some(tracked), observed_max, true).unwrap();
        assert_eq!(
            for_save,
            WindowGeometry {
                maximized: true,
                ..normal
            }
        );
        let final_save = geometry_for_save(Some(tracked), observed_max, false).unwrap();
        assert_eq!(final_save, normal);
    }

    #[test]
    fn atomic_save_failure_keeps_previous_bytes_and_rejects_corrupt_input() {
        let path = temp_path("atomic");
        let first = WindowGeometry {
            x: 10,
            y: 20,
            width: 1000,
            height: 700,
            maximized: false,
        };
        save_window_state_atomic(&path, &first).unwrap();
        let before = fs::read(&path).unwrap();
        // Invalid geometry is refused before touching destination.
        assert!(save_window_state_atomic(
            &path,
            &WindowGeometry {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
                maximized: false
            }
        )
        .is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        // Corrupt file loads as None but is never rewritten by load.
        fs::write(&path, b"{corrupt").unwrap();
        assert_eq!(load_window_state(&path), None);
        assert_eq!(fs::read(&path).unwrap(), b"{corrupt");
        // Explicit save replaces atomically and leaves no temp files.
        let second = WindowGeometry {
            x: 50,
            y: 60,
            width: 1040,
            height: 669,
            maximized: true,
        };
        save_window_state_atomic(&path, &second).unwrap();
        assert_eq!(load_window_state(&path), Some(second));
        let entries: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-") || n.contains(".bak-"))
            .collect();
        assert!(entries.is_empty(), "leftovers: {:?}", entries);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
