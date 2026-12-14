// 终端默认等宽字体栈：优先编程字体，中文交给 CJK fallback（xterm 会逐字符回退，
// 缺字时不会整行变成方框）。设置页可覆盖，留空即使用此默认值。
export const DEFAULT_TERM_FONT =
  '"Cascadia Code", "JetBrains Mono", Consolas, "Microsoft YaHei UI", "PingFang SC", "Noto Sans CJK SC", monospace';

// 终端配色方案库：18 套经典主题（xterm.js theme 参数）。
// 透明度/选区/光标颜色随方案走；前端即选即生效。
// 另提供 applyTermThemeTokens() 把主题前景/背景同步到 UI 令牌，供 bg-termbg 辅助块使用。

export interface TermTheme {
  id: string;
  name: string;
  dark: boolean;
  colors: {
    bg: string;
    fg: string;
    cursor: string;
    selection: string;
    black: string;
    red: string;
    green: string;
    yellow: string;
    blue: string;
    magenta: string;
    cyan: string;
    white: string;
    brightBlack: string;
    brightRed: string;
    brightGreen: string;
    brightYellow: string;
    brightBlue: string;
    brightMagenta: string;
    brightCyan: string;
    brightWhite: string;
  };
}

export const TERM_THEMES: TermTheme[] = [
  {
    id: "joker-dark",
    name: "Joker Dark（默认）",
    dark: true,
    colors: {
      bg: "#0a0e13",
      fg: "#d8e2ec",
      cursor: "#2dd4a7",
      selection: "#2dd4a7",
      black: "#0a0e13",
      red: "#f87171",
      green: "#4ade80",
      yellow: "#fbbf24",
      blue: "#60a5fa",
      magenta: "#c084fc",
      cyan: "#2dd4bf",
      white: "#d8e2ec",
      brightBlack: "#64748b",
      brightRed: "#fca5a5",
      brightGreen: "#86efac",
      brightYellow: "#fde047",
      brightBlue: "#93c5fd",
      brightMagenta: "#d8b4fe",
      brightCyan: "#5eead4",
      brightWhite: "#f8fafc",
    },
  },
  {
    id: "soft-slate",
    name: "护眼青灰 (Soft Slate)",
    dark: true,
    colors: {
      bg: "#1c222b",
      fg: "#cbd5e1",
      cursor: "#5eead4",
      selection: "#4b6b8a",
      black: "#242c37",
      red: "#e07a7a",
      green: "#7bc696",
      yellow: "#dfc17b",
      blue: "#7aa8d9",
      magenta: "#b89ad4",
      cyan: "#6ec4c0",
      white: "#cbd5e1",
      brightBlack: "#7b8a9e",
      brightRed: "#eb9a9a",
      brightGreen: "#9ad6af",
      brightYellow: "#ebd399",
      brightBlue: "#9bc0e6",
      brightMagenta: "#ccb4e2",
      brightCyan: "#8fd6d2",
      brightWhite: "#e2e8f0",
    },
  },
  {
    id: "forest-night",
    name: "松林护眼 (Forest Night)",
    dark: true,
    colors: {
      bg: "#1d2622",
      fg: "#cfd9cf",
      cursor: "#8cc49e",
      selection: "#3f5d4d",
      black: "#25302b",
      red: "#dc827b",
      green: "#8cc49e",
      yellow: "#d8be7e",
      blue: "#7db2b8",
      magenta: "#c29bb8",
      cyan: "#7cc2ac",
      white: "#cfd9cf",
      brightBlack: "#7e9185",
      brightRed: "#e7a19b",
      brightGreen: "#a7d4b5",
      brightYellow: "#e5d09c",
      brightBlue: "#9cc6cb",
      brightMagenta: "#d4b5cc",
      brightCyan: "#9ad4c2",
      brightWhite: "#e4ece4",
    },
  },
  {
    id: "warm-espresso",
    name: "暖咖护眼 (Warm Espresso)",
    dark: true,
    colors: {
      bg: "#241f1c",
      fg: "#dad2c8",
      cursor: "#e0a972",
      selection: "#665242",
      black: "#2e2824",
      red: "#dc7f72",
      green: "#8ec08c",
      yellow: "#dfb874",
      blue: "#7ea8c9",
      magenta: "#c496b4",
      cyan: "#7cbab0",
      white: "#dad2c8",
      brightBlack: "#8f8377",
      brightRed: "#e89d92",
      brightGreen: "#aad1a8",
      brightYellow: "#ebd096",
      brightBlue: "#9ec0da",
      brightMagenta: "#d6b2c9",
      brightCyan: "#9bcfc6",
      brightWhite: "#ece5dc",
    },
  },
  {
    id: "twilight-blue",
    name: "暮蓝护眼 (Twilight Blue)",
    dark: true,
    colors: {
      bg: "#1b2333",
      fg: "#cdd7e6",
      cursor: "#7eb6f2",
      selection: "#46628a",
      black: "#232d40",
      red: "#df808a",
      green: "#7dc69c",
      yellow: "#dfc27e",
      blue: "#7eb6f2",
      magenta: "#b89ce0",
      cyan: "#70c4d4",
      white: "#cdd7e6",
      brightBlack: "#7c8ca6",
      brightRed: "#eba0a8",
      brightGreen: "#9dd6b5",
      brightYellow: "#ecd59c",
      brightBlue: "#9ecaf7",
      brightMagenta: "#ccb7ec",
      brightCyan: "#92d6e2",
      brightWhite: "#e5ecf5",
    },
  },
  {
    id: "warm-paper",
    name: "暖纸米白 (Warm Paper)",
    dark: false,
    colors: {
      bg: "#f6f1e7",
      fg: "#3b352c",
      cursor: "#b86b35",
      selection: "#d6c3a5",
      black: "#3b352c",
      red: "#b84a45",
      green: "#477d56",
      yellow: "#9c6d24",
      blue: "#396a94",
      magenta: "#855285",
      cyan: "#327a78",
      white: "#7d7466",
      brightBlack: "#8c8273",
      brightRed: "#cc5c56",
      brightGreen: "#559165",
      brightYellow: "#b07d2c",
      brightBlue: "#457ca8",
      brightMagenta: "#996299",
      brightCyan: "#3d8f8c",
      brightWhite: "#26221c",
    },
  },
  {
    id: "sage-light",
    name: "豆沙浅绿 (Sage Mist)",
    dark: false,
    colors: {
      bg: "#edf3ee",
      fg: "#2a3830",
      cursor: "#3a7d5c",
      selection: "#bdd6c4",
      black: "#2a3830",
      red: "#b34b4b",
      green: "#347851",
      yellow: "#946c26",
      blue: "#356a8f",
      magenta: "#7e548a",
      cyan: "#2c7873",
      white: "#6c7d73",
      brightBlack: "#7c8e83",
      brightRed: "#c75d5d",
      brightGreen: "#428c61",
      brightYellow: "#a87d32",
      brightBlue: "#437ca3",
      brightMagenta: "#91659e",
      brightCyan: "#388c86",
      brightWhite: "#1c2620",
    },
  },
  {
    id: "soft-daylight",
    name: "柔白浅灰 (Soft Daylight)",
    dark: false,
    colors: {
      bg: "#f2f4f7",
      fg: "#2d3540",
      cursor: "#3b76b8",
      selection: "#c4d6ea",
      black: "#2d3540",
      red: "#ba4a52",
      green: "#3a7c58",
      yellow: "#9a6c22",
      blue: "#3469a3",
      magenta: "#805294",
      cyan: "#2b7885",
      white: "#6e7a8a",
      brightBlack: "#7e8a9a",
      brightRed: "#cc5c64",
      brightGreen: "#488f68",
      brightYellow: "#ad7c2e",
      brightBlue: "#427ab8",
      brightMagenta: "#9464a8",
      brightCyan: "#378c9a",
      brightWhite: "#1b2028",
    },
  },
  {
    id: "high-contrast-dark",
    name: "高对比深色 (High Contrast)",
    dark: true,
    colors: {
      bg: "#06090f",
      fg: "#f1f5f9",
      cursor: "#38bdf8",
      selection: "#0ea5e9",
      black: "#0f172a",
      red: "#fb7185",
      green: "#34d399",
      yellow: "#facc15",
      blue: "#38bdf8",
      magenta: "#e879f9",
      cyan: "#22d3ee",
      white: "#e2e8f0",
      brightBlack: "#94a3b8",
      brightRed: "#fda4af",
      brightGreen: "#6ee7b7",
      brightYellow: "#fef08a",
      brightBlue: "#7dd3fc",
      brightMagenta: "#f0abfc",
      brightCyan: "#67e8f9",
      brightWhite: "#ffffff",
    },
  },
  {
    id: "high-contrast-light",
    name: "高对比浅色 (High Contrast)",
    dark: false,
    colors: {
      bg: "#fcfcfd",
      fg: "#0f172a",
      cursor: "#0284c7",
      selection: "#0284c7",
      black: "#0f172a",
      red: "#be123c",
      green: "#047857",
      yellow: "#b45309",
      blue: "#0369a1",
      magenta: "#7e22ce",
      cyan: "#0e7490",
      white: "#475569",
      brightBlack: "#64748b",
      brightRed: "#e11d48",
      brightGreen: "#059669",
      brightYellow: "#d97706",
      brightBlue: "#0284c7",
      brightMagenta: "#9333ea",
      brightCyan: "#0891b2",
      brightWhite: "#020617",
    },
  },
  {
    id: "cyber-vivid",
    name: "极客鲜彩 (Vivid Dark)",
    dark: true,
    colors: {
      bg: "#0b1120",
      fg: "#e6edf7",
      cursor: "#00f5d4",
      selection: "#06b6d4",
      black: "#111827",
      red: "#ff5c8a",
      green: "#00e676",
      yellow: "#ffd166",
      blue: "#4cc9f0",
      magenta: "#c77dff",
      cyan: "#00f5d4",
      white: "#e2e8f0",
      brightBlack: "#7b8ca8",
      brightRed: "#ff85a1",
      brightGreen: "#69f0ae",
      brightYellow: "#ffe066",
      brightBlue: "#80d8ff",
      brightMagenta: "#e0aaff",
      brightCyan: "#72efdd",
      brightWhite: "#ffffff",
    },
  },
  {
    id: "dracula",
    name: "Dracula",
    dark: true,
    colors: {
      bg: "#282a36",
      fg: "#f8f8f2",
      cursor: "#f8f8f0",
      selection: "#44475a",
      black: "#21222c",
      red: "#ff5555",
      green: "#50fa7b",
      yellow: "#f1fa8c",
      blue: "#bd93f9",
      magenta: "#ff79c6",
      cyan: "#8be9fd",
      white: "#f8f8f2",
      brightBlack: "#6272a4",
      brightRed: "#ff6e6e",
      brightGreen: "#69ff94",
      brightYellow: "#ffffa5",
      brightBlue: "#d6acff",
      brightMagenta: "#ff92df",
      brightCyan: "#a8ffff",
      brightWhite: "#ffffff",
    },
  },
  {
    id: "one-dark",
    name: "One Dark Pro",
    dark: true,
    colors: {
      bg: "#282c34",
      fg: "#abb2bf",
      cursor: "#528bff",
      selection: "#3e4451",
      black: "#282c34",
      red: "#e06c75",
      green: "#98c379",
      yellow: "#d19a66",
      blue: "#61afef",
      magenta: "#c678dd",
      cyan: "#56b6c2",
      white: "#abb2bf",
      brightBlack: "#5c6370",
      brightRed: "#e06c75",
      brightGreen: "#98c379",
      brightYellow: "#d19a66",
      brightBlue: "#61afef",
      brightMagenta: "#c678dd",
      brightCyan: "#56b6c2",
      brightWhite: "#ffffff",
    },
  },
  {
    id: "nord",
    name: "Nord",
    dark: true,
    colors: {
      bg: "#2e3440",
      fg: "#d8dee9",
      cursor: "#88c0d0",
      selection: "#434c5e",
      black: "#3b4252",
      red: "#bf616a",
      green: "#a3be8c",
      yellow: "#ebcb8b",
      blue: "#81a1c1",
      magenta: "#b48ead",
      cyan: "#88c0d0",
      white: "#e5e9f0",
      brightBlack: "#4c566a",
      brightRed: "#bf616a",
      brightGreen: "#a3be8c",
      brightYellow: "#ebcb8b",
      brightBlue: "#81a1c1",
      brightMagenta: "#b48ead",
      brightCyan: "#8fbcbb",
      brightWhite: "#eceff4",
    },
  },
  {
    id: "tokyo-night",
    name: "Tokyo Night",
    dark: true,
    colors: {
      bg: "#1a1b26",
      fg: "#c0caf5",
      cursor: "#c0caf5",
      selection: "#33467c",
      black: "#15161e",
      red: "#f7768e",
      green: "#9ece6a",
      yellow: "#e0af68",
      blue: "#7aa2f7",
      magenta: "#bb9af7",
      cyan: "#7dcfff",
      white: "#a9b1d6",
      brightBlack: "#414868",
      brightRed: "#f7768e",
      brightGreen: "#9ece6a",
      brightYellow: "#e0af68",
      brightBlue: "#7aa2f7",
      brightMagenta: "#bb9af7",
      brightCyan: "#7dcfff",
      brightWhite: "#c0caf5",
    },
  },
  {
    id: "gruvbox-dark",
    name: "Gruvbox Dark",
    dark: true,
    colors: {
      bg: "#282828",
      fg: "#ebdbb2",
      cursor: "#ebdbb2",
      selection: "#504945",
      black: "#282828",
      red: "#cc241d",
      green: "#98971a",
      yellow: "#d79921",
      blue: "#458588",
      magenta: "#b16286",
      cyan: "#689d6a",
      white: "#a89984",
      brightBlack: "#928374",
      brightRed: "#fb4934",
      brightGreen: "#b8bb26",
      brightYellow: "#fabd2f",
      brightBlue: "#83a598",
      brightMagenta: "#d3869b",
      brightCyan: "#8ec07c",
      brightWhite: "#ebdbb2",
    },
  },
  {
    id: "monokai",
    name: "Monokai Pro",
    dark: true,
    colors: {
      bg: "#272822",
      fg: "#f8f8f2",
      cursor: "#f8f8f0",
      selection: "#49483e",
      black: "#272822",
      red: "#f92672",
      green: "#a6e22e",
      yellow: "#f4bf75",
      blue: "#66d9ef",
      magenta: "#ae81ff",
      cyan: "#a1efe4",
      white: "#f8f8f2",
      brightBlack: "#75715e",
      brightRed: "#f92672",
      brightGreen: "#a6e22e",
      brightYellow: "#f4bf75",
      brightBlue: "#66d9ef",
      brightMagenta: "#ae81ff",
      brightCyan: "#a1efe4",
      brightWhite: "#f9f8f5",
    },
  },
  {
    id: "solarized-dark",
    name: "Solarized Dark",
    dark: true,
    colors: {
      bg: "#002b36",
      fg: "#839496",
      cursor: "#93a1a1",
      selection: "#073642",
      black: "#002b36",
      red: "#dc322f",
      green: "#859900",
      yellow: "#b58900",
      blue: "#268bd2",
      magenta: "#d33682",
      cyan: "#2aa198",
      white: "#eee8d5",
      brightBlack: "#083f4d",
      brightRed: "#cb4b16",
      brightGreen: "#586e75",
      brightYellow: "#657b83",
      brightBlue: "#839496",
      brightMagenta: "#6c71c4",
      brightCyan: "#93a1a1",
      brightWhite: "#fdf6e3",
    },
  },
  {
    id: "catppuccin-mocha",
    name: "Catppuccin Mocha",
    dark: true,
    colors: {
      bg: "#1e1e2e",
      fg: "#cdd6f4",
      cursor: "#f5e0dc",
      selection: "#45475a",
      black: "#45475a",
      red: "#f38ba8",
      green: "#a6e3a1",
      yellow: "#f9e2af",
      blue: "#89b4fa",
      magenta: "#f5c2e7",
      cyan: "#94e2d5",
      white: "#bac2de",
      brightBlack: "#585b70",
      brightRed: "#f38ba8",
      brightGreen: "#a6e3a1",
      brightYellow: "#f9e2af",
      brightBlue: "#89b4fa",
      brightMagenta: "#f5c2e7",
      brightCyan: "#94e2d5",
      brightWhite: "#a6adc8",
    },
  },
  {
    id: "everforest-dark",
    name: "Everforest Dark",
    dark: true,
    colors: {
      bg: "#2d353b",
      fg: "#d3c6aa",
      cursor: "#d3c6aa",
      selection: "#4a555e",
      black: "#343f44",
      red: "#e67e80",
      green: "#a7c080",
      yellow: "#dbbc7f",
      blue: "#7fbbb3",
      magenta: "#d699b6",
      cyan: "#83c092",
      white: "#d3c6aa",
      brightBlack: "#3d484d",
      brightRed: "#e67e80",
      brightGreen: "#a7c080",
      brightYellow: "#dbbc7f",
      brightBlue: "#7fbbb3",
      brightMagenta: "#d699b6",
      brightCyan: "#83c092",
      brightWhite: "#d3c6aa",
    },
  },
  {
    id: "solarized-light",
    name: "Solarized Light",
    dark: false,
    colors: {
      bg: "#fdf6e3",
      fg: "#657b83",
      cursor: "#586e75",
      selection: "#eee8d5",
      black: "#eee8d5",
      red: "#dc322f",
      green: "#859900",
      yellow: "#b58900",
      blue: "#268bd2",
      magenta: "#d33682",
      cyan: "#2aa198",
      white: "#93a1a1",
      brightBlack: "#fdf6e3",
      brightRed: "#cb4b16",
      brightGreen: "#93a1a1",
      brightYellow: "#839496",
      brightBlue: "#657b83",
      brightMagenta: "#6c71c4",
      brightCyan: "#586e75",
      brightWhite: "#002b36",
    },
  },
  {
    id: "github-light",
    name: "GitHub Light",
    dark: false,
    colors: {
      bg: "#ffffff",
      fg: "#24292f",
      cursor: "#0969da",
      selection: "#b6d7ff",
      black: "#24292f",
      red: "#cf222e",
      green: "#116329",
      yellow: "#bf8700",
      blue: "#0969da",
      magenta: "#8250df",
      cyan: "#1b7c83",
      white: "#6e7781",
      brightBlack: "#57606a",
      brightRed: "#a40e26",
      brightGreen: "#1a7f37",
      brightYellow: "#9a6700",
      brightBlue: "#218bff",
      brightMagenta: "#a475f9",
      brightCyan: "#3192aa",
      brightWhite: "#8c959f",
    },
  },
  {
    id: "kanagawa",
    name: "Kanagawa",
    dark: true,
    colors: {
      bg: "#1f1f28",
      fg: "#dcd7ba",
      cursor: "#c8c093",
      selection: "#494464",
      black: "#16161d",
      red: "#e46876",
      green: "#98bb6c",
      yellow: "#e6c384",
      blue: "#7e9cd8",
      magenta: "#957fb8",
      cyan: "#6a9fb5",
      white: "#dcd7ba",
      brightBlack: "#727169",
      brightRed: "#f0747f",
      brightGreen: "#b8d98c",
      brightYellow: "#f2d28f",
      brightBlue: "#9ab6ef",
      brightMagenta: "#b39ad6",
      brightCyan: "#8bbcd1",
      brightWhite: "#f2ece0",
    },
  },
  {
    id: "ayu-mirage",
    name: "Ayu Mirage",
    dark: true,
    colors: {
      bg: "#1f2430",
      fg: "#cbccc6",
      cursor: "#ffcc66",
      selection: "#34405c",
      black: "#141821",
      red: "#f07178",
      green: "#c2d94c",
      yellow: "#ffcc66",
      blue: "#59b2db",
      magenta: "#c792ea",
      cyan: "#7ce0c3",
      white: "#cbccc6",
      brightBlack: "#5c6773",
      brightRed: "#ff8b8e",
      brightGreen: "#d5e865",
      brightYellow: "#ffd97d",
      brightBlue: "#7cc4ef",
      brightMagenta: "#d7a9f5",
      brightCyan: "#9af0d6",
      brightWhite: "#e6e6e6",
    },
  },
  {
    id: "night-owl",
    name: "Night Owl",
    dark: true,
    colors: {
      bg: "#011627",
      fg: "#d6deeb",
      cursor: "#72f1b8",
      selection: "#1d3b53",
      black: "#011627",
      red: "#ef5350",
      green: "#22da6e",
      yellow: "#addb67",
      blue: "#82aaff",
      magenta: "#c792ea",
      cyan: "#21c7a8",
      white: "#d6deeb",
      brightBlack: "#5f7e97",
      brightRed: "#ff5874",
      brightGreen: "#a5e075",
      brightYellow: "#ecc48d",
      brightBlue: "#82aaff",
      brightMagenta: "#e0aaff",
      brightCyan: "#7fdbca",
      brightWhite: "#e6f1ff",
    },
  },
  {
    id: "catppuccin-latte",
    name: "Catppuccin Latte",
    dark: false,
    colors: {
      bg: "#eff1f5",
      fg: "#4c4f69",
      cursor: "#dc8a0e",
      selection: "#ccd0da",
      black: "#ccd0da",
      red: "#d20f39",
      green: "#40a02b",
      yellow: "#df8e1d",
      blue: "#1e66f5",
      magenta: "#ea76cb",
      cyan: "#179299",
      white: "#7c7f93",
      brightBlack: "#9ca0b0",
      brightRed: "#d20f39",
      brightGreen: "#40a02b",
      brightYellow: "#df8e1d",
      brightBlue: "#1e66f5",
      brightMagenta: "#ea76cb",
      brightCyan: "#179299",
      brightWhite: "#4c4f69",
    },
  },
  {
    id: "gruvbox-light",
    name: "Gruvbox Light",
    dark: false,
    colors: {
      bg: "#fbf1c7",
      fg: "#3c3836",
      cursor: "#af3a03",
      selection: "#d5c4a1",
      black: "#fbf1c7",
      red: "#9d0006",
      green: "#797403",
      yellow: "#af3a03",
      blue: "#076678",
      magenta: "#8f3f71",
      cyan: "#427b58",
      white: "#7c6f64",
      brightBlack: "#bdae93",
      brightRed: "#cc241d",
      brightGreen: "#98971a",
      brightYellow: "#d79921",
      brightBlue: "#458588",
      brightMagenta: "#b16286",
      brightCyan: "#689d6a",
      brightWhite: "#3c3836",
    },
  },
  {
    id: "one-light",
    name: "One Light",
    dark: false,
    colors: {
      bg: "#fafafa",
      fg: "#383a42",
      cursor: "#526eff",
      selection: "#d7d9e0",
      black: "#383a42",
      red: "#e45649",
      green: "#50a14f",
      yellow: "#c18401",
      blue: "#4078f2",
      magenta: "#a626a4",
      cyan: "#0184bc",
      white: "#a0a1a7",
      brightBlack: "#4f525e",
      brightRed: "#e45649",
      brightGreen: "#50a14f",
      brightYellow: "#c18401",
      brightBlue: "#4078f2",
      brightMagenta: "#a626a4",
      brightCyan: "#0184bc",
      brightWhite: "#090a0b",
    },
  },
];

/** 虚拟主题 ID：跟随界面明暗自动切换高对比深色 / 浅色终端主题。 */
export const AUTO_TERM_THEME_ID = "auto";

/** 按 id 取主题（未知 id 回退默认）。 */
export function getTermTheme(id: string | undefined): TermTheme {
  return (
    TERM_THEMES.find((t) => t.id === id) ??
    TERM_THEMES.find((t) => t.id === "joker-dark")!
  );
}

/** 结合当前界面明暗解析最终终端主题：支持 "auto" 随界面自动切换护眼深/浅主题。 */
export function resolveTermTheme(
  id: string | undefined,
  uiLight: boolean,
): TermTheme {
  if (id === AUTO_TERM_THEME_ID) {
    return getTermTheme(uiLight ? "warm-paper" : "soft-slate");
  }
  return getTermTheme(id);
}

/**
 * 令牌层一致性辅助（可选调用）：把终端主题的前景/背景同步到 UI 令牌，
 * 使 bg-termbg 辅助块与当前 xterm 主题的明暗系一致。
 *
 * 默认情况下不需要调用：backgrounds.ts 的 applyBackground() 会写入恒为深色的
 * --color-termbg 与恒为亮色的 --color-onterm，text-onterm 在任意 UI 背景下都可读。
 * 若产品希望浅色终端主题（如 GitHub Light）时辅助块也变浅，则在应用终端主题后调用
 * 本函数；它会按主题反转前景色，调用顺序应在 applyBackground() 之后（或每次主题变更时
 * 同时重设），避免背景切换后残留上一个主题的 onterm 值。
 * 同时暴露 --term-fg / --term-bg 别名，方便组件直接读取终端主题色。
 */
export function applyTermThemeTokens(t: TermTheme) {
  const root = document.documentElement;
  root.style.setProperty("--color-termbg", t.colors.bg);
  root.style.setProperty("--color-onterm", t.colors.fg);
  root.style.setProperty("--term-bg", t.colors.bg);
  root.style.setProperty("--term-fg", t.colors.fg);
}

/** 把 hex 颜色转为带透明度的 rgba，避免选区变成生硬的纯色实心块。 */
function hexWithAlpha(hex: string, alpha: number): string {
  const clean = hex.trim().replace(/^#/, "");
  if (clean.length === 6) {
    const r = parseInt(clean.slice(0, 2), 16);
    const g = parseInt(clean.slice(2, 4), 16);
    const b = parseInt(clean.slice(4, 6), 16);
    if (!Number.isNaN(r) && !Number.isNaN(g) && !Number.isNaN(b)) {
      return `rgba(${r}, ${g}, ${b}, ${alpha})`;
    }
  } else if (clean.length === 8) {
    const r = parseInt(clean.slice(0, 2), 16);
    const g = parseInt(clean.slice(2, 4), 16);
    const b = parseInt(clean.slice(4, 6), 16);
    const a = parseInt(clean.slice(6, 8), 16) / 255;
    if (!Number.isNaN(r) && !Number.isNaN(g) && !Number.isNaN(b) && !Number.isNaN(a)) {
      return `rgba(${r}, ${g}, ${b}, ${Math.min(1, Math.max(0.12, +(a * alpha).toFixed(2)))})`;
    }
  }
  return hex;
}

function parseHexRgb(hex: string): [number, number, number] | null {
  const clean = hex.trim().replace(/^#/, "");
  if (clean.length !== 6 && clean.length !== 8) return null;
  const r = parseInt(clean.slice(0, 2), 16);
  const g = parseInt(clean.slice(2, 4), 16);
  const b = parseInt(clean.slice(4, 6), 16);
  if (Number.isNaN(r) || Number.isNaN(g) || Number.isNaN(b)) return null;
  return [r, g, b];
}

/** 选区色规范化：柔和通透、辨识清晰且不刺眼，保留文字舒适可读性。 */
function buildSelectionColors(t: TermTheme): {
  active: string;
  inactive: string;
  fg: string;
} {
  const raw = t.colors.selection.trim();
  const rgb = parseHexRgb(raw);
  const fg = t.dark ? "#f1f5f9" : "#1e293b";
  if (!rgb) return { active: raw, inactive: raw, fg };

  let [r, g, b] = rgb;
  if (t.dark) {
    const lum = 0.299 * r + 0.587 * g + 0.114 * b;
    const accent = parseHexRgb(t.colors.cursor) ?? parseHexRgb(t.colors.blue);
    if (lum < 115 && accent) {
      r = Math.round(r * 0.65 + accent[0] * 0.35);
      g = Math.round(g * 0.65 + accent[1] * 0.35);
      b = Math.round(b * 0.65 + accent[2] * 0.35);
    }
    return {
      active: `rgba(${r}, ${g}, ${b}, 0.42)`,
      inactive: `rgba(${r}, ${g}, ${b}, 0.22)`,
      fg,
    };
  }

  return {
    active: `rgba(${r}, ${g}, ${b}, 0.45)`,
    inactive: `rgba(${r}, ${g}, ${b}, 0.24)`,
    fg,
  };
}

/** xterm.js ITheme 形状转换。 */
export function toXtermTheme(t: TermTheme) {
  const sel = buildSelectionColors(t);
  return {
    background: t.colors.bg,
    foreground: t.colors.fg,
    cursor: t.colors.cursor,
    cursorAccent: t.colors.bg,
    selectionBackground: sel.active,
    selectionInactiveBackground: sel.inactive,
    selectionForeground: sel.fg,
    black: t.colors.black,
    red: t.colors.red,
    green: t.colors.green,
    yellow: t.colors.yellow,
    blue: t.colors.blue,
    magenta: t.colors.magenta,
    cyan: t.colors.cyan,
    white: t.colors.white,
    brightBlack: t.colors.brightBlack,
    brightRed: t.colors.brightRed,
    brightGreen: t.colors.brightGreen,
    brightYellow: t.colors.brightYellow,
    brightBlue: t.colors.brightBlue,
    brightMagenta: t.colors.brightMagenta,
    brightCyan: t.colors.brightCyan,
    brightWhite: t.colors.brightWhite,
  };
}
