// 界面缩放：优先使用 Tauri Webview zoom（原生缩放，xterm 会随容器重新 fit）；
// 浏览器预览、旧版本或权限缺失时退回 CSS zoom（WebView2 / WebKit 均支持）。
// 缩放只影响界面像素，不改变窗口物理尺寸，也不会写入终端字号设置。
import { isTauri } from "./bridge";

const UI_SCALE_MIN = 75;
const UI_SCALE_MAX = 150;

export function clampUiScale(percent: number | undefined): number {
  const n = Math.round(Number(percent ?? 100));
  if (!Number.isFinite(n)) return 100;
  return Math.min(UI_SCALE_MAX, Math.max(UI_SCALE_MIN, n));
}

export async function applyUiScale(percent: number | undefined): Promise<void> {
  const scale = clampUiScale(percent) / 100;
  const root = document.documentElement;
  if (isTauri) {
    try {
      const { getCurrentWebview } = await import("@tauri-apps/api/webview");
      await getCurrentWebview().setZoom(scale);
      root.style.zoom = "";
      // 缩放后视口尺寸变化：通知 xterm 等基于尺寸的组件重新布局。
      window.dispatchEvent(new Event("resize"));
      return;
    } catch {
      // 权限未配置 / 平台不支持 setZoom：静默退回 CSS 方案。
    }
  }
  root.style.zoom = scale === 1 ? "" : String(scale);
  window.dispatchEvent(new Event("resize"));
}
