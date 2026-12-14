// 界面背景配色预设：id 持久化到 AppSettings.background，选中后写入根元素的 CSS 变量。
// Tailwind v4 在 @theme 中把 --color-bg 等令牌编译到 :root，并生成形如
// `.bg-bg{background-color:var(--color-bg)}` 的工具类；applyBackground() 在
// documentElement 上以行内样式覆盖同名令牌（与 applyAccent 一致），行内声明
// 优先级高于 :root 规则，因此所有窗口无需刷新即可换肤，且不依赖中间变量。

export interface BackgroundPreset {
  id: string;
  name: string;
  /** 主背景 --color-bg */
  bg: string;
  /** 面板 --color-panel */
  panel: string;
  /** 抬升 --color-raised */
  raised: string;
  /** 输入框 --color-input */
  input: string;
  /** 边框 --color-line */
  line: string;
  /** 高亮边框 --color-linehi */
  linehi: string;
  /** 主文字 --color-txt1 */
  txt1: string;
  /** 次文字 --color-txt2 */
  txt2: string;
  /** 弱文字 --color-txt3 */
  txt3: string;
  /** 终端背景 --color-termbg（浅色主题也保持深色，因 xterm 用亮色 ANSI 前景） */
  termbg: string;
  /** 成功态 --color-ok（深色系用亮绿，浅色系用深绿） */
  ok: string;
  /** 警告态 --color-warn（深色系用亮琥珀，浅色系用深琥珀） */
  warn: string;
  /** 危险态 --color-danger（深色系用亮红，浅色系用深红） */
  danger: string;
  /** bg-termbg 深色块上的文字 --color-onterm；所有明暗系均使用亮色，保证终端块内文字恒可读 */
  onterm: string;
  /** 背景明暗系：dark / light。默认 dark。 */
  surface?: "dark" | "light";
  /** 该背景系推荐的强调色 id（切换背景时联动到匹配对比度的强调色）。 */
  accent?: string;
}

export const BACKGROUND_PRESETS: BackgroundPreset[] = [
  {
    // 默认：沿用 index.css @theme 中的原始取值
    id: "joker",
    name: "Joker 深色（默认）",
    bg: "#0b1016",
    panel: "#101822",
    raised: "#17212e",
    input: "#0d141c",
    line: "#1e2a38",
    linehi: "#35485e",
    txt1: "#e8eef5",
    txt2: "#9fb0c0",
    txt3: "#6b7c90",
    termbg: "#0a0e13",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#e8eef5",
  },
  {
    id: "midnight",
    name: "午夜蓝",
    bg: "#070b14",
    panel: "#0c1322",
    raised: "#131d30",
    input: "#090f1b",
    line: "#1a2740",
    linehi: "#2f4468",
    txt1: "#e6edf7",
    txt2: "#9aabc4",
    txt3: "#718299",
    termbg: "#050810",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#e8eef5",
  },
  {
    id: "graphite",
    name: "石墨灰",
    bg: "#101215",
    panel: "#191c20",
    raised: "#23272d",
    input: "#14171b",
    line: "#2b3038",
    linehi: "#474f5b",
    txt1: "#e9ecef",
    txt2: "#a7afb9",
    txt3: "#7d8691",
    termbg: "#0b0d0f",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#e8eef5",
  },
  {
    id: "deepgreen",
    name: "深墨绿",
    bg: "#08120f",
    panel: "#0d1b16",
    raised: "#14271f",
    input: "#0a1612",
    line: "#193328",
    linehi: "#2c5542",
    txt1: "#e4f0e9",
    txt2: "#9db9a9",
    txt3: "#6e8b79",
    termbg: "#050d0a",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#e8eef5",
  },
  {
    id: "violetnight",
    name: "紫夜",
    bg: "#0d0917",
    panel: "#161027",
    raised: "#211936",
    input: "#110b1d",
    line: "#2a2042",
    linehi: "#463768",
    txt1: "#eee9f7",
    txt2: "#b0a2c9",
    txt3: "#84759f",
    termbg: "#090613",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#e8eef5",
  },
  {
    id: "amberdusk",
    name: "琥珀暮色",
    bg: "#130f0a",
    panel: "#1c1710",
    raised: "#292116",
    input: "#16110b",
    line: "#332a1d",
    linehi: "#554632",
    txt1: "#f2ece1",
    txt2: "#bdae98",
    txt3: "#91816a",
    termbg: "#0d0a06",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#e8eef5",
  },
  {
    id: "nord",
    name: "北欧极光",
    bg: "#1c212b",
    panel: "#242b38",
    raised: "#2e3748",
    input: "#191e27",
    line: "#364154",
    linehi: "#4f5f7a",
    txt1: "#eceff4",
    txt2: "#b4c0d3",
    txt3: "#7d8ba3",
    termbg: "#151922",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#eceff4",
    accent: "cyan",
  },
  {
    id: "tokyo",
    name: "东京夜幕",
    bg: "#141622",
    panel: "#1a1d2e",
    raised: "#242840",
    input: "#11131e",
    line: "#2c314e",
    linehi: "#464f7a",
    txt1: "#e6ebff",
    txt2: "#a4afd6",
    txt3: "#727da6",
    termbg: "#0f111a",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#e6ebff",
    accent: "indigo",
  },
  {
    id: "obsidian",
    name: "纯黑曜石",
    bg: "#050608",
    panel: "#0c0e12",
    raised: "#151922",
    input: "#080a0d",
    line: "#1e2430",
    linehi: "#374154",
    txt1: "#f1f5f9",
    txt2: "#9aa5b6",
    txt3: "#687385",
    termbg: "#020304",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#f1f5f9",
    accent: "joker",
  },
  {
    id: "rosepine",
    name: "玫瑰松暗调",
    bg: "#14121f",
    panel: "#1c192b",
    raised: "#27233b",
    input: "#110f1a",
    line: "#332e4c",
    linehi: "#524a76",
    txt1: "#f0eaf7",
    txt2: "#b6abc9",
    txt3: "#82789a",
    termbg: "#0e0c17",
    ok: "#4ade80",
    warn: "#fbbf24",
    danger: "#f87171",
    onterm: "#f0eaf7",
    accent: "pink",
  },
  // ── 浅色系背景：终端保持深色，UI 文字改深色以保证对比度 ──
  {
    id: "lightfrost",
    name: "浅霜白（浅色）",
    bg: "#eef1f6",
    panel: "#ffffff",
    raised: "#e2e8f0",
    input: "#f8fafc",
    line: "#d3dbe6",
    linehi: "#a9b8cc",
    txt1: "#16202e",
    txt2: "#475569",
    txt3: "#7c8ba0",
    termbg: "#0f1420",
    ok: "#15803d",
    warn: "#b45309",
    danger: "#dc2626",
    onterm: "#e8eef5",
    surface: "light",
    accent: "joker-light",
  },
  {
    id: "lightwarm",
    name: "暖米白（浅色）",
    bg: "#f7f3ec",
    panel: "#fffdf9",
    raised: "#efe8dd",
    input: "#fdfaf4",
    line: "#e0d8ca",
    linehi: "#c1b39e",
    txt1: "#2a231c",
    txt2: "#6b5f52",
    txt3: "#9c8f80",
    termbg: "#1a1712",
    ok: "#15803d",
    warn: "#b45309",
    danger: "#dc2626",
    onterm: "#e8eef5",
    surface: "light",
    accent: "orange-light",
  },
  {
    id: "lightblue",
    name: "淡蓝灰（浅色）",
    bg: "#eef3fa",
    panel: "#ffffff",
    raised: "#dfe8f5",
    input: "#f7faff",
    line: "#cedcec",
    linehi: "#a3bcd9",
    txt1: "#14243a",
    txt2: "#4a6280",
    txt3: "#7e93ab",
    termbg: "#0f1826",
    ok: "#15803d",
    warn: "#b45309",
    danger: "#dc2626",
    onterm: "#e8eef5",
    surface: "light",
    accent: "blue-light",
  },
  {
    id: "lightgreen",
    name: "淡青灰（浅色）",
    bg: "#edf4f0",
    panel: "#fdfffe",
    raised: "#dcebe4",
    input: "#f6fbf8",
    line: "#c9ded4",
    linehi: "#9dbfb0",
    txt1: "#122b22",
    txt2: "#496b5d",
    txt3: "#7e9a8c",
    termbg: "#0a1712",
    ok: "#15803d",
    warn: "#b45309",
    danger: "#dc2626",
    onterm: "#e8eef5",
    surface: "light",
    accent: "joker-light",
  },
  {
    id: "lightpaper",
    name: "极简纸白（浅色）",
    bg: "#f5f7fa",
    panel: "#ffffff",
    raised: "#eaeef4",
    input: "#f9fafc",
    line: "#d8dfe9",
    linehi: "#aeb9ca",
    txt1: "#111827",
    txt2: "#4b5563",
    txt3: "#7c8696",
    termbg: "#0f141e",
    ok: "#15803d",
    warn: "#b45309",
    danger: "#dc2626",
    onterm: "#e8eef5",
    surface: "light",
    accent: "blue-light",
  },
  {
    id: "lightlavender",
    name: "浅薰衣草（浅色）",
    bg: "#f3f1fa",
    panel: "#fdfcff",
    raised: "#e6e1f5",
    input: "#f9f7fe",
    line: "#d6ceec",
    linehi: "#b0a3d4",
    txt1: "#1e1635",
    txt2: "#574a7a",
    txt3: "#877ba8",
    termbg: "#120e1f",
    ok: "#15803d",
    warn: "#b45309",
    danger: "#dc2626",
    onterm: "#e8eef5",
    surface: "light",
    accent: "violet-light",
  },
];

export const DEFAULT_BACKGROUND = "joker";

/** 该背景系是否为浅色（用于设置页过滤强调色、决定联动）。 */
export function isLightBackground(id: string | undefined): boolean {
  return getBackground(id).surface === "light";
}

/** 背景预设推荐的强调色 id（浅色背景配套深色强调，保证对比度）。 */
export function accentForBackground(id: string | undefined): string {
  return getBackground(id).accent ?? "joker";
}

/** 按 id 取预设（未知 id 回退默认深蓝，兼容旧配置）。 */
export function getBackground(id: string | undefined): BackgroundPreset {
  return (
    BACKGROUND_PRESETS.find((b) => b.id === id) ??
    BACKGROUND_PRESETS.find((b) => b.id === DEFAULT_BACKGROUND)!
  );
}

// 文件类型图标语义色：深色背景用亮色、浅色背景用深色变体，均满足图形元素 ≥3:1 的对比要求。
// 与 ok/warn/danger/onterm 的差别只是这些色值对所有同系背景一致，故不必写进每个预设。
const ICON_TOKENS_DARK: Record<string, string> = {
  "--color-icon-orange": "#fb923c",
  "--color-icon-blue": "#6cb2f0",
  "--color-icon-indigo": "#818cf8",
  "--color-icon-pink": "#f472b6",
  "--color-icon-purple": "#c39be8",
};
const ICON_TOKENS_LIGHT: Record<string, string> = {
  "--color-icon-orange": "#c2410c",
  "--color-icon-blue": "#1d4ed8",
  "--color-icon-indigo": "#4338ca",
  "--color-icon-pink": "#be185d",
  "--color-icon-purple": "#6d28d9",
};

/** 立即把背景配色应用到整个文档（直接覆盖 Tailwind 的 --color-* 令牌）。 */
export function applyBackground(id: string | undefined) {
  const p = getBackground(id);
  const root = document.documentElement;
  const map: Record<string, string> = {
    "--color-bg": p.bg,
    "--color-panel": p.panel,
    "--color-raised": p.raised,
    "--color-input": p.input,
    "--color-line": p.line,
    "--color-linehi": p.linehi,
    "--color-txt1": p.txt1,
    "--color-txt2": p.txt2,
    "--color-txt3": p.txt3,
    "--color-termbg": p.termbg,
    // 状态色必须随背景明暗系切换，浅底上继续使用 #4ade80 等亮色会跌到 1.7~2.8:1。
    "--color-ok": p.ok,
    "--color-warn": p.warn,
    "--color-danger": p.danger,
    // 终端辅助块恒为深色底，前景恒为亮色，与 UI 明暗系无关。
    "--color-onterm": p.onterm,
    ...(p.surface === "light" ? ICON_TOKENS_LIGHT : ICON_TOKENS_DARK),
  };
  for (const [k, v] of Object.entries(map)) root.style.setProperty(k, v);
}
