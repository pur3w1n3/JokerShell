// 应用级快捷键：集中定义、匹配与展示。
//
// xterm.js 会消费绝大多数 Ctrl 组合键（Ctrl+W 删词、Ctrl+K kill-line、
// Alt+方向键词移动等），因此快捷键分两档：
// - inTerminal: true  终端/图形画布焦点下也由应用拦截（终端不会收到）；
// - inTerminal: false 只在焦点不在终端时生效，终端内保留 shell 原语义。
// App 在 window 捕获阶段统一匹配：命中且允许拦截时 preventDefault +
// stopPropagation，事件不会到达 xterm 的隐藏 textarea。

export type ShortcutId =
  | "new-terminal"
  | "close-tab"
  | "undo-close"
  | "cycle-tab"
  | "goto-tab"
  | "command-palette"
  | "focus-pane"
  | "split-pane"
  | "shortcuts-help"
  | "quit-app";

export interface ShortcutMatch {
  id: ShortcutId;
  /** 是否允许在终端焦点下拦截。 */
  inTerminal: boolean;
  /** 附加参数：标签序号 / 循环方向 / 窗格方向 / 拆分方向。 */
  arg?: number | string;
}

/** 焦点是否落在终端或图形画布（这两类视图会自己消费键盘事件）。 */
export function isTerminalLikeTarget(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null;
  if (!el || typeof el.closest !== "function") return false;
  return !!el.closest(".xterm") || !!el.closest("[data-jsh-graphics]");
}

/**
 * 把焦点交还给当前可见的终端（关闭标签 / 弹框后的兜底）。
 * 隐藏标签的终端仍在 DOM 里，用 offsetParent 过滤出真正可见的那个。
 */
export function focusVisibleTerminal(): void {
  if (typeof document === "undefined") return;
  const el = Array.from(
    document.querySelectorAll<HTMLElement>(".xterm-helper-textarea"),
  ).find((x) => x.offsetParent !== null);
  el?.focus();
}

/** 焦点是否在可编辑控件（对话框输入框、搜索框等）。 */
export function isEditableTarget(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null;
  if (!el || typeof el.closest !== "function") return false;
  return !!el.closest("input, textarea, select, [contenteditable='true']");
}

export type CtrlFRoute = "passthrough" | "file-search" | "term-search" | "suppress";

export interface CtrlFRouteOptions {
  view: "connections" | "workspace";
  /** 命令面板 / 设置 / 快捷键总览打开时只屏蔽原生查找，不派发内置搜索。 */
  overlayOpen?: boolean;
  activeSid?: number | null;
  activeSession?: { proto?: string; smbWmi?: boolean } | null;
}

export function isModalOrEditorTarget(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null;
  if (!el || typeof el.closest !== "function") return false;
  return !!el.closest(
    "[data-file-editor='true'], [data-modal='true'], [role='dialog'], [aria-modal='true']",
  );
}

/**
 * Ctrl+F 全局捕获路由：编辑器/模态内放行给 FileEditor 自己处理；
 * 文件面板 → 文件查找；终端/图形画布 → 放行给 xterm/画布；其余工作区按协议路由。
 */
export function resolveCtrlFRoute(
  target: EventTarget | null,
  opts: CtrlFRouteOptions,
): CtrlFRoute {
  const el = target as HTMLElement | null;
  const closest = (selector: string) =>
    !!el && typeof el.closest === "function" && !!el.closest(selector);
  // 内置文件编辑器自己处理 Ctrl+F（查找面板），全局捕获必须放行。
  if (closest("[data-file-editor='true']")) return "passthrough";
  // 其它模态框内只屏蔽 WebView 原生查找，不把事件路由到被遮挡的工作区。
  if (closest("[data-modal='true'], [role='dialog'], [aria-modal='true']")) {
    return "suppress";
  }
  if (closest("[data-file-panel='true']")) {
    return "file-search";
  }
  if (isTerminalLikeTarget(target)) return "passthrough";
  if (opts.overlayOpen || opts.view !== "workspace" || opts.activeSid == null) {
    return "suppress";
  }
  const sess = opts.activeSession;
  const pureFile = !!sess && (sess.proto === "FTP" || (sess.proto === "SMB" && !sess.smbWmi));
  return pureFile ? "file-search" : "term-search";
}

export type EditableShortcutId =
  | "command-palette"
  | "quit-app"
  | "shortcuts-help"
  | "new-terminal"
  | "close-tab"
  | "undo-close"
  | "split-pane";

const CUSTOM_SHORTCUTS_KEY = "jsh.shortcuts.custom.v1";

export const EDITABLE_SHORTCUT_IDS: EditableShortcutId[] = [
  "command-palette",
  "quit-app",
  "shortcuts-help",
  "new-terminal",
  "close-tab",
  "undo-close",
  "split-pane",
];

export const SHORTCUT_ACTION_LABELS: Record<EditableShortcutId, string> = {
  "command-palette": "打开命令面板",
  "quit-app": "退出应用",
  "shortcuts-help": "快捷键总览",
  "new-terminal": "新建本地终端",
  "close-tab": "关闭当前标签",
  "undo-close": "撤销关闭标签",
  "split-pane": "水平拆分当前窗格",
};

const DEFAULT_EDITABLE_COMBOS: Record<EditableShortcutId, string[]> = {
  "command-palette": ["Ctrl+K", "Ctrl+Shift+K"],
  "quit-app": ["Ctrl+Shift+Q"],
  "shortcuts-help": ["Ctrl+Shift+/"],
  "new-terminal": ["Ctrl+T"],
  "close-tab": ["Ctrl+W", "Ctrl+Shift+W"],
  "undo-close": ["Ctrl+Shift+T"],
  "split-pane": ["Ctrl+Shift+D"],
};

const FIXED_SHORTCUT_COMBOS: { combo: string; label: string }[] = [
  { combo: "Ctrl+Tab", label: "下一个标签" },
  { combo: "Ctrl+Shift+Tab", label: "上一个标签" },
  ...Array.from({ length: 9 }, (_, i) => ({
    combo: `Ctrl+${i + 1}`,
    label: `跳到第 ${i + 1} 个标签`,
  })),
  { combo: "Alt+ArrowLeft", label: "窗格焦点向左移动" },
  { combo: "Alt+ArrowRight", label: "窗格焦点向右移动" },
  { combo: "Alt+ArrowUp", label: "窗格焦点向上移动" },
  { combo: "Alt+ArrowDown", label: "窗格焦点向下移动" },
  { combo: "Ctrl+F", label: "终端内搜索" },
  { combo: "Alt+F4", label: "退出应用（系统窗口关闭）" },
];

/** 把组合键文本规范化为统一修饰键顺序 / 大小写，便于冲突比较。 */
export function normalizeShortcutCombo(combo: string): string {
  let rest = combo.trim();
  const mods: string[] = [];
  const prefixes: [string, string][] = [
    ["control", "Ctrl"],
    ["ctrl", "Ctrl"],
    ["shift", "Shift"],
    ["alt", "Alt"],
    ["meta", "Meta"],
    ["cmd", "Meta"],
    ["command", "Meta"],
  ];
  let changed = true;
  while (changed) {
    changed = false;
    for (const [prefix, label] of prefixes) {
      if (rest.toLowerCase().startsWith(`${prefix}+`)) {
        if (!mods.includes(label)) mods.push(label);
        rest = rest.slice(prefix.length + 1);
        changed = true;
        break;
      }
    }
  }
  const ordered = ["Ctrl", "Shift", "Alt", "Meta"].filter((m) => mods.includes(m));
  let key = rest;
  if (key.length === 1) key = key.toUpperCase();
  return [...ordered, key].join("+");
}

export function sameShortcutCombo(a: string, b: string): boolean {
  const na = normalizeShortcutCombo(a).toLowerCase();
  const nb = normalizeShortcutCombo(b).toLowerCase();
  return !!na && na === nb;
}

export type ShortcutConflictSource = "builtin" | "custom" | "fixed";

export interface ShortcutConflict {
  source: ShortcutConflictSource;
  /** 冲突的内置/自定义动作（fixed 类型无对应可编辑 action）。 */
  actionId?: EditableShortcutId;
  label: string;
  combo: string;
}

/**
 * 检查把 actionId 绑定为 combo 是否与其它内置快捷键或其它动作的自定义快捷键冲突。
 * 同一动作自身的默认键/已有自定义键不算冲突（允许显式覆盖）。
 */
export function findShortcutConflict(
  actionId: EditableShortcutId,
  combo: string,
  custom: Partial<Record<EditableShortcutId, string>>,
): ShortcutConflict | null {
  const normalized = normalizeShortcutCombo(combo);
  if (!normalized) return null;
  for (const id of EDITABLE_SHORTCUT_IDS) {
    if (id === actionId) continue;
    const bound = custom[id];
    if (bound && sameShortcutCombo(bound, normalized)) {
      return {
        source: "custom",
        actionId: id,
        label: SHORTCUT_ACTION_LABELS[id],
        combo: normalizeShortcutCombo(bound),
      };
    }
  }
  for (const id of EDITABLE_SHORTCUT_IDS) {
    if (id === actionId) continue;
    if (DEFAULT_EDITABLE_COMBOS[id].some((c) => sameShortcutCombo(c, normalized))) {
      return {
        source: "builtin",
        actionId: id,
        label: SHORTCUT_ACTION_LABELS[id],
        combo: normalized,
      };
    }
  }
  const fixed = FIXED_SHORTCUT_COMBOS.find((f) =>
    sameShortcutCombo(f.combo, normalized),
  );
  if (fixed) {
    return {
      source: "fixed",
      label: fixed.label,
      combo: normalized,
    };
  }
  return null;
}

export function shortcutConflictMessage(conflict: ShortcutConflict): string {
  if (conflict.source === "custom") {
    return `快捷键 ${conflict.combo} 已被「${conflict.label}」自定义占用`;
  }
  if (conflict.source === "builtin") {
    return `快捷键 ${conflict.combo} 与「${conflict.label}」内置快捷键冲突`;
  }
  return `快捷键 ${conflict.combo} 与${conflict.label}冲突`;
}

/** 清洗持久化的自定义快捷键：丢弃非法 action、冲突内置键或重复绑定。 */
export function sanitizeCustomShortcuts(
  map: unknown,
): Partial<Record<EditableShortcutId, string>> {
  if (!map || typeof map !== "object") return {};
  const source = map as Record<string, unknown>;
  const out: Partial<Record<EditableShortcutId, string>> = {};
  for (const id of EDITABLE_SHORTCUT_IDS) {
    const raw = source[id];
    if (typeof raw !== "string" || !raw.trim()) continue;
    const combo = normalizeShortcutCombo(raw);
    if (!combo) continue;
    if (findShortcutConflict(id, combo, out)) continue;
    out[id] = combo;
  }
  return out;
}

/** 读取用户自定义的快捷键映射（actionId → "Ctrl+Shift+X"）。 */
export function loadCustomShortcuts(): Partial<Record<EditableShortcutId, string>> {
  if (typeof window === "undefined") return {};
  try {
    const raw = window.localStorage.getItem(CUSTOM_SHORTCUTS_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    return sanitizeCustomShortcuts(parsed);
  } catch {
    return {};
  }
}

export function saveCustomShortcuts(
  map: Partial<Record<EditableShortcutId, string>>,
): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(
      CUSTOM_SHORTCUTS_KEY,
      JSON.stringify(sanitizeCustomShortcuts(map)),
    );
  } catch {
    // 忽略存储配额错误
  }
}

export function resetCustomShortcuts(): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.removeItem(CUSTOM_SHORTCUTS_KEY);
  } catch {
    // 忽略
  }
}

const IS_MAC =
  typeof navigator !== "undefined" &&
  /Mac|iPod|iPhone|iPad/i.test(navigator.platform || navigator.userAgent);

/** 把 KeyboardEvent 规范化为可持久化/比对的组合键文本，如 "Ctrl+Shift+K"；单独按修饰键返回 null。 */
export function formatKeyCombo(e: KeyboardEvent): string | null {
  if (e.isComposing) return null;
  // 非 macOS 平台保留 Win/Super 键给系统；macOS 允许 Cmd 作为主修饰键映射为 Ctrl。
  if (e.metaKey && !IS_MAC) return null;
  const primary = IS_MAC ? e.metaKey || e.ctrlKey : e.ctrlKey;
  const k = e.key;
  if (k === "Control" || k === "Shift" || k === "Alt" || k === "Meta") return null;
  if (!primary && !e.altKey && !/^F([1-9]|1[0-2])$/.test(k)) return null;
  const parts: string[] = [];
  if (primary) parts.push("Ctrl");
  if (e.shiftKey) parts.push("Shift");
  if (e.altKey) parts.push("Alt");
  const normKey =
    k === "?" && e.shiftKey
      ? "/"
      : k.length === 1
        ? k.toUpperCase()
        : k;
  parts.push(normKey);
  return parts.join("+");
}

const EDITABLE_META: Record<
  EditableShortcutId,
  { inTerminal: boolean; arg?: string }
> = {
  "command-palette": { inTerminal: true },
  "quit-app": { inTerminal: true },
  "shortcuts-help": { inTerminal: true },
  "new-terminal": { inTerminal: false },
  "close-tab": { inTerminal: true },
  "undo-close": { inTerminal: true },
  "split-pane": { inTerminal: true, arg: "horizontal" },
};

/**
 * 匹配一个键盘事件。返回 null 表示不是应用快捷键。
 * 优先匹配用户自定义快捷键，再回退内置默认绑定。
 */
export function matchShortcut(e: KeyboardEvent): ShortcutMatch | null {
  if (e.type !== "keydown" || e.isComposing) return null;
  const meta = e.metaKey;
  if (meta && !IS_MAC) return null; // Win/Linux 保留 Super/Win 键给系统
  const ctrl = IS_MAC ? e.metaKey || e.ctrlKey : e.ctrlKey;
  const shift = e.shiftKey;
  const alt = e.altKey;

  const custom = loadCustomShortcuts();
  const combo = formatKeyCombo(e);
  if (combo) {
    for (const [id, bound] of Object.entries(custom) as [EditableShortcutId, string | undefined][]) {
      if (bound && bound.toLowerCase() === combo.toLowerCase()) {
        const metaInfo = EDITABLE_META[id];
        if (metaInfo) {
          return { id, inTerminal: metaInfo.inTerminal, arg: metaInfo.arg };
        }
      }
    }
  }

  const key = e.key;
  const isOverridden = (id: EditableShortcutId) => Boolean(custom[id]);

  // Ctrl+Shift 组合：在终端里也安全，全部拦截。
  if (ctrl && shift && !alt) {
    if ((key === "T" || key === "t") && !isOverridden("undo-close"))
      return { id: "undo-close", inTerminal: true };
    if ((key === "D" || key === "d") && !isOverridden("split-pane"))
      return { id: "split-pane", inTerminal: true, arg: "horizontal" };
    if ((key === "K" || key === "k") && !isOverridden("command-palette"))
      return { id: "command-palette", inTerminal: true };
    if ((key === "W" || key === "w") && !isOverridden("close-tab"))
      return { id: "close-tab", inTerminal: true };
    if ((key === "Q" || key === "q") && !isOverridden("quit-app"))
      return { id: "quit-app", inTerminal: true };
    if (key === "Tab") return { id: "cycle-tab", inTerminal: true, arg: -1 };
    if ((key === "/" || key === "?") && !isOverridden("shortcuts-help"))
      return { id: "shortcuts-help", inTerminal: true };
    return null;
  }

  // Ctrl+Tab / Ctrl+1..9：终端通常不把它们当作有意义的输入（保留 Ctrl+C/V/A/E/L/U 等）。
  if (ctrl && !shift && !alt) {
    if (key === "Tab") return { id: "cycle-tab", inTerminal: true, arg: 1 };
    if (/^[1-9]$/.test(key)) return { id: "goto-tab", inTerminal: true, arg: Number(key) };
  }

  // 以下组合终端自己有语义，只在终端外生效。
  if (ctrl && !shift && !alt) {
    if ((key === "t" || key === "T") && !isOverridden("new-terminal"))
      return { id: "new-terminal", inTerminal: false };
    if ((key === "w" || key === "W") && !isOverridden("close-tab"))
      return { id: "close-tab", inTerminal: false };
    if ((key === "k" || key === "K") && !isOverridden("command-palette"))
      return { id: "command-palette", inTerminal: false };
  }
  if (alt && !ctrl && !shift) {
    const dir =
      key === "ArrowLeft"
        ? "left"
        : key === "ArrowRight"
          ? "right"
          : key === "ArrowUp"
            ? "up"
            : key === "ArrowDown"
              ? "down"
              : null;
    if (dir) return { id: "focus-pane", inTerminal: false, arg: dir };
  }
  return null;
}

/** 人类可读的快捷键文本（命令面板 / 提示用）。 */
export function shortcutText(m: ShortcutMatch): string {
  const ctrl = "Ctrl";
  switch (m.id) {
    case "new-terminal":
      return `${ctrl}+T`;
    case "close-tab":
      return `${ctrl}+W（终端外）/ ${ctrl}+Shift+W`;
    case "undo-close":
      return `${ctrl}+Shift+T`;
    case "cycle-tab":
      return m.arg === -1 ? `${ctrl}+Shift+Tab` : `${ctrl}+Tab`;
    case "goto-tab":
      return `${ctrl}+${m.arg}`;
    case "command-palette":
      return `${ctrl}+K / ${ctrl}+Shift+K`;
    case "focus-pane":
      return `Alt+${{ left: "←", right: "→", up: "↑", down: "↓" }[m.arg as string] ?? "方向键"}（终端外）`;
    case "split-pane":
      return `${ctrl}+Shift+D`;
    case "shortcuts-help":
      return `${ctrl}+Shift+/`;
    case "quit-app":
      return `${ctrl}+Shift+Q`;
    default:
      return "";
  }
}

/** 快捷键总览的一行。 */
export interface ShortcutInfo {
  /** 可自定义快捷键对应的 action id（缺省表示系统/终端内置不可改）。 */
  id?: EditableShortcutId;
  keys: string;
  label: string;
  /** 生效范围：全局 / 终端内 / 终端外。 */
  scope: "全局" | "终端内" | "终端外";
}

/**
 * 快捷键总览（Ctrl+Shift+/ 弹层与命令面板共用）。
 * 应用级快捷键由 matchShortcut 统一分发；终端内的复制/粘贴/搜索/缩放由 xterm 层处理，
 * 一并列出便于发现。
 */
export const SHORTCUT_CATALOG: ShortcutInfo[] = [
  { id: "command-palette", keys: "Ctrl+K / Ctrl+Shift+K", label: "打开命令面板", scope: "全局" },
  { id: "quit-app", keys: "Ctrl+Shift+Q", label: "退出应用", scope: "全局" },
  { keys: "Alt+F4", label: "退出应用（系统窗口关闭）", scope: "全局" },
  { id: "shortcuts-help", keys: "Ctrl+Shift+/", label: "快捷键总览", scope: "全局" },
  { id: "new-terminal", keys: "Ctrl+T", label: "新建本地终端", scope: "终端外" },
  { id: "close-tab", keys: "Ctrl+W / Ctrl+Shift+W", label: "关闭当前标签", scope: "全局" },
  { id: "undo-close", keys: "Ctrl+Shift+T", label: "撤销关闭标签", scope: "全局" },
  { keys: "Ctrl+Tab / Ctrl+Shift+Tab", label: "下一个 / 上一个标签", scope: "终端内" },
  { keys: "Ctrl+1…9", label: "跳到第 N 个标签", scope: "终端内" },
  { id: "split-pane", keys: "Ctrl+Shift+D", label: "水平拆分当前窗格", scope: "终端内" },
  { keys: "Alt+方向键", label: "在分屏窗格间移动焦点", scope: "终端外" },
  { keys: "Ctrl+F", label: "终端内搜索", scope: "终端内" },
  { keys: "Ctrl+Shift+C / Ctrl+Insert · Ctrl+Shift+V / Ctrl+V / Shift+Insert", label: "复制 / 粘贴（多行含换行自动提示确认）", scope: "终端内" },
  { keys: "Ctrl+= / Ctrl+- / Ctrl+0", label: "放大 / 缩小 / 重置终端字号", scope: "终端内" },
  { keys: "Ctrl+滚轮", label: "临时缩放终端字号", scope: "终端内" },
  { keys: "Esc", label: "关闭弹框 / 命令面板 / 菜单", scope: "全局" },
];
