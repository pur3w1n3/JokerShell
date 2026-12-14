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
      fg: "#c3d0dc",
      cursor: "#2dd4a7",
      selection: "#2dd4a740",
      black: "#0a0e13",
      red: "#e2685a",
      green: "#63c07f",
      yellow: "#d9a13f",
      blue: "#5aa2e0",
      magenta: "#b48ee0",
      cyan: "#3ecfa6",
      white: "#c3d0dc",
      brightBlack: "#5c6c7c",
      brightRed: "#ff8a7a",
      brightGreen: "#8fe0a8",
      brightYellow: "#ffcf70",
      brightBlue: "#8ec2ff",
      brightMagenta: "#d9b3ff",
      brightCyan: "#7ff0cf",
      brightWhite: "#eef4fa",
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

/** 按 id 取主题（未知 id 回退默认）。 */
export function getTermTheme(id: string | undefined): TermTheme {
  return (
    TERM_THEMES.find((t) => t.id === id) ??
    TERM_THEMES.find((t) => t.id === "joker-dark")!
  );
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

/** 选区色规范化：6 位实心 hex 转为通透半透明选区，8 位带 alpha 的保留原通透感。 */
function buildSelectionColors(t: TermTheme): {
  active: string;
  inactive: string;
} {
  const raw = t.colors.selection.trim();
  const hexLen = raw.startsWith("#") ? raw.length - 1 : 0;
  if (hexLen === 8) {
    return {
      active: hexWithAlpha(raw, 1),
      inactive: hexWithAlpha(raw, 0.55),
    };
  }
  if (hexLen === 6) {
    // 深色主题用 0.46 透明度保留 ANSI 语法高亮，浅色主题用 0.58 保证清晰度
    const activeAlpha = t.dark ? 0.46 : 0.58;
    const inactiveAlpha = t.dark ? 0.24 : 0.32;
    return {
      active: hexWithAlpha(raw, activeAlpha),
      inactive: hexWithAlpha(raw, inactiveAlpha),
    };
  }
  return { active: raw, inactive: raw };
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
