//! 主窗口几何持久化：大小 / 位置 / 最大化状态保存到 `data/window-state.json`。
//!
//! 为什么不引入 `tauri-plugin-window-state`：本项目所有运行数据都集中在 exe 同级的
//! `data/`（见 USER-GUIDE §3.5），插件默认写到平台 config 目录，会分裂数据位置；
//! 这里用已有的 serde_json 直接落盘，并与启动时的自适应尺寸共用同一套工作区校验。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{PhysicalPosition, PhysicalSize, Window};

const FILE_NAME: &str = "window-state.json";
/// 与 tauri.conf.json 的默认 / 最小尺寸保持一致（逻辑像素）。
const DEFAULT_WIDTH: f64 = 1440.0;
const DEFAULT_HEIGHT: f64 = 900.0;
const MIN_WIDTH: f64 = 960.0;
const MIN_HEIGHT: f64 = 600.0;
/// 最多占工作区 90%：1366×768 / 1280×720 等小屏也能完整看到窗口。
const WORK_AREA_RATIO: f64 = 0.90;
/// 判定“窗口还在屏幕内”的最小可见宽度 / 高度（物理像素）。
const MIN_VISIBLE: i64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

/// 主窗口几何状态：内存里跟踪“最大化之前的普通几何”，关闭时连同最大化标记落盘。
pub struct WindowState {
    path: PathBuf,
    last: Mutex<Option<WindowGeometry>>,
}

impl WindowState {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(FILE_NAME),
            last: Mutex::new(None),
        }
    }

    /// 启动时恢复：优先上次保存的几何；越界 / 过小 / 文件损坏时回退到按工作区自适应的默认值。
    pub fn restore(&self, window: &Window) {
        let Some(monitor) = monitor_for(window) else {
            return;
        };
        // 小屏 + 高缩放（如 1366×768 @150%）时，配置里的 960×600 逻辑最小尺寸
        // 可能超过工作区：按工作区 95% 再收口，保证窗口至少放得下。
        let scale = monitor.scale_factor();
        let area = monitor.work_area();
        let logical_w = f64::from(area.size.width) / scale;
        let logical_h = f64::from(area.size.height) / scale;
        let min_w = MIN_WIDTH.min((logical_w * 0.95).floor()).max(720.0);
        let min_h = MIN_HEIGHT.min((logical_h * 0.95).floor()).max(480.0);
        let _ = window.set_min_size(Some(tauri::LogicalSize::new(min_w, min_h)));

        let monitors = window.available_monitors().unwrap_or_default();
        let saved = self.load();
        let geometry = saved
            .and_then(|g| sanitize(g, &monitors))
            .unwrap_or_else(|| default_geometry(&monitor));
        // 先记录目标几何，再应用：resize/move 事件回到主线程时 last 已就绪，
        // 最大化后的尺寸也不会覆盖恢复用的普通几何。
        *self.last.lock().unwrap() = Some(geometry);
        let _ = window.set_size(PhysicalSize::new(geometry.width, geometry.height));
        let _ = window.set_position(PhysicalPosition::new(geometry.x, geometry.y));
        if geometry.maximized {
            let _ = window.maximize();
        }
    }

    /// Resized / Moved：只记录非最大化时的普通几何，最大化尺寸不覆盖恢复用的值。
    pub fn track(&self, window: &Window) {
        if window.is_maximized().unwrap_or(false) {
            return;
        }
        let (Ok(size), Ok(pos)) = (window.inner_size(), window.outer_position()) else {
            return;
        };
        if size.width == 0 || size.height == 0 {
            return;
        }
        let mut last = self.last.lock().unwrap();
        let maximized = last.as_ref().map(|g| g.maximized).unwrap_or(false);
        *last = Some(WindowGeometry {
            x: pos.x,
            y: pos.y,
            width: size.width,
            height: size.height,
            maximized,
        });
    }

    /// 关闭前落盘：最大化状态以窗口当前值为准，几何取最后一次普通状态。
    pub fn save(&self, window: &Window) {
        let maximized = window.is_maximized().unwrap_or(false);
        let mut geometry = self.last.lock().unwrap().unwrap_or_else(|| {
            let size = window.inner_size().unwrap_or(PhysicalSize::new(
                (DEFAULT_WIDTH * monitor_for(window).map(|m| m.scale_factor()).unwrap_or(1.0))
                    as u32,
                (DEFAULT_HEIGHT * monitor_for(window).map(|m| m.scale_factor()).unwrap_or(1.0))
                    as u32,
            ));
            let pos = window.outer_position().unwrap_or_default();
            WindowGeometry {
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
                maximized: false,
            }
        });
        geometry.maximized = maximized;
        let Ok(raw) = serde_json::to_string_pretty(&geometry) else {
            return;
        };
        // 先写同目录临时文件再替换：避免写入中途崩溃留下半个 JSON。
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, raw).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    fn load(&self) -> Option<WindowGeometry> {
        let raw = std::fs::read_to_string(&self.path).ok()?;
        serde_json::from_str(&raw).ok()
    }
}

fn monitor_for(window: &Window) -> Option<tauri::Monitor> {
    window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten())
}

/// 默认几何：1440×900 逻辑尺寸，但不超过工作区 90%；小于最小尺寸的屏幕按工作区收口。
fn default_geometry(monitor: &tauri::Monitor) -> WindowGeometry {
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let max_w = (f64::from(area.size.width) * WORK_AREA_RATIO).round() as u32;
    let max_h = (f64::from(area.size.height) * WORK_AREA_RATIO).round() as u32;
    let min_w = ((MIN_WIDTH * scale).round() as u32).min(max_w.max(1));
    let min_h = ((MIN_HEIGHT * scale).round() as u32).min(max_h.max(1));
    let width = ((DEFAULT_WIDTH * scale).round() as u32).clamp(min_w, max_w.max(min_w));
    let height = ((DEFAULT_HEIGHT * scale).round() as u32).clamp(min_h, max_h.max(min_h));
    WindowGeometry {
        x: area.position.x + ((area.size.width.saturating_sub(width)) / 2) as i32,
        y: area.position.y + ((area.size.height.saturating_sub(height)) / 2) as i32,
        width,
        height,
        maximized: false,
    }
}

/// 与某个工作区的可见交集（宽、高，物理像素；不相交为 0）。
fn overlap(area: &tauri::PhysicalRect<i32, u32>, g: &WindowGeometry) -> (i64, i64) {
    let w = (i64::from(g.x) + i64::from(g.width))
        .min(i64::from(area.position.x) + i64::from(area.size.width))
        - i64::from(g.x).max(i64::from(area.position.x));
    let h = (i64::from(g.y) + i64::from(g.height))
        .min(i64::from(area.position.y) + i64::from(area.size.height))
        - i64::from(g.y).max(i64::from(area.position.y));
    (w.max(0), h.max(0))
}

/// 校验恢复值：尺寸不低于最小尺寸，且与**任一**显示器工作区有足够可见交集
/// （多屏时窗口可能在副屏上，不能只按主屏判断）；否则返回 None 走默认值。
fn sanitize(mut g: WindowGeometry, monitors: &[tauri::Monitor]) -> Option<WindowGeometry> {
    // 选可见面积最大的那块屏，按它的 DPI 计算最小尺寸与上限。
    let monitor = monitors
        .iter()
        .max_by_key(|m| {
            let (w, h) = overlap(m.work_area(), &g);
            w * h
        })
        .filter(|m| {
            let (w, h) = overlap(m.work_area(), &g);
            w >= MIN_VISIBLE && h >= MIN_VISIBLE
        })?;
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let min_w = (MIN_WIDTH * scale).round() as u32;
    let min_h = (MIN_HEIGHT * scale).round() as u32;
    g.width = g.width.max(min_w).min(area.size.width.max(min_w));
    g.height = g.height.max(min_h).min(area.size.height.max(min_h));
    // 尺寸收口后把位置也钳进该工作区，避免“看得见但一半在屏幕外”。
    let max_x = area.position.x + area.size.width as i32 - g.width as i32;
    let max_y = area.position.y + area.size.height as i32 - g.height as i32;
    g.x = g.x.clamp(area.position.x, max_x.max(area.position.x));
    g.y = g.y.clamp(area.position.y, max_y.max(area.position.y));
    Some(g)
}

#[cfg(test)]
mod tests {
    use super::WindowGeometry;

    #[test]
    fn geometry_roundtrip_and_legacy_defaults() {
        let g = WindowGeometry {
            x: 10,
            y: 20,
            width: 1280,
            height: 720,
            maximized: true,
        };
        let raw = serde_json::to_string(&g).unwrap();
        assert!(raw.contains("\"maximized\":true"));
        let back: WindowGeometry = serde_json::from_str(&raw).unwrap();
        assert_eq!(back, g);

        // 旧文件没有 maximized 字段：按未最大化处理，不丢大小/位置。
        let legacy: WindowGeometry =
            serde_json::from_str(r#"{"x":0,"y":0,"width":800,"height":600}"#).unwrap();
        assert!(!legacy.maximized);
        assert_eq!(legacy.width, 800);
    }
}
