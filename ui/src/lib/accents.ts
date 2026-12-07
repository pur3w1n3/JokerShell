// 界面强调色预设：id 持久化到 AppSettings.accent，选中后写入根元素的 CSS 变量。
// index.css 中的 Tailwind accent 令牌读取这里的 --accent / --accent-dim / --on-accent，
// 因此全 UI（按钮、标签、图标、边框）会同步换色，无需刷新。

export interface AccentPreset {
  id: string;
  name: string;
  /** 主强调色 */
  accent: string;
  /** 强调色淡底（选中态背景） */
  dim: string;
  /** 强调色背景上的文字色 */
  onAccent: string;
  /** 适配的背景系：dark=深色背景用的亮色强调；light=浅色背景用的深色强调。默认 dark。 */
  surface?: "dark" | "light";
}

export const ACCENT_PRESETS: AccentPreset[] = [
  {
    id: "joker",
    name: "Joker 青绿（默认）",
    accent: "#2dd4a7",
    dim: "rgba(45, 212, 167, 0.14)",
    onAccent: "#05201a",
  },
  {
    id: "blue",
    name: "深海蓝",
    accent: "#4d9fff",
    dim: "rgba(77, 159, 255, 0.14)",
    onAccent: "#06152b",
  },
  {
    id: "violet",
    name: "星云紫",
    accent: "#a78bfa",
    dim: "rgba(167, 139, 250, 0.14)",
    onAccent: "#160d2d",
  },
  {
    id: "orange",
    name: "落日橙",
    accent: "#fb923c",
    dim: "rgba(251, 146, 60, 0.14)",
    onAccent: "#2a1203",
  },
  {
    id: "pink",
    name: "樱花粉",
    accent: "#f472b6",
    dim: "rgba(244, 114, 182, 0.14)",
    onAccent: "#2b0a1b",
  },
  {
    id: "red",
    name: "绯红",
    accent: "#f87171",
    dim: "rgba(248, 113, 113, 0.14)",
    onAccent: "#2b0a0a",
  },
  // ── 浅色背景专用：更深的强调色，保证浅底上文字对比度 ──
  {
    id: "joker-light",
    name: "青绿（浅色）",
    accent: "#0f766e",
    dim: "rgba(15, 118, 110, 0.12)",
    onAccent: "#ffffff",
    surface: "light",
  },
  {
    id: "blue-light",
    name: "深海蓝（浅色）",
    accent: "#1d4ed8",
    dim: "rgba(29, 78, 216, 0.12)",
    onAccent: "#ffffff",
    surface: "light",
  },
  {
    id: "violet-light",
    name: "星云紫（浅色）",
    accent: "#6d28d9",
    dim: "rgba(109, 40, 217, 0.12)",
    onAccent: "#ffffff",
    surface: "light",
  },
  {
    id: "orange-light",
    name: "落日橙（浅色）",
    accent: "#c2410c",
    dim: "rgba(194, 65, 12, 0.12)",
    onAccent: "#ffffff",
    surface: "light",
  },
  {
    id: "pink-light",
    name: "樱花粉（浅色）",
    accent: "#be185d",
    dim: "rgba(190, 24, 93, 0.12)",
    onAccent: "#ffffff",
    surface: "light",
  },
  {
    id: "red-light",
    name: "绯红（浅色）",
    accent: "#b91c1c",
    dim: "rgba(185, 28, 28, 0.12)",
    onAccent: "#ffffff",
    surface: "light",
  },
];

export const DEFAULT_ACCENT = "joker";

/** 按 id 取预设（未知 id 回退默认青绿，兼容旧配置）。 */
export function getAccent(id: string | undefined): AccentPreset {
  return (
    ACCENT_PRESETS.find((a) => a.id === id) ??
    ACCENT_PRESETS.find((a) => a.id === DEFAULT_ACCENT)!
  );
}

/** 立即把强调色应用到整个文档（含 Tailwind 令牌的直接覆盖，避免 @theme 内联值）。 */
export function applyAccent(id: string | undefined) {
  const p = getAccent(id);
  const root = document.documentElement;
  root.style.setProperty("--accent", p.accent);
  root.style.setProperty("--accent-dim", p.dim);
  root.style.setProperty("--on-accent", p.onAccent);
  // 同名 Tailwind 令牌一并覆盖，确保任意构建方式下都实时生效。
  root.style.setProperty("--color-accent", p.accent);
  root.style.setProperty("--color-accentdim", p.dim);
  root.style.setProperty("--color-onaccent", p.onAccent);
}
