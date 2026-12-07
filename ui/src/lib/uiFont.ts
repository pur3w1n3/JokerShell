// 界面字号：只缩放文字 type scale，不改变控件尺寸与间距；
// 与 uiScale（整体缩放，走 WebView zoom）相互独立。
// 实现方式是覆盖 :root 的 --ui-font-scale：index.css 里的 text-* 令牌
// 以 13px 为基线乘以该系数，所有使用令牌的组件即时生效。

export const UI_FONT_DEFAULT = 13;
const UI_FONT_MIN = 11;
const UI_FONT_MAX = 16;

export function clampUiFontSize(px: number | undefined): number {
  const n = Math.round(Number(px ?? UI_FONT_DEFAULT));
  if (!Number.isFinite(n)) return UI_FONT_DEFAULT;
  return Math.min(UI_FONT_MAX, Math.max(UI_FONT_MIN, n));
}

export function applyUiFontSize(px: number | undefined): void {
  const size = clampUiFontSize(px);
  document.documentElement.style.setProperty(
    "--ui-font-scale",
    String(size / UI_FONT_DEFAULT),
  );
}
