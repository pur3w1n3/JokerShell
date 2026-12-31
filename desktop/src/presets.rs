//! Static theme presets ported 1:1 from `ui/src/lib/{backgrounds,accents,termThemes}.ts`.
//! Hex strings are converted to Slint colors by `app.rs`.
#![allow(dead_code)]

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct BackgroundPreset {
    pub id: &'static str,
    pub name: &'static str,
    /// Dark (`false`) / light (`true`) surface family.
    pub light: bool,
    pub bg: &'static str,
    pub panel: &'static str,
    pub raised: &'static str,
    pub input: &'static str,
    pub line: &'static str,
    pub linehi: &'static str,
    pub txt1: &'static str,
    pub txt2: &'static str,
    pub txt3: &'static str,
    pub termbg: &'static str,
    pub ok: &'static str,
    pub warn: &'static str,
    pub danger: &'static str,
    pub onterm: &'static str,
    /// Recommended accent preset id for this background.
    pub accent: &'static str,
}

pub const BACKGROUNDS: [BackgroundPreset; 24] = [
    BackgroundPreset {
        id: "joker",
        name: "Joker 深色",
        light: false,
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
        accent: "joker",
    },
    BackgroundPreset {
        id: "midnight",
        name: "午夜蓝",
        light: false,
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
        accent: "joker",
    },
    BackgroundPreset {
        id: "graphite",
        name: "石墨灰",
        light: false,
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
        accent: "joker",
    },
    BackgroundPreset {
        id: "deepgreen",
        name: "深墨绿",
        light: false,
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
        accent: "joker",
    },
    BackgroundPreset {
        id: "violetnight",
        name: "紫夜",
        light: false,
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
        accent: "joker",
    },
    BackgroundPreset {
        id: "amberdusk",
        name: "琥珀暮色",
        light: false,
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
        accent: "joker",
    },
    BackgroundPreset {
        id: "nord",
        name: "北欧极光",
        light: false,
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
    BackgroundPreset {
        id: "tokyo",
        name: "东京夜幕",
        light: false,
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
    BackgroundPreset {
        id: "obsidian",
        name: "纯黑曜石",
        light: false,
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
    BackgroundPreset {
        id: "rosepine",
        name: "玫瑰松暗调",
        light: false,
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
    BackgroundPreset {
        id: "oceanic",
        name: "深海蓝鲸",
        light: false,
        bg: "#09141d",
        panel: "#0f1f2c",
        raised: "#172d3f",
        input: "#0b1822",
        line: "#1d384d",
        linehi: "#325b7a",
        txt1: "#e6f2fa",
        txt2: "#99b7cc",
        txt3: "#6889a1",
        termbg: "#071018",
        ok: "#4ade80",
        warn: "#fbbf24",
        danger: "#f87171",
        onterm: "#e6f2fa",
        accent: "cyan",
    },
    BackgroundPreset {
        id: "catppuccin",
        name: "摩卡夜色",
        light: false,
        bg: "#181825",
        panel: "#1e1e2e",
        raised: "#292a3d",
        input: "#151521",
        line: "#313244",
        linehi: "#4c4f69",
        txt1: "#cdd6f4",
        txt2: "#a6adc8",
        txt3: "#7f849c",
        termbg: "#14141f",
        ok: "#a6e3a1",
        warn: "#f9e2af",
        danger: "#f38ba8",
        onterm: "#cdd6f4",
        accent: "indigo",
    },
    BackgroundPreset {
        id: "everforest",
        name: "森屿护眼",
        light: false,
        bg: "#1e2524",
        panel: "#26302d",
        raised: "#313e3a",
        input: "#1a211f",
        line: "#3a4944",
        linehi: "#556962",
        txt1: "#e4e0d2",
        txt2: "#b4b9ad",
        txt3: "#848e85",
        termbg: "#181e1d",
        ok: "#83c092",
        warn: "#dbbc7f",
        danger: "#e67e80",
        onterm: "#e4e0d2",
        accent: "emerald",
    },
    BackgroundPreset {
        id: "crimsonnight",
        name: "暗红暮夜",
        light: false,
        bg: "#150d11",
        panel: "#1f1419",
        raised: "#2d1d24",
        input: "#110a0d",
        line: "#3b2630",
        linehi: "#5e3d4c",
        txt1: "#f5e9ee",
        txt2: "#c4a3b0",
        txt3: "#91717f",
        termbg: "#0e080b",
        ok: "#4ade80",
        warn: "#fbbf24",
        danger: "#fb7185",
        onterm: "#f5e9ee",
        accent: "pink",
    },
    BackgroundPreset {
        id: "lightfrost",
        name: "浅霜白",
        light: true,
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
        accent: "joker-light",
    },
    BackgroundPreset {
        id: "lightwarm",
        name: "暖米白",
        light: true,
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
        accent: "orange-light",
    },
    BackgroundPreset {
        id: "lightblue",
        name: "淡蓝灰",
        light: true,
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
        accent: "blue-light",
    },
    BackgroundPreset {
        id: "lightgreen",
        name: "淡青灰",
        light: true,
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
        accent: "joker-light",
    },
    BackgroundPreset {
        id: "lightpaper",
        name: "极简纸白",
        light: true,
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
        accent: "blue-light",
    },
    BackgroundPreset {
        id: "lightlavender",
        name: "浅薰衣草",
        light: true,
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
        accent: "violet-light",
    },
    BackgroundPreset {
        id: "lightsakura",
        name: "樱雾浅粉",
        light: true,
        bg: "#faf1f4",
        panel: "#fffcfe",
        raised: "#f2e1e8",
        input: "#fdf7f9",
        line: "#e6ced7",
        linehi: "#cca8b6",
        txt1: "#2d1922",
        txt2: "#6e4b5b",
        txt3: "#9c7a89",
        termbg: "#181014",
        ok: "#15803d",
        warn: "#b45309",
        danger: "#dc2626",
        onterm: "#f5e9ee",
        accent: "pink-light",
    },
    BackgroundPreset {
        id: "lightglacier",
        name: "冰川晴空",
        light: true,
        bg: "#edf6fc",
        panel: "#ffffff",
        raised: "#dcecf8",
        input: "#f5fafe",
        line: "#c7e0f2",
        linehi: "#99c3e2",
        txt1: "#0f2537",
        txt2: "#44657d",
        txt3: "#7595ad",
        termbg: "#0b1721",
        ok: "#15803d",
        warn: "#b45309",
        danger: "#dc2626",
        onterm: "#e6f2fa",
        accent: "cyan-light",
    },
    BackgroundPreset {
        id: "lightmint",
        name: "薄荷清晨",
        light: true,
        bg: "#ecf7f3",
        panel: "#fcfffe",
        raised: "#d9efe7",
        input: "#f4fbf8",
        line: "#c3e3d7",
        linehi: "#92c5b3",
        txt1: "#0f2a22",
        txt2: "#426a5d",
        txt3: "#73998c",
        termbg: "#0a1914",
        ok: "#15803d",
        warn: "#b45309",
        danger: "#dc2626",
        onterm: "#e4f0e9",
        accent: "emerald-light",
    },
    BackgroundPreset {
        id: "lightsand",
        name: "柔沙浅杏",
        light: true,
        bg: "#f8f2e8",
        panel: "#fffdf8",
        raised: "#efe4d2",
        input: "#fdf9f1",
        line: "#e2d4be",
        linehi: "#c4b092",
        txt1: "#2d2215",
        txt2: "#6f5d47",
        txt3: "#9f8c73",
        termbg: "#1b150e",
        ok: "#15803d",
        warn: "#b45309",
        danger: "#dc2626",
        onterm: "#f2ece1",
        accent: "amber-light",
    },
];

pub fn get_background(id: &str) -> &'static BackgroundPreset {
    BACKGROUNDS
        .iter()
        .find(|b| b.id == id)
        .unwrap_or(&BACKGROUNDS[0])
}

#[derive(Clone, Copy, Debug)]
pub struct AccentPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub accent: &'static str,
    pub on_accent: &'static str,
    pub light: bool,
}

pub const ACCENTS: [AccentPreset; 20] = [
    AccentPreset {
        id: "joker",
        name: "Joker 青绿",
        accent: "#2dd4a7",
        on_accent: "#05201a",
        light: false,
    },
    AccentPreset {
        id: "cyan",
        name: "极光青",
        accent: "#22d3ee",
        on_accent: "#042028",
        light: false,
    },
    AccentPreset {
        id: "blue",
        name: "深海蓝",
        accent: "#4d9fff",
        on_accent: "#06152b",
        light: false,
    },
    AccentPreset {
        id: "indigo",
        name: "靛蓝",
        accent: "#818cf8",
        on_accent: "#101233",
        light: false,
    },
    AccentPreset {
        id: "violet",
        name: "星云紫",
        accent: "#a78bfa",
        on_accent: "#160d2d",
        light: false,
    },
    AccentPreset {
        id: "emerald",
        name: "翡翠绿",
        accent: "#34d399",
        on_accent: "#042216",
        light: false,
    },
    AccentPreset {
        id: "amber",
        name: "琥珀金",
        accent: "#fbbf24",
        on_accent: "#271802",
        light: false,
    },
    AccentPreset {
        id: "orange",
        name: "落日橙",
        accent: "#fb923c",
        on_accent: "#2a1203",
        light: false,
    },
    AccentPreset {
        id: "pink",
        name: "樱花粉",
        accent: "#f472b6",
        on_accent: "#2b0a1b",
        light: false,
    },
    AccentPreset {
        id: "red",
        name: "绯红",
        accent: "#f87171",
        on_accent: "#2b0a0a",
        light: false,
    },
    AccentPreset {
        id: "joker-light",
        name: "青绿",
        accent: "#0f766e",
        on_accent: "#ffffff",
        light: true,
    },
    AccentPreset {
        id: "cyan-light",
        name: "极光青",
        accent: "#0e7490",
        on_accent: "#ffffff",
        light: true,
    },
    AccentPreset {
        id: "blue-light",
        name: "深海蓝",
        accent: "#1d4ed8",
        on_accent: "#ffffff",
        light: true,
    },
    AccentPreset {
        id: "indigo-light",
        name: "靛蓝",
        accent: "#4338ca",
        on_accent: "#ffffff",
        light: true,
    },
    AccentPreset {
        id: "violet-light",
        name: "星云紫",
        accent: "#6d28d9",
        on_accent: "#ffffff",
        light: true,
    },
    AccentPreset {
        id: "emerald-light",
        name: "翡翠绿",
        accent: "#047857",
        on_accent: "#ffffff",
        light: true,
    },
    AccentPreset {
        id: "amber-light",
        name: "琥珀金",
        accent: "#b45309",
        on_accent: "#ffffff",
        light: true,
    },
    AccentPreset {
        id: "orange-light",
        name: "落日橙",
        accent: "#c2410c",
        on_accent: "#ffffff",
        light: true,
    },
    AccentPreset {
        id: "pink-light",
        name: "樱花粉",
        accent: "#be185d",
        on_accent: "#ffffff",
        light: true,
    },
    AccentPreset {
        id: "red-light",
        name: "绯红",
        accent: "#b91c1c",
        on_accent: "#ffffff",
        light: true,
    },
];

pub fn get_accent(id: &str) -> &'static AccentPreset {
    ACCENTS.iter().find(|a| a.id == id).unwrap_or(&ACCENTS[0])
}

#[derive(Clone, Copy, Debug)]
pub struct TermTheme {
    pub id: &'static str,
    pub name: &'static str,
    pub dark: bool,
    pub bg: &'static str,
    pub fg: &'static str,
    pub cursor: &'static str,
}

pub const TERM_THEMES: [TermTheme; 36] = [
    TermTheme {
        id: "joker-dark",
        name: "Joker Dark（默认）",
        dark: true,
        bg: "#0a0e13",
        fg: "#d8e2ec",
        cursor: "#2dd4a7",
    },
    TermTheme {
        id: "soft-slate",
        name: "护眼青灰 (Soft Slate)",
        dark: true,
        bg: "#1c222b",
        fg: "#cbd5e1",
        cursor: "#5eead4",
    },
    TermTheme {
        id: "forest-night",
        name: "松林护眼 (Forest Night)",
        dark: true,
        bg: "#1d2622",
        fg: "#cfd9cf",
        cursor: "#8cc49e",
    },
    TermTheme {
        id: "warm-espresso",
        name: "暖咖护眼 (Warm Espresso)",
        dark: true,
        bg: "#241f1c",
        fg: "#dad2c8",
        cursor: "#e0a972",
    },
    TermTheme {
        id: "twilight-blue",
        name: "暮蓝护眼 (Twilight Blue)",
        dark: true,
        bg: "#1b2333",
        fg: "#cdd7e6",
        cursor: "#7eb6f2",
    },
    TermTheme {
        id: "warm-paper",
        name: "暖纸米白 (Warm Paper)",
        dark: false,
        bg: "#f6f1e7",
        fg: "#3b352c",
        cursor: "#b86b35",
    },
    TermTheme {
        id: "sage-light",
        name: "豆沙浅绿 (Sage Mist)",
        dark: false,
        bg: "#edf3ee",
        fg: "#2a3830",
        cursor: "#3a7d5c",
    },
    TermTheme {
        id: "soft-daylight",
        name: "柔白浅灰 (Soft Daylight)",
        dark: false,
        bg: "#f2f4f7",
        fg: "#2d3540",
        cursor: "#3b76b8",
    },
    TermTheme {
        id: "high-contrast-dark",
        name: "高对比深色 (High Contrast)",
        dark: true,
        bg: "#06090f",
        fg: "#f1f5f9",
        cursor: "#38bdf8",
    },
    TermTheme {
        id: "high-contrast-light",
        name: "高对比浅色 (High Contrast)",
        dark: false,
        bg: "#fcfcfd",
        fg: "#0f172a",
        cursor: "#0284c7",
    },
    TermTheme {
        id: "cyber-vivid",
        name: "极客鲜彩 (Vivid Dark)",
        dark: true,
        bg: "#0b1120",
        fg: "#e6edf7",
        cursor: "#00f5d4",
    },
    TermTheme {
        id: "dracula",
        name: "Dracula",
        dark: true,
        bg: "#282a36",
        fg: "#f8f8f2",
        cursor: "#f8f8f0",
    },
    TermTheme {
        id: "one-dark",
        name: "One Dark Pro",
        dark: true,
        bg: "#282c34",
        fg: "#abb2bf",
        cursor: "#528bff",
    },
    TermTheme {
        id: "nord",
        name: "Nord",
        dark: true,
        bg: "#2e3440",
        fg: "#d8dee9",
        cursor: "#88c0d0",
    },
    TermTheme {
        id: "tokyo-night",
        name: "Tokyo Night",
        dark: true,
        bg: "#1a1b26",
        fg: "#c0caf5",
        cursor: "#c0caf5",
    },
    TermTheme {
        id: "gruvbox-dark",
        name: "Gruvbox Dark",
        dark: true,
        bg: "#282828",
        fg: "#ebdbb2",
        cursor: "#ebdbb2",
    },
    TermTheme {
        id: "monokai",
        name: "Monokai Pro",
        dark: true,
        bg: "#272822",
        fg: "#f8f8f2",
        cursor: "#f8f8f0",
    },
    TermTheme {
        id: "solarized-dark",
        name: "Solarized Dark",
        dark: true,
        bg: "#002b36",
        fg: "#839496",
        cursor: "#93a1a1",
    },
    TermTheme {
        id: "catppuccin-mocha",
        name: "Catppuccin Mocha",
        dark: true,
        bg: "#1e1e2e",
        fg: "#cdd6f4",
        cursor: "#f5e0dc",
    },
    TermTheme {
        id: "everforest-dark",
        name: "Everforest Dark",
        dark: true,
        bg: "#2d353b",
        fg: "#d3c6aa",
        cursor: "#d3c6aa",
    },
    TermTheme {
        id: "solarized-light",
        name: "Solarized Light",
        dark: false,
        bg: "#fdf6e3",
        fg: "#657b83",
        cursor: "#586e75",
    },
    TermTheme {
        id: "github-light",
        name: "GitHub Light",
        dark: false,
        bg: "#ffffff",
        fg: "#24292f",
        cursor: "#0969da",
    },
    TermTheme {
        id: "kanagawa",
        name: "Kanagawa",
        dark: true,
        bg: "#1f1f28",
        fg: "#dcd7ba",
        cursor: "#c8c093",
    },
    TermTheme {
        id: "ayu-mirage",
        name: "Ayu Mirage",
        dark: true,
        bg: "#1f2430",
        fg: "#cbccc6",
        cursor: "#ffcc66",
    },
    TermTheme {
        id: "night-owl",
        name: "Night Owl",
        dark: true,
        bg: "#011627",
        fg: "#d6deeb",
        cursor: "#72f1b8",
    },
    TermTheme {
        id: "catppuccin-latte",
        name: "Catppuccin Latte",
        dark: false,
        bg: "#eff1f5",
        fg: "#4c4f69",
        cursor: "#dc8a0e",
    },
    TermTheme {
        id: "gruvbox-light",
        name: "Gruvbox Light",
        dark: false,
        bg: "#fbf1c7",
        fg: "#3c3836",
        cursor: "#af3a03",
    },
    TermTheme {
        id: "one-light",
        name: "One Light",
        dark: false,
        bg: "#fafafa",
        fg: "#383a42",
        cursor: "#526eff",
    },
    TermTheme {
        id: "rose-pine",
        name: "Rosé Pine",
        dark: true,
        bg: "#191724",
        fg: "#e0def4",
        cursor: "#ebbcba",
    },
    TermTheme {
        id: "rose-pine-moon",
        name: "Rosé Pine Moon",
        dark: true,
        bg: "#232136",
        fg: "#e0def4",
        cursor: "#ea9a97",
    },
    TermTheme {
        id: "catppuccin-macchiato",
        name: "Catppuccin Macchiato",
        dark: true,
        bg: "#24273a",
        fg: "#cad3f5",
        cursor: "#f4dbd6",
    },
    TermTheme {
        id: "tokyo-night-storm",
        name: "Tokyo Night Storm",
        dark: true,
        bg: "#24283b",
        fg: "#c0caf5",
        cursor: "#7aa2f7",
    },
    TermTheme {
        id: "vesper",
        name: "Vesper",
        dark: true,
        bg: "#101010",
        fg: "#d4d4d4",
        cursor: "#ffc799",
    },
    TermTheme {
        id: "palenight",
        name: "Material Palenight",
        dark: true,
        bg: "#292d3e",
        fg: "#a6accd",
        cursor: "#ffcc00",
    },
    TermTheme {
        id: "github-dark-dimmed",
        name: "GitHub Dark Dimmed",
        dark: true,
        bg: "#22272e",
        fg: "#adbac7",
        cursor: "#539bf5",
    },
    TermTheme {
        id: "rose-pine-dawn",
        name: "Rosé Pine Dawn",
        dark: false,
        bg: "#faf4ed",
        fg: "#575279",
        cursor: "#d7827e",
    },
];

pub const AUTO_TERM_THEME_ID: &str = "auto";

/// Resolve `"auto"` to the eye-care dark/light pair, unknown ids to Joker Dark.
pub fn resolve_term_theme(id: &str, ui_light: bool) -> &'static TermTheme {
    let resolved = if id == AUTO_TERM_THEME_ID {
        if ui_light {
            "warm-paper"
        } else {
            "soft-slate"
        }
    } else {
        id
    };
    TERM_THEMES
        .iter()
        .find(|t| t.id == resolved)
        .unwrap_or(&TERM_THEMES[0])
}

#[derive(Clone, Copy, Debug)]
pub struct QuickCombo {
    pub name: &'static str,
    pub bg: &'static str,
    pub accent: &'static str,
    pub term: &'static str,
    pub tag: &'static str,
}

pub const QUICK_COMBOS: [QuickCombo; 6] = [
    QuickCombo {
        name: "Joker 经典",
        bg: "joker",
        accent: "joker",
        term: "joker-dark",
        tag: "深色",
    },
    QuickCombo {
        name: "东京夜幕",
        bg: "tokyo",
        accent: "indigo",
        term: "tokyo-night",
        tag: "深色",
    },
    QuickCombo {
        name: "北欧极光",
        bg: "nord",
        accent: "cyan",
        term: "twilight-blue",
        tag: "深色",
    },
    QuickCombo {
        name: "纯黑曜石",
        bg: "obsidian",
        accent: "emerald",
        term: "soft-slate",
        tag: "OLED",
    },
    QuickCombo {
        name: "极简纸白",
        bg: "lightpaper",
        accent: "blue-light",
        term: "soft-daylight",
        tag: "浅色",
    },
    QuickCombo {
        name: "暖米日光",
        bg: "lightwarm",
        accent: "orange-light",
        term: "warm-paper",
        tag: "浅色",
    },
];

/// Terminal theme suggested when switching between dark and light backgrounds
/// (mirrors SettingsDialog.tsx).
pub fn suggested_term_theme(bg_id: &str, light: bool) -> &'static str {
    if light {
        match bg_id {
            "lightwarm" => "warm-paper",
            id if id.contains("sage") || id.contains("mint") || id.contains("cyan") => "sage-light",
            _ => "soft-daylight",
        }
    } else {
        match bg_id {
            id if id.contains("forest") || id.contains("green") => "forest-night",
            id if id.contains("amber") || id.contains("espresso") => "warm-espresso",
            "nord" | "midnight" => "twilight-blue",
            "tokyo" => "tokyo-night",
            _ => "soft-slate",
        }
    }
}

/// App settings persisted by the shell (demo: memory only).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub background: String,
    pub accent: String,
    pub term_theme: String,
    /// UI zoom in percent: 75–150 (preset buttons 85/90/100/110/125/150).
    pub ui_scale: u32,
    /// UI font base size in px: 11–16, default 13.
    pub ui_font: u32,
    /// Global density: false = comfortable, true = compact.
    pub compact: bool,
    /// Whole-window opacity percent: 40–100 (default 100 = opaque).
    pub window_opacity: u32,
    /// Terminal font size in px: 9–24.
    pub term_font_size: u32,
    /// Terminal line height in percent (100–200, default 125 = 1.25).
    pub term_line_height: u32,
    /// "block" | "bar" | "underline".
    pub term_cursor: String,
    /// Scrollback lines: 100–100000.
    pub term_scrollback: u32,
    /// Empty string = default monospace stack.
    pub term_font: String,
    pub confirm_multiline_paste: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            background: "joker".into(),
            accent: "joker".into(),
            term_theme: "joker-dark".into(),
            ui_scale: 100,
            ui_font: 13,
            compact: false,
            window_opacity: 100,
            term_font_size: 13,
            term_line_height: 125,
            term_cursor: "block".into(),
            term_scrollback: 5000,
            term_font: String::new(),
            confirm_multiline_paste: true,
        }
    }
}

pub fn clamp_ui_scale(value: u32) -> u32 {
    value.clamp(75, 150)
}

pub fn clamp_ui_font(value: u32) -> u32 {
    value.clamp(11, 16)
}

pub fn clamp_window_opacity(value: u32) -> u32 {
    value.clamp(40, 100)
}

pub fn clamp_term_font_size(value: u32) -> u32 {
    value.clamp(9, 24)
}

pub fn clamp_term_line_height(value: u32) -> u32 {
    value.clamp(100, 200)
}

pub fn clamp_scrollback(value: u32) -> u32 {
    value.clamp(100, 100_000)
}

/// True when the selected accent belongs to the light-surface family.
#[allow(dead_code)]
pub fn accent_is_light(accent_id: &str) -> bool {
    get_accent(accent_id).light
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_counts_match_web() {
        assert_eq!(BACKGROUNDS.len(), 24);
        assert_eq!(ACCENTS.len(), 20);
        assert_eq!(TERM_THEMES.len(), 36);
        assert_eq!(QUICK_COMBOS.len(), 6);
        assert_eq!(BACKGROUNDS.iter().filter(|b| b.light).count(), 10);
        assert_eq!(ACCENTS.iter().filter(|a| a.light).count(), 10);
    }

    #[test]
    fn defaults_and_fallbacks() {
        let s = Settings::default();
        assert_eq!(s.background, "joker");
        assert_eq!(s.accent, "joker");
        assert_eq!(s.term_theme, "joker-dark");
        assert_eq!(s.ui_scale, 100);
        assert_eq!(s.ui_font, 13);
        assert!(!s.compact);
        assert_eq!(s.window_opacity, 100);
        assert_eq!(s.term_font_size, 13);
        assert_eq!(s.term_line_height, 125);
        assert_eq!(s.term_scrollback, 5000);
        assert!(s.confirm_multiline_paste);

        assert_eq!(get_background("missing").id, "joker");
        assert_eq!(get_accent("missing").id, "joker");
        assert_eq!(resolve_term_theme("missing", false).id, "joker-dark");
        assert_eq!(resolve_term_theme("auto", false).id, "soft-slate");
        assert_eq!(resolve_term_theme("auto", true).id, "warm-paper");
        assert!(get_background("lightwarm").light);
        assert_eq!(suggested_term_theme("tokyo", false), "tokyo-night");
        assert_eq!(suggested_term_theme("lightwarm", true), "warm-paper");
    }
}
