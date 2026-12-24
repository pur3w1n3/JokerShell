import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Cable,
  Check,
  ChevronDown,
  Cog,
  Copy,
  Download,
  Eye,
  EyeOff,
  HardDrive,
  KeyRound,
  Keyboard,
  Loader2,
  Maximize2,
  Minimize2,
  Moon,
  Palette,
  Play,
  PlugZap,
  Plus,
  RefreshCw,
  ScrollText,
  Search,
  Send,
  Server,
  ShieldCheck,
  Sparkles,
  Sun,
  Terminal as TerminalIcon,
  Trash2,
  Unplug,
  Wrench,
  X,
} from "lucide-react";
import {
  api,
  isTauri,
  type AiAccessPolicy,
  type AiProviderType,
  type AppSettings,
  type McpHttpStatus,
  type McpServerConfig,
  type McpServerInfo,
  type McpToolInfo,
  type KnownHostsImportResult,
  type Profile,
  type VaultStatus,
} from "../lib/bridge";
import {
  AUTO_TERM_THEME_ID,
  DEFAULT_TERM_FONT,
  TERM_THEMES,
  getTermTheme,
} from "../lib/termThemes";
import {
  SHORTCUT_CATALOG,
  findShortcutConflict,
  formatKeyCombo,
  loadCustomShortcuts,
  resetCustomShortcuts,
  saveCustomShortcuts,
  shortcutConflictMessage,
  type EditableShortcutId,
} from "../lib/shortcuts";
import { isImeComposing } from "../lib/ime";
import { applyUiScale, clampUiScale } from "../lib/uiScale";
import { applyUiFontSize, clampUiFontSize } from "../lib/uiFont";
import {
  applyUiDensity,
  normalizeUiDensity,
  uiDensityLabel,
  type UiDensity,
} from "../lib/uiDensity";
import { ACCENT_PRESETS, applyAccent, getAccent } from "../lib/accents";
import {
  BACKGROUND_PRESETS,
  applyBackground,
  getBackground,
  isLightBackground,
  accentForBackground,
} from "../lib/backgrounds";
import {
  mcpHttpFormFromSettings,
  mcpHttpSettingsFromForm,
  settingsEqual,
  shouldAdoptExternalSettings,
} from "../lib/settingsSync";
import Mascot from "../lib/mascot";
import { UpdatePanel } from "./UpdatePanel";
import { exportLegacyPreferencesWithTauri } from "../lib/preferencesMigration";
import { BrandIcon } from "../lib/brandIcon";

type Toast = (kind: "error" | "info", text: string) => void;

/**
 * 设置页信息架构（第四轮融合）：
 * - 左侧导航按「大区 → 小节」分组，同一功能只出现在一个区；
 * - 每个小节是一段可滚动定位的内容，全部现有控件都保留；
 * - `Tab` 仍接受旧 id（ai/mcp/terminal/appearance/logging/vault），
 *   App.tsx 与命令面板无需同步改动。
 */
type Section = "interface" | "session" | "intelligence" | "security" | "about";
type SubId =
  | "appearance"
  | "terminal"
  | "graphics"
  | "shortcuts"
  | "ai"
  | "mcp"
  | "vault"
  | "audit"
  | "hostkeys"
  | "cleanup";
type Tab = Section | "ai" | "mcp" | "terminal" | "appearance" | "logging" | "vault" | "about";
type ThemeMode = "all" | "dark" | "light";

interface NavSub {
  id: SubId;
  name: string;
  keywords: string[];
}

interface NavSection {
  id: Section;
  name: string;
  desc: string;
  icon: React.ComponentType<{ className?: string }>;
  children: NavSub[];
}

const NAV: NavSection[] = [
  {
    id: "interface",
    name: "外观与交互",
    desc: "主题配色、界面缩放与全局快捷键",
    icon: Palette,
    children: [
      {
        id: "appearance",
        name: "外观与主题",
        keywords: ["主题", "强调色", "背景", "界面缩放", "界面字号", "密度", "配色"],
      },
      {
        id: "shortcuts",
        name: "快捷键",
        keywords: ["键盘", "组合键", "hotkey", "快捷方式", "关闭", "托盘"],
      },
    ],
  },
  {
    id: "session",
    name: "终端与图形",
    desc: "终端字体光标、剪贴板与 RDP/VNC 画面",
    icon: TerminalIcon,
    children: [
      {
        id: "terminal",
        name: "终端设置",
        keywords: ["字体", "字号", "行高", "光标", "回滚", "配色", "xterm", "粘贴"],
      },
      {
        id: "graphics",
        name: "图形远程",
        keywords: [
          "分辨率",
          "帧率",
          "rdp",
          "vnc",
          "画质",
          "webgl",
          "显示",
          "跟随窗口",
          "fps",
        ],
      },
    ],
  },
  {
    id: "intelligence",
    name: "AI 与 MCP",
    desc: "内置 AI 助手模型与外部 MCP 工具授权",
    icon: Sparkles,
    children: [
      {
        id: "ai",
        name: "AI 助手",
        keywords: ["供应商", "模型", "端点", "key", "提示词", "访问控制"],
      },
      {
        id: "mcp",
        name: "MCP 服务",
        keywords: [
          "mcp",
          "工具",
          "客户端",
          "服务端",
          "授权",
          "ip",
          "别名",
          "连接",
          "claude",
          "cursor",
          "cline",
          "vscode",
          "审计",
        ],
      },
    ],
  },
  {
    id: "security",
    name: "安全与数据",
    desc: "凭证加密、主机指纹、操作审计与会话清理",
    icon: ShieldCheck,
    children: [
      {
        id: "vault",
        name: "凭证保险库",
        keywords: ["主口令", "密码", "加密", "keyring", "凭证"],
      },
      {
        id: "hostkeys",
        name: "主机密钥",
        keywords: [
          "known_hosts",
          "导入",
          "主机密钥",
          "指纹",
          "fingerprint",
          "ssh",
          "信任",
        ],
      },
      {
        id: "audit",
        name: "审计日志",
        keywords: ["日志", "commands.log", "transfers.log", "记录", "留档"],
      },
      {
        id: "cleanup",
        name: "会话清理",
        keywords: ["清理", "痕迹", "wtmp", "lastlog", "登录记录", "服务端"],
      },
    ],
  },
  {
    id: "about",
    name: "关于与更新",
    desc: "版本信息、在线更新与组件说明",
    icon: Cog,
    children: [],
  },
];

const SECTION_OF: Record<SubId, Section> = {
  appearance: "interface",
  shortcuts: "interface",
  terminal: "session",
  graphics: "session",
  ai: "intelligence",
  mcp: "intelligence",
  vault: "security",
  hostkeys: "security",
  audit: "security",
  cleanup: "security",
};

/** 旧页签 id → 新「大区 + 小节」；section id 直接落到第一个小节。 */
function resolveTab(t: Tab | undefined): { section: Section; sub: SubId | null } {
  switch (t) {
    case "ai":
      return { section: "intelligence", sub: "ai" };
    case "mcp":
      return { section: "intelligence", sub: "mcp" };
    case "terminal":
    case "session":
      return { section: "session", sub: "terminal" };
    case "appearance":
    case "interface":
      return { section: "interface", sub: "appearance" };
    case "logging":
      return { section: "security", sub: "audit" };
    case "vault":
    case "security":
      return { section: "security", sub: "vault" };
    case "about":
      return { section: "about", sub: null };
    case "intelligence":
    default:
      return { section: "intelligence", sub: "ai" };
  }
}

// ─── 弹框可拖拽缩放 ──────────────────────────────────────────────────────

const DIALOG_SIZE_KEY = "jokershell.settings.size.v1";
const DIALOG_MIN_W = 720;
const DIALOG_MIN_H = 520;
const DIALOG_MARGIN = 12;
const DIALOG_DEFAULT = { w: 960, h: 720 };

interface DialogRect {
  x: number;
  y: number;
  w: number;
  h: number;
}

function viewportSize(): { w: number; h: number } {
  if (typeof window === "undefined") return { w: 1440, h: 900 };
  return { w: window.innerWidth, h: window.innerHeight };
}

function loadDialogSize(): { w: number; h: number } {
  try {
    const raw = localStorage.getItem(DIALOG_SIZE_KEY);
    if (raw) {
      const parsed = JSON.parse(raw) as { w?: number; h?: number };
      const w = Number(parsed.w);
      const h = Number(parsed.h);
      if (Number.isFinite(w) && Number.isFinite(h) && w > 0 && h > 0) {
        return { w, h };
      }
    }
  } catch {
    // localStorage 不可用（隐私模式）时用默认尺寸。
  }
  return { ...DIALOG_DEFAULT };
}

/** 把矩形钳制在视口内：小屏时自动回落到视口大小，最大值不超过视口 − 24px。 */
function clampDialogRect(r: DialogRect, vw: number, vh: number): DialogRect {
  const maxW = Math.max(320, vw - DIALOG_MARGIN * 2);
  const maxH = Math.max(240, vh - DIALOG_MARGIN * 2);
  const w = Math.min(Math.max(r.w, Math.min(DIALOG_MIN_W, maxW)), maxW);
  const h = Math.min(Math.max(r.h, Math.min(DIALOG_MIN_H, maxH)), maxH);
  const x = Math.min(
    Math.max(r.x, DIALOG_MARGIN),
    Math.max(DIALOG_MARGIN, vw - w - DIALOG_MARGIN),
  );
  const y = Math.min(
    Math.max(r.y, DIALOG_MARGIN),
    Math.max(DIALOG_MARGIN, vh - h - DIALOG_MARGIN),
  );
  return { x, y, w, h };
}

function centeredDialogRect(size: { w: number; h: number }): DialogRect {
  const vp = viewportSize();
  const maxW = Math.max(320, vp.w - DIALOG_MARGIN * 2);
  const maxH = Math.max(240, vp.h - DIALOG_MARGIN * 2);
  const w = Math.min(Math.max(size.w, Math.min(DIALOG_MIN_W, maxW)), maxW);
  const h = Math.min(Math.max(size.h, Math.min(DIALOG_MIN_H, maxH)), maxH);
  return {
    x: Math.max(DIALOG_MARGIN, Math.round((vp.w - w) / 2)),
    y: Math.max(DIALOG_MARGIN, Math.round((vp.h - h) / 2)),
    w,
    h,
  };
}

type ResizeDir = "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw";

const RESIZE_CURSOR: Record<ResizeDir, string> = {
  n: "ns-resize",
  s: "ns-resize",
  e: "ew-resize",
  w: "ew-resize",
  ne: "nesw-resize",
  sw: "nesw-resize",
  nw: "nwse-resize",
  se: "nwse-resize",
};

/** 八向拖拽热区：四边 4px、四角 12px，避免盖住内部滚动条与输入框。 */
const RESIZE_HANDLES: { dir: ResizeDir; cls: string }[] = [
  { dir: "n", cls: "left-3 right-3 top-0 h-1 cursor-ns-resize" },
  { dir: "s", cls: "left-3 right-3 bottom-0 h-1 cursor-ns-resize" },
  { dir: "w", cls: "top-3 bottom-3 left-0 w-1 cursor-ew-resize" },
  { dir: "e", cls: "top-3 bottom-3 right-0 w-1 cursor-ew-resize" },
  { dir: "nw", cls: "left-0 top-0 size-3 cursor-nwse-resize" },
  { dir: "ne", cls: "right-0 top-0 size-3 cursor-nesw-resize" },
  { dir: "sw", cls: "left-0 bottom-0 size-3 cursor-nesw-resize" },
  { dir: "se", cls: "right-0 bottom-0 size-3 cursor-nwse-resize" },
];

// ─── MCP 外部客户端配置模板 ───────────────────────────────────────────────

type McpClientKind = "claude" | "cursor" | "cline" | "vscode" | "generic";

const MCP_CLIENTS: { id: McpClientKind; name: string; path: string }[] = [
  {
    id: "claude",
    name: "Claude Desktop",
    path: "Windows: %APPDATA%\\Claude\\claude_desktop_config.json · macOS: ~/Library/Application Support/Claude/claude_desktop_config.json",
  },
  {
    id: "cursor",
    name: "Cursor",
    path: "全局 ~/.cursor/mcp.json，或项目内 .cursor/mcp.json",
  },
  {
    id: "cline",
    name: "Cline（VS Code 扩展）",
    path: "%APPDATA%\\Code\\User\\globalStorage\\saoudrizwan.claude-dev\\settings\\cline_mcp_settings.json",
  },
  {
    id: "vscode",
    name: "VS Code（Copilot MCP）",
    path: "工作区 .vscode/mcp.json，或用户级 mcp.json",
  },
  {
    id: "generic",
    name: "通用 JSON",
    path: "任何支持 stdio 传输的 MCP 客户端（Continue / Codex / OpenCode 等按各自文档放置）",
  },
];

/** 生成外部客户端配置：command 用真实 exe 路径，args 含授权参数。 */
function buildMcpHttpClientConfig(
  kind: McpClientKind,
  url: string,
  tokenOrPlaceholder: string,
): string {
  const headers = { Authorization: `Bearer ${tokenOrPlaceholder}` };
  if (kind === "vscode") {
    return JSON.stringify(
      { servers: { jokershell: { type: "http", url, headers } } },
      null,
      2,
    );
  }
  return JSON.stringify(
    { mcpServers: { jokershell: { url, headers } } },
    null,
    2,
  );
}

function buildMcpClientConfig(
  kind: McpClientKind,
  exePath: string,
  args: string[],
): string {
  const command = exePath || "<JokerShell 可执行文件路径>";
  if (kind === "vscode") {
    // VS Code 使用 servers（而非 mcpServers），并要求显式 type。
    return JSON.stringify(
      { servers: { jokershell: { type: "stdio", command, args } } },
      null,
      2,
    );
  }
  return JSON.stringify(
    { mcpServers: { jokershell: { command, args } } },
    null,
    2,
  );
}

/** AI 供应商协议及各自默认配置；与后端 provider.type 一致。 */
const AI_PROVIDERS: {
  type: AiProviderType;
  label: string;
  baseUrl: string;
  model: string;
  maxTokens?: number;
  needKey: boolean;
}[] = [
  {
    type: "OpenAI",
    label: "OpenAI（兼容端点）",
    baseUrl: "https://api.openai.com/v1",
    model: "gpt-4o-mini",
    needKey: true,
  },
  {
    type: "Anthropic",
    label: "Anthropic",
    baseUrl: "https://api.anthropic.com/v1",
    model: "claude-3-5-sonnet-latest",
    maxTokens: 4096,
    needKey: true,
  },
  {
    type: "Ollama",
    label: "Ollama（本地）",
    baseUrl: "http://localhost:11434",
    model: "llama3.2",
    needKey: false,
  },
  {
    type: "Echo",
    label: "Echo（回显/自测）",
    baseUrl: "",
    model: "",
    needKey: false,
  },
];

/** AI 可授权动作（CallTool 细粒度授权暂不做）。 */
const AI_ACTIONS: { value: string; label: string }[] = [
  { value: "readTerminal", label: "读终端" },
  { value: "writeTerminal", label: "写终端" },
  { value: "listSessions", label: "列会话" },
  { value: "fileList", label: "列文件" },
  { value: "fileRead", label: "读文件" },
];

const DEFAULT_AI_ACCESS: AiAccessPolicy = {
  allowedHosts: [],
  allowedActions: AI_ACTIONS.map((a) => a.value),
  requireConfirmForWrite: true,
};

type McpScope = NonNullable<McpServerConfig["scope"]>;
const DEFAULT_MCP_SCOPE: McpScope = {
  allowedHosts: [],
  allowedTools: [],
  deniedTools: [],
  maxRisk: "Dangerous",
};

/** 深拷贝 MCP 配置：编辑与保存都必须完整保留 env / scope（含后端返回的原始字段）。 */
function cloneMcpServers(list: McpServerConfig[] | undefined): McpServerConfig[] {
  return (list ?? []).map((s) => ({
    ...s,
    args: [...(s.args ?? [])],
    env: { ...(s.env ?? {}) },
    ...(s.scope
      ? {
          scope: {
            allowedHosts: [...(s.scope.allowedHosts ?? [])],
            allowedTools: [...(s.scope.allowedTools ?? [])],
            deniedTools: [...(s.scope.deniedTools ?? [])],
            maxRisk: s.scope.maxRisk || DEFAULT_MCP_SCOPE.maxRisk,
          },
        }
      : {}),
  }));
}

/** KEY=VALUE 行 ↔ env 对象（忽略空行/无 = 的行；KEY 首尾空白会被去掉）。 */
function envToText(env: Record<string, string> | undefined): string {
  return Object.entries(env ?? {})
    .map(([k, v]) => `${k}=${v}`)
    .join("\n");
}

function textToEnv(text: string): Record<string, string> {
  const env: Record<string, string> = {};
  for (const line of text.split(/\r?\n/)) {
    const i = line.indexOf("=");
    if (i <= 0) continue;
    const key = line.slice(0, i).trim();
    if (key) env[key] = line.slice(i + 1);
  }
  return env;
}

/** MCP 命令参数：空格分隔，双引号包裹可保留空格（不处理转义，够用即可）。 */
function splitArgs(text: string): string[] {
  const out: string[] = [];
  let cur = "";
  let quoted = false;
  let touched = false;
  for (const ch of text) {
    if (ch === '"') {
      quoted = !quoted;
      touched = true;
      continue;
    }
    if (!quoted && /\s/.test(ch)) {
      if (touched || cur.length > 0) out.push(cur);
      cur = "";
      touched = false;
      continue;
    }
    cur += ch;
    touched = true;
  }
  if (touched || cur.length > 0) out.push(cur);
  return out;
}

const splitList = (v: string): string[] =>
  v.split(",").map((x) => x.trim()).filter(Boolean);

/** 把后端给的设置补齐为弹框内部统一形状（与各 state 的默认值一致）。 */
function normalizeSettings(s: AppSettings): AppSettings {
  return {
    ai: s.ai,
    mcpServers: cloneMcpServers(s.mcpServers),
    terminal: s.terminal,
    logging: s.logging ?? {
      enabled: false,
      transferLog: true,
      commandLog: true,
    },
    cleanup: s.cleanup ?? { enabled: false, purgeAudit: true, server: true },
    accent: s.accent ?? "joker",
    background: s.background ?? "joker",
    uiScale: clampUiScale(s.uiScale),
    uiFontSize: clampUiFontSize(s.uiFontSize),
    uiDensity: normalizeUiDensity(s.uiDensity),
    // 与 currentSettings() 的字段集一致：缺了它基线永远不相等，
    // 弹框会一直把外部更新当成“有未保存编辑”。
    mcpAllowedTags: [...(s.mcpAllowedTags ?? [])],
    mcpAllowedHosts: [...(s.mcpAllowedHosts ?? [])],
    mcpHttp: {
      enabled: s.mcpHttp?.enabled ?? false,
      host: s.mcpHttp?.host || "127.0.0.1",
      port: s.mcpHttp?.port ?? 18923,
      grantLevel:
        s.mcpHttp?.grantLevel === "write" || s.mcpHttp?.grantLevel === "dangerous"
          ? s.mcpHttp.grantLevel
          : "read",
      allowLocalFs: s.mcpHttp?.allowLocalFs ?? false,
    },
    graphics: {
      resolution: s.graphics?.resolution ?? "1600x900",
      fps: s.graphics?.fps ?? 30,
      decode: s.graphics?.decode ?? "auto",
      // 共享目录安全默认：关闭 + 只读（旧配置缺字段时同样生效）。
      rdpShare: s.graphics?.rdpShare ?? {
        enabled: false,
        directory: "",
        readOnly: true,
      },
    },
  };
}

export default function SettingsDialog({
  initial,
  initialTab,
  onClose,
  onSaved,
  onToast,
}: {
  initial: AppSettings;
  initialTab?: Tab;
  onClose: () => void;
  onSaved: (s: AppSettings) => void;
  onToast: Toast;
}) {
  const initialNav = resolveTab(initialTab);
  const [section, setSection] = useState<Section>(initialNav.section);
  const [activeSub, setActiveSub] = useState<SubId | null>(initialNav.sub);
  const [navQuery, setNavQuery] = useState("");
  // 待滚动的小节：导航点击后等目标内容渲染完成再 scrollIntoView。
  const pendingScrollRef = useRef<SubId | null>(initialNav.sub);
  const subRefs = useRef<Partial<Record<SubId, HTMLElement | null>>>({});
  const contentScrollRef = useRef<HTMLDivElement>(null);
  const scrollLockUntilRef = useRef(0);
  // AI 模型拉取状态
  const [fetchingModels, setFetchingModels] = useState(false);
  const [fetchedModels, setFetchedModels] = useState<string[]>([]);
  const [modelsError, setModelsError] = useState<string | null>(null);
  // 自定义快捷键录制状态
  const [customShortcuts, setCustomShortcuts] = useState<
    Partial<Record<EditableShortcutId, string>>
  >(() => loadCustomShortcuts());
  const [recordingShortcut, setRecordingShortcut] = useState<EditableShortcutId | null>(null);
  // 关闭窗口行为偏好（ask / tray / quit）
  const [closeAction, setCloseAction] = useState<"ask" | "tray" | "quit">(() => {
    try {
      const v = window.localStorage.getItem("jsh.closeAction");
      if (v === "tray" || v === "quit") return v;
    } catch {}
    return "ask";
  });
  // 弹框几何：默认 960×720，可八向拖拽，尺寸持久化到 localStorage。
  const [rect, setRect] = useState<DialogRect>(() => centeredDialogRect(loadDialogSize()));
  const [maximized, setMaximized] = useState(false);
  const restoreRectRef = useRef<DialogRect | null>(null);
  const viewportRef = useRef(viewportSize());
  const rectRef = useRef(rect);
  rectRef.current = rect;
  // 打开即把焦点移入弹框（Esc / Tab 从弹框内部开始），关闭后由父组件还原焦点。
  const panelRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    panelRef.current?.focus();
  }, []);
  const [ai, setAi] = useState(initial.ai);
  const [mcpServers, setMcpServers] = useState(() => cloneMcpServers(initial.mcpServers));
  const [terminal, setTerminal] = useState(initial.terminal);
  const [graphics, setGraphics] = useState(() => ({
    resolution: initial.graphics?.resolution ?? "1600x900",
    fps: initial.graphics?.fps ?? 30,
    decode: initial.graphics?.decode ?? "auto",
    rdpShare: initial.graphics?.rdpShare ?? {
      enabled: false,
      directory: "",
      readOnly: true,
    },
  }));
  // 共享目录的两道确认：启用（首次）与切换读写（每次都确认）。
  const [shareConfirm, setShareConfirm] = useState<null | "enable" | "write">(null);
  const rdpShare = graphics.rdpShare ?? {
    enabled: false,
    directory: "",
    readOnly: true,
  };
  const updateShare = (patch: Partial<typeof rdpShare>) =>
    setGraphics({ ...graphics, rdpShare: { ...rdpShare, ...patch } });
  const [accent, setAccent] = useState(initial.accent ?? "joker");
  const [background, setBackground] = useState(initial.background ?? "joker");
  const [uiScale, setUiScale] = useState(clampUiScale(initial.uiScale));
  const [uiFontSize, setUiFontSize] = useState(clampUiFontSize(initial.uiFontSize));
  const [uiDensity, setUiDensity] = useState<UiDensity>(normalizeUiDensity(initial.uiDensity));
  // 背景预览卡直接使用所选预设的颜色，不受行内令牌覆盖顺序影响。
  const previewBg = getBackground(background);
  const [logging, setLogging] = useState<AppSettings["logging"]>(
    initial.logging ?? { enabled: false, transferLog: true, commandLog: true },
  );
  const [cleanup, setCleanup] = useState<AppSettings["cleanup"]>(
    initial.cleanup ?? { enabled: false, purgeAudit: true, server: true },
  );
  const [themeQuery, setThemeQuery] = useState("");
  const [themeMode, setThemeMode] = useState<ThemeMode>("all");
  const [saving, setSaving] = useState(false);
  const [exportingMigration, setExportingMigration] = useState(false);
  const [migrationNotice, setMigrationNotice] = useState<{
    kind: "ok" | "info" | "error";
    text: string;
  } | null>(null);
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<string | null>(null);
  // ── MCP 管理状态 ──
  const [mcpStatus, setMcpStatus] = useState<Record<string, string | null>>({});
  const [mcpTools, setMcpTools] = useState<Record<string, McpToolInfo[]>>({});
  const [mcpBusy, setMcpBusy] = useState<Record<string, boolean>>({});
  const [mcpOpenTools, setMcpOpenTools] = useState<Record<string, boolean>>({});
  const [callServer, setCallServer] = useState("");
  const [callTool, setCallTool] = useState("");
  const [callArgs, setCallArgs] = useState("{}");
  const [callResult, setCallResult] = useState<string | null>(null);
  const [calling, setCalling] = useState(false);
  // ── MCP 服务端信息 / 客户端配置模板 / 审计日志 ──
  const [serverInfo, setServerInfo] = useState<McpServerInfo | null>(null);
  const [configTarget, setConfigTarget] = useState<McpClientKind>("cursor");
  const [mcpConfigMode, setMcpConfigMode] = useState<"http" | "stdio">("http");
  const [allowLevel, setAllowLevel] = useState<"read" | "write" | "dangerous">(
    () =>
      initial.mcpHttp?.grantLevel === "write" || initial.mcpHttp?.grantLevel === "dangerous"
        ? initial.mcpHttp.grantLevel
        : "read",
  );
  const [mcpHttpEnabled, setMcpHttpEnabled] = useState<boolean>(
    () => initial.mcpHttp?.enabled ?? false,
  );
  const [mcpHttpHost, setMcpHttpHost] = useState<string>(
    () => initial.mcpHttp?.host || "127.0.0.1",
  );
  const [mcpHttpPort, setMcpHttpPort] = useState<string>(
    () => String(initial.mcpHttp?.port ?? 18923),
  );
  const [mcpHttpAllowLocalFs, setMcpHttpAllowLocalFs] = useState<boolean>(
    () => initial.mcpHttp?.allowLocalFs ?? false,
  );
  const [mcpHttpStatus, setMcpHttpStatus] = useState<McpHttpStatus | null>(null);
  const [mcpHttpBusy, setMcpHttpBusy] = useState(false);
  const [mcpHttpError, setMcpHttpError] = useState("");
  /** 仅在首次开启/重置/主口令解锁后暂存于内存，关闭设置页自动销毁。 */
  const [mcpVisibleToken, setMcpVisibleToken] = useState<string | null>(null);
  const [mcpTokenOnceBanner, setMcpTokenOnceBanner] = useState(false);
  const [mcpRevealOpen, setMcpRevealOpen] = useState(false);
  const [mcpRevealPass, setMcpRevealPass] = useState("");
  const [mcpRevealErr, setMcpRevealErr] = useState("");
  const [mcpRevealBusy, setMcpRevealBusy] = useState(false);
  const [mcpAllowedTags, setMcpAllowedTags] = useState<string[]>(
    () => initial.mcpAllowedTags ?? [],
  );
  const [mcpAllowedHosts, setMcpAllowedHosts] = useState<string[]>(
    () => initial.mcpAllowedHosts ?? [],
  );
  const [mcpHostInput, setMcpHostInput] = useState("");
  const [mcpProfileQuery, setMcpProfileQuery] = useState("");
  const [bgFilter, setBgFilter] = useState<"all" | "dark" | "light">("all");
  const [savedProfiles, setSavedProfiles] = useState<Profile[]>([]);
  const [availableTags, setAvailableTags] = useState<string[]>([]);
  const [auditLines, setAuditLines] = useState<string[]>([]);
  // ── 主机密钥（known_hosts）导入 ──
  const [knownHostsText, setKnownHostsText] = useState("");
  const [knownHostsResult, setKnownHostsResult] =
    useState<KnownHostsImportResult | null>(null);
  const [knownHostsBusy, setKnownHostsBusy] = useState(false);
  const knownHostsSourceRef = useRef<{ path?: string; text?: string } | null>(null);
  // ── 凭证保险库 ──
  const [vault, setVault] = useState<VaultStatus | null>(null);
  const [vaultPass, setVaultPass] = useState("");
  const [vaultConfirm, setVaultConfirm] = useState("");
  const [vaultOldPass, setVaultOldPass] = useState("");
  const [vaultNewPass, setVaultNewPass] = useState("");
  const [vaultNewConfirm, setVaultNewConfirm] = useState("");
  const [vaultExportPass, setVaultExportPass] = useState("");
  const [vaultBusy, setVaultBusy] = useState(false);
  // 最近一次已保存设置的基线：用于判断弹框内是否有未保存编辑。
  // 外部 settings:changed 只在无未保存编辑时才允许覆盖表单。
  const baselineRef = useRef<AppSettings>(normalizeSettings(initial));

  const currentSettings = (): AppSettings => ({
    ai,
    // 深拷贝，避免保存/测试时把编辑中的 env/scope 引用暴露给后端序列化层。
    mcpServers: cloneMcpServers(mcpServers),
    terminal,
    graphics,
    logging,
    cleanup,
    accent,
    background,
    uiScale,
    uiFontSize,
    uiDensity,
    mcpAllowedTags,
    mcpAllowedHosts,
    mcpHttp: mcpHttpSettingsFromForm({
      enabled: mcpHttpEnabled,
      host: mcpHttpHost,
      port: mcpHttpPort,
      grantLevel: allowLevel,
      allowLocalFs: mcpHttpAllowLocalFs,
    }),
  });

  const providerType: AiProviderType =
    (ai.provider?.type as AiProviderType) ?? "OpenAI";
  const providerDef =
    AI_PROVIDERS.find((p) => p.type === providerType) ?? AI_PROVIDERS[0];
  // 兼容旧配置/部分字段：后端可能返回 accessPolicy 但缺数组字段，逐项兜底避免 .join/.includes 崩溃。
  const accessPolicy = {
    ...DEFAULT_AI_ACCESS,
    ...(ai.accessPolicy ?? {}),
    allowedHosts: ai.accessPolicy?.allowedHosts ?? DEFAULT_AI_ACCESS.allowedHosts,
    allowedActions: ai.accessPolicy?.allowedActions ?? DEFAULT_AI_ACCESS.allowedActions,
  };
  // 自动工具调用设置：旧配置缺字段时默认关闭（与后端 AutoToolSettings::default 一致）。
  // 曾经这里默认开启，保存时会把用户从未打开过的自动调用静默打开。
  const autoTools = ai.autoTools ?? { enabled: false, maxRounds: 8, maxCalls: 16 };

  /** 保存/测试前补全新字段：provider + accessPolicy 始终写入，旧字段保留兼容。 */
  const buildSettings = (): AppSettings => {
    const base = currentSettings();
    return {
      ...base,
      ai: {
        ...base.ai,
        provider: {
          ...(ai.provider ?? {}),
          type: providerType,
          baseUrl: ai.baseUrl,
          apiKey: ai.apiKey,
          model: ai.model,
          ...(providerType === "Anthropic"
            ? { maxTokens: ai.provider?.maxTokens ?? 4096 }
            : {}),
        },
        accessPolicy: accessPolicy,
      },
    };
  };

  /** 切换供应商：套用默认端点/模型，并同步写回兼容字段。 */
  const switchProvider = (type: AiProviderType) => {
    const def = AI_PROVIDERS.find((p) => p.type === type) ?? AI_PROVIDERS[0];
    setAi((prev) => ({
      ...prev,
      baseUrl: def.baseUrl,
      model: def.model,
      apiKey: def.needKey ? prev.apiKey : "",
      provider: {
        type,
        baseUrl: def.baseUrl,
        model: def.model,
        apiKey: def.needKey ? prev.apiKey : "",
        ...(def.maxTokens != null ? { maxTokens: def.maxTokens } : {}),
      },
    }));
  };

  /** 编辑供应商字段：同时更新 ai 顶层的兼容字段与 provider 内字段。 */
  const setProviderField = (key: string, value: string | number) => {
    setAi((prev) => ({
      ...prev,
      ...(key === "baseUrl" ? { baseUrl: String(value) } : {}),
      ...(key === "apiKey" ? { apiKey: String(value) } : {}),
      ...(key === "model" ? { model: String(value) } : {}),
      provider: { ...(prev.provider ?? {}), type: providerType, [key]: value },
    }));
  };

  const updateAccess = (patch: Partial<AiAccessPolicy>) => {
    setAi((prev) => ({
      ...prev,
      accessPolicy: {
        ...DEFAULT_AI_ACCESS,
        ...(prev.accessPolicy ?? {}),
        ...patch,
      },
    }));
  };

  /** 拉取本机 MCP 服务端信息（真实 exe 路径 / 工具目录 / 授权策略）。 */
  const refreshServerInfo = useCallback(async () => {
    try {
      setServerInfo(await api.mcpServerInfo());
    } catch {
      /* 浏览器预览或后端不可用时保持为空 */
    }
  }, []);

  /** 读取 MCP 审计文件末尾（GUI 内查看服务端调用记录）。 */
  const refreshAudit = useCallback(async () => {
    try {
      setAuditLines(await api.mcpAuditTail(100));
    } catch {
      setAuditLines([]);
    }
  }, []);

  // 弹框尺寸随视口变化：小屏自动回落，最大化时跟随视口。
  useEffect(() => {
    const onResize = () => {
      const vp = viewportSize();
      viewportRef.current = vp;
      setRect((r) =>
        maximized
          ? {
              x: DIALOG_MARGIN,
              y: DIALOG_MARGIN,
              w: Math.max(320, vp.w - DIALOG_MARGIN * 2),
              h: Math.max(240, vp.h - DIALOG_MARGIN * 2),
            }
          : clampDialogRect(r, vp.w, vp.h),
      );
    };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, [maximized]);

  // 导航点击后滚动到目标小节（等 React 完成渲染后再执行）。
  useEffect(() => {
    const sub = pendingScrollRef.current;
    if (!sub) return;
    pendingScrollRef.current = null;
    scrollLockUntilRef.current = Date.now() + 480;
    subRefs.current[sub]?.scrollIntoView({ block: "start", behavior: "smooth" });
  }, [section, activeSub]);

  // 切换大区/小节：把同一大区的小节全部渲染出来，导航只负责滚动定位。
  const goSub = (sub: SubId) => {
    setSection(SECTION_OF[sub]);
    setActiveSub(sub);
    pendingScrollRef.current = sub;
  };

  /** 右侧内容区滚动联动左侧导航高亮（含滚到底部时强制激活最后一项）。 */
  const handleContentScroll = () => {
    if (Date.now() < scrollLockUntilRef.current) return;
    const container = contentScrollRef.current;
    if (!container) return;
    const nav = NAV.find((n) => n.id === section);
    if (!nav || nav.children.length === 0) return;
    const { scrollTop, clientHeight, scrollHeight } = container;
    // 已滑到底部（含 12px 容差）：直接高亮当前大区最后一个子菜单，避免短小节永远无法命中顶部阈值。
    if (scrollTop + clientHeight >= scrollHeight - 12) {
      const last = nav.children[nav.children.length - 1].id;
      if (activeSub !== last) setActiveSub(last);
      return;
    }
    const containerTop = container.getBoundingClientRect().top;
    let current: SubId = nav.children[0].id;
    for (const child of nav.children) {
      const el = subRefs.current[child.id];
      if (!el) continue;
      if (el.getBoundingClientRect().top - containerTop <= 56) {
        current = child.id;
      }
    }
    if (activeSub !== current) setActiveSub(current);
  };

  const goSection = (nav: NavSection) => {
    const first = nav.children[0]?.id;
    if (first) goSub(first);
    else {
      setSection(nav.id);
      setActiveSub(null);
    }
  };

  // 搜索：过滤左侧导航（只保留命中关键字的小节），点击即跳转。
  const filteredNav = useMemo(() => {
    const q = navQuery.trim().toLowerCase();
    if (!q) return NAV;
    return NAV.map((g) => ({
      ...g,
      children: g.children.filter((c) =>
        `${c.name} ${c.keywords.join(" ")}`.toLowerCase().includes(q),
      ),
    })).filter((g) => g.children.length > 0 || g.name.toLowerCase().includes(q));
  }, [navQuery]);

  /** 八向拖拽缩放：拖拽期间禁用文字选择，结束后持久化尺寸。 */
  const startResize = (dir: ResizeDir) => (e: React.MouseEvent) => {
    if (e.button !== 0 || maximized) return;
    e.preventDefault();
    e.stopPropagation();
    const startX = e.clientX;
    const startY = e.clientY;
    const startRect = rectRef.current;
    const prevSelect = document.body.style.userSelect;
    const prevCursor = document.body.style.cursor;
    document.body.style.userSelect = "none";
    document.body.style.cursor = RESIZE_CURSOR[dir];
    const onMove = (ev: MouseEvent) => {
      const vp = viewportRef.current;
      const dx = ev.clientX - startX;
      const dy = ev.clientY - startY;
      let { x, y, w, h } = startRect;
      if (dir.includes("e")) w = startRect.w + dx;
      if (dir.includes("s")) h = startRect.h + dy;
      if (dir.includes("w")) w = startRect.w - dx;
      if (dir.includes("n")) h = startRect.h - dy;
      const maxW = Math.max(320, vp.w - DIALOG_MARGIN * 2);
      const maxH = Math.max(240, vp.h - DIALOG_MARGIN * 2);
      w = Math.min(Math.max(w, Math.min(DIALOG_MIN_W, maxW)), maxW);
      h = Math.min(Math.max(h, Math.min(DIALOG_MIN_H, maxH)), maxH);
      // 从西/北边拖拽时保持对侧固定。
      if (dir.includes("w")) x = startRect.x + (startRect.w - w);
      if (dir.includes("n")) y = startRect.y + (startRect.h - h);
      x = Math.min(Math.max(x, DIALOG_MARGIN), Math.max(DIALOG_MARGIN, vp.w - w - DIALOG_MARGIN));
      y = Math.min(Math.max(y, DIALOG_MARGIN), Math.max(DIALOG_MARGIN, vp.h - h - DIALOG_MARGIN));
      setRect({ x, y, w, h });
    };
    const onUp = () => {
      window.removeEventListener("mousemove", onMove);
      document.body.style.userSelect = prevSelect;
      document.body.style.cursor = prevCursor;
      const r = rectRef.current;
      try {
        localStorage.setItem(DIALOG_SIZE_KEY, JSON.stringify({ w: r.w, h: r.h }));
      } catch {
        // 忽略隐私模式下的写入失败。
      }
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp, { once: true });
  };

  /** 双击标题栏 / 按钮：最大化 ↔ 还原（还原到拖拽前尺寸）。 */
  const toggleMaximize = () => {
    if (maximized) {
      setMaximized(false);
      const r = restoreRectRef.current ?? centeredDialogRect(loadDialogSize());
      setRect(clampDialogRect(r, viewportRef.current.w, viewportRef.current.h));
    } else {
      restoreRectRef.current = rectRef.current;
      setMaximized(true);
      const vp = viewportRef.current;
      setRect({
        x: DIALOG_MARGIN,
        y: DIALOG_MARGIN,
        w: Math.max(320, vp.w - DIALOG_MARGIN * 2),
        h: Math.max(240, vp.h - DIALOG_MARGIN * 2),
      });
    }
  };

  // initial 是父组件异步加载的配置：只有当前没有未保存编辑时才跟随它重同步，
  // 避免外部更新（如 app:resync 或另一窗口保存）覆盖用户正在编辑的内容。
  useEffect(() => {
    const next = normalizeSettings(initial);
    const current = currentSettings();
    if (!shouldAdoptExternalSettings(current, baselineRef.current, next)) {
      return;
    }
    baselineRef.current = next;
    if (settingsEqual(current, next)) return;
    setAi(next.ai);
    setMcpServers(next.mcpServers);
    setTerminal(next.terminal);
    setLogging(next.logging);
    setCleanup(next.cleanup);
    setAccent(next.accent);
    setBackground(next.background ?? "joker");
    setUiScale(clampUiScale(next.uiScale));
    setUiFontSize(clampUiFontSize(next.uiFontSize));
    setUiDensity(normalizeUiDensity(next.uiDensity));
    setMcpAllowedTags(next.mcpAllowedTags ?? []);
    setMcpAllowedHosts(next.mcpAllowedHosts ?? []);
    // MCP HTTP 表单的 5 个状态必须一起同步，否则外部更新后 currentSettings()
    // 与基线不一致，会误报未保存并反向覆盖另一窗口保存的配置。
    const http = mcpHttpFormFromSettings(next);
    setMcpHttpEnabled(http.enabled);
    setMcpHttpHost(http.host);
    setMcpHttpPort(http.port);
    setAllowLevel(http.grantLevel);
    setMcpHttpAllowLocalFs(http.allowLocalFs);
    if (next.graphics) {
      const g = next.graphics;
      setGraphics((cur) => ({
        resolution: g.resolution ?? cur.resolution,
        fps: g.fps ?? cur.fps,
        decode: g.decode ?? cur.decode,
        rdpShare: g.rdpShare ?? cur.rdpShare,
      }));
    }
    // currentSettings 每次渲染都是新函数；此 effect 只由 initial 身份变化触发。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [initial]);

  /** 拉取连接状态 + 已连接服务器的工具清单（只拉取，不执行任何工具）。 */
  const refreshMcp = useCallback(async () => {
    try {
      const st = await api.mcpStatus();
      setMcpStatus(Object.fromEntries(st.map((s) => [s.id, s.serverInfo ?? null])));
      const pairs = await Promise.all(
        st
          .filter((s) => s.serverInfo)
          .map(async (s) => {
            try {
              return [s.id, await api.mcpListTools(s.id)] as const;
            } catch {
              return [s.id, [] as McpToolInfo[]] as const;
            }
          }),
      );
      setMcpTools(Object.fromEntries(pairs));
    } catch {
      /* 静默：预览模式或未连接时状态为空 */
    }
  }, []);

  const refreshVault = useCallback(async () => {
    try {
      setVault(await api.vaultStatus());
    } catch (e) {
      onToast("error", String(e));
    }
  }, [onToast]);

  /** 保险库操作统一包装：忙碌态 + 错误提示 + 刷新状态。 */
  const runVault = async (fn: () => Promise<void>, okText: string) => {
    setVaultBusy(true);
    try {
      await fn();
      await refreshVault();
      onToast("info", okText);
    } catch (e) {
      onToast("error", String(e));
    } finally {
      setVaultBusy(false);
    }
  };

  /** 导入 known_hosts：默认只追加新条目；冲突需用户确认后追加。 */
  const importKnownHosts = async (
    source: { path?: string; text?: string },
    appendConflicts = false,
  ) => {
    knownHostsSourceRef.current = source;
    setKnownHostsBusy(true);
    try {
      const r = await api.importKnownHosts(source, appendConflicts);
      setKnownHostsResult(r);
      if (r.imported > 0) {
        onToast("info", `known_hosts 导入完成：写入 ${r.imported} 条`);
      } else if (r.conflicts > 0) {
        onToast("info", `有 ${r.conflicts} 条主机指纹冲突，默认未导入，请确认后再追加`);
      } else {
        onToast("info", "没有需要导入的新条目（全部已存在或为空）");
      }
    } catch (e) {
      onToast("error", String(e));
    } finally {
      setKnownHostsBusy(false);
    }
  };

  const pickKnownHostsFile = async () => {
    try {
      const { open } = await import("@tauri-apps/plugin-dialog");
      const picked = await open({ multiple: false, title: "选择 known_hosts 文件" });
      if (typeof picked === "string") await importKnownHosts({ path: picked });
    } catch (e) {
      onToast("error", String(e));
    }
  };

  // 只在挂载时刷新一次（原实现每次 render 都刷新，会导致无限重渲染）。
  useEffect(() => {
    void refreshMcp();
    void refreshVault();
    void refreshServerInfo();
    void refreshAudit();
  }, [refreshMcp, refreshVault, refreshServerInfo, refreshAudit]);

  // 终端配色：按名称搜索 + 深/浅色筛选
  const filteredThemes = useMemo(() => {
    const q = themeQuery.trim().toLowerCase();
    return TERM_THEMES.filter((t) => {
      const matchMode =
        themeMode === "all" || (themeMode === "dark" ? t.dark : !t.dark);
      const matchQuery =
        !q || t.name.toLowerCase().includes(q) || t.id.includes(q);
      return matchMode && matchQuery;
    });
  }, [themeQuery, themeMode]);
  const darkThemes = filteredThemes.filter((t) => t.dark);
  const lightThemes = filteredThemes.filter((t) => !t.dark);

  // 取消时把即时预览的强调色与背景还原到已保存值
  const closeDialog = () => {
    if (saving) return;
    applyAccent(initial.accent);
    applyBackground(initial.background);
    // 缩放是即时预览：取消时还原到已保存值。
    void applyUiScale(initial.uiScale);
    applyUiFontSize(initial.uiFontSize);
    applyUiDensity(initial.uiDensity);
    onClose();
  };
  // Esc 监听只注册一次（依赖 saving）：closeDialog 每次渲染都会重建，
  // 用 ref 保证回调里拿到的是最新 initial / saving，而不是首次渲染的闭包。
  const closeDialogRef = useRef(closeDialog);
  closeDialogRef.current = closeDialog;

  // 录制状态通过根节点标记告知应用级快捷键层：录制期间按键只属于录制器，
  // 否则 Alt+F4 / Ctrl+Shift+Q 会被当成退出而无法录入。
  useEffect(() => {
    if (!recordingShortcut) {
      delete document.documentElement.dataset.jshRecordingShortcut;
      return;
    }
    document.documentElement.dataset.jshRecordingShortcut = "1";
    return () => {
      delete document.documentElement.dataset.jshRecordingShortcut;
    };
  }, [recordingShortcut]);

  // Esc 关闭（正在录制快捷键时 Esc 只取消录制，不关闭设置）；保存中锁定关闭。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (recordingShortcut) {
        e.preventDefault();
        e.stopPropagation();
        if (e.key === "Escape") {
          setRecordingShortcut(null);
          return;
        }
        const combo = formatKeyCombo(e);
        if (combo) {
          const conflict = findShortcutConflict(recordingShortcut, combo, customShortcuts);
          if (conflict) {
            onToast("error", shortcutConflictMessage(conflict));
            return;
          }
          const next = { ...customShortcuts, [recordingShortcut]: combo };
          setCustomShortcuts(next);
          saveCustomShortcuts(next);
          setRecordingShortcut(null);
          onToast("info", `快捷键已更新为 ${combo}`);
        }
        return;
      }
      if (e.key === "Escape" && !saving) closeDialogRef.current();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [saving, recordingShortcut, customShortcuts, onToast]);

  const exportMigrationFile = async () => {
    if (exportingMigration) return;
    setExportingMigration(true);
    try {
      const result = await exportLegacyPreferencesWithTauri();
      if (result.status === "exported") {
        setMigrationNotice({
          kind: "ok",
          text: `已导出 ${result.keyCount} 项界面偏好（${result.bytes} 字节）：${result.path}`,
        });
        onToast("info", "界面偏好迁移文件已导出");
      } else if (result.status === "skipped") {
        if (result.reason === "not-tauri") {
          setMigrationNotice({
            kind: "info",
            text: "浏览器预览模式无法写入本地文件，请在桌面版中使用。",
          });
        } else {
          // 用户取消保存对话框：不报错，清空旧提示。
          setMigrationNotice(null);
        }
      } else {
        setMigrationNotice({ kind: "error", text: `导出失败：${result.message}` });
        onToast("error", `导出迁移文件失败：${result.message}`);
      }
    } catch (e) {
      setMigrationNotice({ kind: "error", text: `导出失败：${String(e)}` });
    } finally {
      setExportingMigration(false);
    }
  };

  const save = async () => {
    setSaving(true);
    try {
      const settings = buildSettings();
      await api.saveSettings(settings);
      // 已落盘：同步 provider 等派生字段并更新基线，
      // 之后的外部更新不再被视为“覆盖未保存编辑”。
      setAi(settings.ai);
      baselineRef.current = normalizeSettings(settings);
      onToast("info", "设置已保存");
      onSaved(settings);
    } catch (e) {
      onToast("error", String(e));
    } finally {
      setSaving(false);
    }
  };

  const testAi = async () => {
    setTesting(true);
    setTestResult(null);
    try {
      const msg = await api.testAi(buildSettings());
      setTestResult(msg);
    } catch (e) {
      setTestResult(String(e));
    } finally {
      setTesting(false);
    }
  };

  const fetchAiModels = async () => {
    setFetchingModels(true);
    setModelsError(null);
    try {
      const list = await api.listAiModels(buildSettings());
      setFetchedModels(list);
      if (list.length === 0) {
        setModelsError("端点返回了空的模型列表");
      } else {
        onToast("info", `已获取 ${list.length} 个可用模型`);
      }
    } catch (e) {
      setModelsError(String(e));
    } finally {
      setFetchingModels(false);
    }
  };

  const updateServer = (id: string, patch: Partial<McpServerConfig>) => {
    setMcpServers((list) =>
      list.map((s) => (s.id === id ? { ...s, ...patch } : s)),
    );
  };

  /** 访问策略编辑：启用时补默认 scope，禁用时移除 scope（后端按 None 处理）。 */
  const updateScope = (id: string, patch: Partial<McpScope> | null) => {
    setMcpServers((list) =>
      list.map((s) => {
        if (s.id !== id) return s;
        if (patch === null) {
          const next = { ...s };
          delete next.scope;
          return next;
        }
        return {
          ...s,
          scope: { ...DEFAULT_MCP_SCOPE, ...(s.scope ?? {}), ...patch },
        };
      }),
    );
  };

  const addServer = () => {
    const id = `mcp-${Date.now()}`;
    setMcpServers((list) => [
      ...list,
      {
        id,
        name: "新 MCP 服务器",
        command: "",
        args: [],
        env: {},
        enabled: true,
        autoStart: false,
      },
    ]);
  };

  const removeServer = async (s: McpServerConfig) => {
    if (mcpStatus[s.id]) {
      try {
        await api.mcpDisconnect(s.id);
      } catch {
        /* 连接可能已断开，继续移除本地配置 */
      }
    }
    setMcpServers((list) => list.filter((x) => x.id !== s.id));
    setMcpTools((m) => {
      const next = { ...m };
      delete next[s.id];
      return next;
    });
    if (callServer === s.id) {
      setCallServer("");
      setCallTool("");
    }
    void refreshMcp();
  };

  /** 连接前先落盘，确保后端 mcp_connect 能按 id 找到刚编辑/新增的配置。 */
  const connectServer = async (s: McpServerConfig) => {
    if (!s.command.trim()) {
      onToast("error", "请先填写启动命令");
      return;
    }
    setMcpBusy((m) => ({ ...m, [s.id]: true }));
    try {
      // 仅落盘，不调用 onSaved（父组件会据此关闭设置窗口）。
      const settings = buildSettings();
      await api.saveSettings(settings);
      // 落盘成功即成为新基线（否则后续外部更新会被误判为覆盖编辑）。
      setAi(settings.ai);
      baselineRef.current = normalizeSettings(settings);
      let info: string;
      try {
        info = await api.mcpConnect(s.id);
      } catch (e) {
        // 保存设置会触发 autoStart，可能已经连上；视为成功。
        if (!String(e).includes("已连接")) throw e;
        info = mcpStatus[s.id] || "已连接";
      }
      onToast("info", `已连接 ${s.name}：${info}`);
      setCallServer(s.id);
    } catch (e) {
      onToast("error", String(e));
    } finally {
      setMcpBusy((m) => ({ ...m, [s.id]: false }));
      void refreshMcp();
    }
  };

  const disconnectServer = async (s: McpServerConfig) => {
    setMcpBusy((m) => ({ ...m, [s.id]: true }));
    try {
      await api.mcpDisconnect(s.id);
      onToast("info", `已断开 ${s.name}`);
    } catch (e) {
      onToast("error", String(e));
    } finally {
      setMcpBusy((m) => ({ ...m, [s.id]: false }));
      void refreshMcp();
    }
  };

  const invokeTool = async () => {
    if (!callServer || !callTool.trim()) {
      onToast("error", "请选择服务器与工具");
      return;
    }
    let parsed: Record<string, unknown>;
    try {
      parsed = JSON.parse(callArgs || "{}");
    } catch (e) {
      onToast("error", `参数不是合法 JSON：${String(e)}`);
      return;
    }
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      onToast("error", "参数必须是 JSON 对象");
      return;
    }
    setCalling(true);
    setCallResult(null);
    try {
      const r = await api.mcpCallTool(callServer, callTool.trim(), parsed);
      setCallResult(
        `[${r.decision}] ${r.tool} @ ${r.server}\n${r.output || "（无输出）"}`,
      );
    } catch (e) {
      setCallResult(`调用失败：${String(e)}`);
    } finally {
      setCalling(false);
    }
  };

  const activeNav = NAV.find((n) => n.id === section) ?? NAV[0];
  const activeSubName = activeNav.children.find((c) => c.id === activeSub)?.name;
  // 当前大区下应渲染的小节（搜索只过滤导航，不影响内容完整性）。
  const shown = new Set<SubId>(activeNav.children.map((c) => c.id));
  const registerSub = (id: SubId, el: HTMLElement | null) => {
    subRefs.current[id] = el;
  };
  // 加载已保存连接与分组标签，供 MCP 服务端按 IP/别名、已有连接或分组标签授权。
  useEffect(() => {
    let alive = true;
    void api
      .listProfiles()
      .then((list) => {
        if (!alive) return;
        setSavedProfiles(list);
        const set = new Set<string>();
        for (const p of list) {
          const g = (p.group ?? "").trim();
          if (g) set.add(g);
        }
        setAvailableTags(Array.from(set).sort((a, b) => a.localeCompare(b)));
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, []);

  const addMcpHostsFromInput = () => {
    const tokens = mcpHostInput
      .split(/[,，\s]+/)
      .map((s) => s.trim())
      .filter(Boolean);
    if (tokens.length === 0) return;
    setMcpAllowedHosts((cur) => {
      const next = [...cur];
      for (const tok of tokens) {
        if (!next.some((x) => x.toLowerCase() === tok.toLowerCase())) {
          next.push(tok);
        }
      }
      return next;
    });
    setMcpHostInput("");
  };

  const toggleMcpHostValue = (val: string) => {
    const trimmed = val.trim();
    if (!trimmed) return;
    setMcpAllowedHosts((cur) =>
      cur.some((x) => x.toLowerCase() === trimmed.toLowerCase())
        ? cur.filter((x) => x.toLowerCase() !== trimmed.toLowerCase())
        : [...cur, trimmed],
    );
  };

  const isProfileSelectedForMcp = (p: Profile) => {
    const name = p.name.trim();
    const addr = p.address.trim();
    const bareHost = addr.includes(":") && !addr.startsWith("[") ? addr.split(":")[0] : addr;
    return mcpAllowedHosts.some(
      (h) =>
        (name && h.toLowerCase() === name.toLowerCase()) ||
        (addr && h.toLowerCase() === addr.toLowerCase()) ||
        (bareHost && h.toLowerCase() === bareHost.toLowerCase()),
    );
  };

  const filteredMcpProfiles = useMemo(() => {
    const q = mcpProfileQuery.trim().toLowerCase();
    if (!q) return savedProfiles;
    return savedProfiles.filter((p) =>
      `${p.name} ${p.address} ${p.protocol} ${p.group ?? ""}`
        .toLowerCase()
        .includes(q),
    );
  }, [savedProfiles, mcpProfileQuery]);

  const hasUnsavedChanges = !settingsEqual(
    normalizeSettings(currentSettings()),
    baselineRef.current,
  );

  const mcpHttpInitRef = useRef(false);
  useEffect(() => {
    void api
      .mcpHttpStatus()
      .then((st) => {
        setMcpHttpStatus(st);
        setMcpHttpEnabled(st.enabled);
        setMcpHttpHost(st.host || "127.0.0.1");
        setMcpHttpPort(String(st.port || 18923));
        setMcpHttpAllowLocalFs(st.allowLocalFs);
        setAllowLevel(st.grantLevel);
        mcpHttpInitRef.current = true;
      })
      .catch(() => {});
  }, []);

  /** 实时应用内置 MCP HTTP 服务配置（改开关、地址、端口、权限、连接范围均即时生效）。 */
  const applyMcpHttpNow = async (overrides?: {
    enabled?: boolean;
    host?: string;
    port?: number;
    grantLevel?: "read" | "write" | "dangerous";
    allowLocalFs?: boolean;
    allowedTags?: string[];
    allowedHosts?: string[];
    silent?: boolean;
  }) => {
    const nextEnabled = overrides?.enabled ?? mcpHttpEnabled;
    const nextHost = (overrides?.host ?? mcpHttpHost).trim() || "127.0.0.1";
    const parsedPort = overrides?.port ?? Number(mcpHttpPort);
    if (!Number.isInteger(parsedPort) || parsedPort < 1024 || parsedPort > 65535) {
      setMcpHttpError("监听端口必须为 1024–65535 之间的整数");
      return;
    }
    const nextGrant = overrides?.grantLevel ?? allowLevel;
    const nextLocalFs = overrides?.allowLocalFs ?? mcpHttpAllowLocalFs;
    const nextTags = overrides?.allowedTags ?? mcpAllowedTags;
    const nextHosts = overrides?.allowedHosts ?? mcpAllowedHosts;

    setMcpHttpBusy(true);
    setMcpHttpError("");
    try {
      const res = await api.mcpHttpApply({
        enabled: nextEnabled,
        host: nextHost,
        port: parsedPort,
        grantLevel: nextGrant,
        allowLocalFs: nextLocalFs,
        allowedTags: nextTags,
        allowedHosts: nextHosts,
      });
      setMcpHttpStatus(res.status);
      setMcpHttpEnabled(res.status.enabled);
      setMcpHttpHost(res.status.host);
      setMcpHttpPort(String(res.status.port));
      setMcpHttpAllowLocalFs(res.status.allowLocalFs);
      setAllowLevel(res.status.grantLevel);
      // 同步 baseline，避免实时应用后底部仍提示“有未保存更改”
      baselineRef.current = normalizeSettings({
        ...baselineRef.current,
        mcpAllowedTags: nextTags,
        mcpAllowedHosts: nextHosts,
        mcpHttp: {
          enabled: res.status.enabled,
          host: res.status.host,
          port: res.status.port,
          grantLevel: res.status.grantLevel,
          allowLocalFs: res.status.allowLocalFs,
        },
      });
      if (res.newlyGeneratedToken) {
        setMcpVisibleToken(res.newlyGeneratedToken);
        setMcpTokenOnceBanner(true);
        onToast("info", "内置 MCP HTTP 服务已开启，已生成强制 Auth Token（仅显示一次，请立即保存）");
      } else if (!overrides?.silent) {
        onToast(
          "info",
          res.status.running
            ? `内置 MCP HTTP 服务已实时生效（${res.status.url}）`
            : "内置 MCP HTTP 服务已停止",
        );
      }
    } catch (e) {
      const msg = String(e);
      setMcpHttpError(msg);
      onToast("error", msg);
    } finally {
      setMcpHttpBusy(false);
    }
  };

  // 内置 MCP HTTP 服务运行期间，修改授权连接范围（标签/IP/别名）实时热同步到服务端。
  useEffect(() => {
    if (!mcpHttpInitRef.current || !mcpHttpEnabled) return;
    const t = setTimeout(() => {
      void applyMcpHttpNow({
        allowedTags: mcpAllowedTags,
        allowedHosts: mcpAllowedHosts,
        silent: true,
      });
    }, 180);
    return () => clearTimeout(t);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mcpAllowedTags, mcpAllowedHosts]);

  const rotateMcpToken = async () => {
    setMcpHttpBusy(true);
    setMcpHttpError("");
    try {
      const res = await api.mcpHttpRotateToken();
      setMcpHttpStatus(res.status);
      if (res.newlyGeneratedToken) {
        setMcpVisibleToken(res.newlyGeneratedToken);
        setMcpTokenOnceBanner(true);
      }
      onToast("info", "MCP Auth Token 已重置并实时生效，旧 Token 立即失效");
    } catch (e) {
      const msg = String(e);
      setMcpHttpError(msg);
      onToast("error", msg);
    } finally {
      setMcpHttpBusy(false);
    }
  };

  const revealMcpToken = async () => {
    setMcpRevealBusy(true);
    setMcpRevealErr("");
    try {
      const tok = await api.mcpHttpRevealToken(
        mcpHttpStatus?.authRequiresVaultPassphrase ? mcpRevealPass : undefined,
      );
      setMcpVisibleToken(tok);
      setMcpTokenOnceBanner(false);
      setMcpRevealOpen(false);
      setMcpRevealPass("");
      onToast("info", "主口令校验通过，已临时显示历史 MCP Auth Token 与完整配置");
    } catch (e) {
      setMcpRevealErr(String(e));
    } finally {
      setMcpRevealBusy(false);
    }
  };

  // MCP 客户端配置模板：实时随传输模式（内置 HTTP / stdio）、地址端口、Token、授权级别与连接范围刷新。
  const allowTokens = [
    ...(allowLevel === "read" ? [] : [allowLevel]),
    ...(mcpHttpAllowLocalFs ? ["local-fs"] : []),
    ...mcpAllowedTags.map((t) => `tag:${t}`),
    ...mcpAllowedHosts.map((h) => `host:${h}`),
  ];
  const mcpArgs = [
    "--mcp-server",
    ...(allowTokens.length > 0 ? ["--mcp-allow", allowTokens.join(",")] : []),
  ];
  const liveHttpUrl = (() => {
    const h = mcpHttpHost.trim() || "127.0.0.1";
    const displayHost = h === "0.0.0.0" || h === "::" ? "127.0.0.1" : h;
    const p = Math.min(65535, Math.max(1024, Number(mcpHttpPort) || 18923));
    return displayHost.includes(":") && !displayHost.startsWith("[")
      ? `http://[${displayHost}]:${p}/mcp`
      : `http://${displayHost}:${p}/mcp`;
  })();
  const configText =
    mcpConfigMode === "http"
      ? buildMcpHttpClientConfig(
          configTarget,
          liveHttpUrl,
          mcpVisibleToken || "<请点击上方查看历史 Token 或复制首次生成的 Token>",
        )
      : buildMcpClientConfig(
          configTarget,
          serverInfo?.exePath ?? "",
          mcpArgs,
        );
  const clientMeta =
    MCP_CLIENTS.find((c) => c.id === configTarget) ?? MCP_CLIENTS[0];

  return (
    <div className="fixed inset-0 z-40 jsh-overlay">
      <div
        ref={panelRef}
        tabIndex={-1}
        role="dialog"
        aria-modal="true"
        aria-label="设置"
        style={{ left: rect.x, top: rect.y, width: rect.w, height: rect.h }}
        className="animate-jsh-pop jsh-glass-card absolute flex overflow-hidden rounded-dialog border border-linehi/70 bg-panel/95 outline-none backdrop-blur-md"
      >
        {/* 八向缩放热区：只占边框几像素，不与内部滚动区/输入框抢事件。 */}
        {!maximized &&
          RESIZE_HANDLES.map((h) => (
            <div
              key={h.dir}
              aria-hidden
              onMouseDown={startResize(h.dir)}
              className={`absolute z-30 ${h.cls}`}
            />
          ))}

        {/* 左侧导航：大区分组 + 小节 */}
        <div className="flex w-56 shrink-0 flex-col border-r border-line/60 bg-bg/70 p-3">
          <div className="flex items-center gap-2.5 px-1.5 pb-3 pt-1">
            <span className="grid size-7 shrink-0 place-items-center rounded-lg bg-accentdim text-accent">
              <BrandIcon name="settings" className="size-4" />
            </span>
            <div className="min-w-0 flex-1">
              <div className="text-sm font-bold leading-tight text-txt1">系统设置</div>
              <div className="text-2xs text-txt3">v{serverInfo?.version ?? __APP_VERSION__}</div>
            </div>
          </div>
          <div className="relative pb-2.5">
            <Search className="pointer-events-none absolute left-2.5 top-[13px] size-3.5 -translate-y-1/2 text-txt3" />
            <input
              className="h-7 w-full rounded-lg border border-line/80 bg-input py-1 pl-8 pr-7 text-2xs outline-none placeholder:text-txt3 focus:border-accent"
              placeholder="搜索设置项…"
              value={navQuery}
              onChange={(e) => setNavQuery(e.target.value)}
            />
            {navQuery && (
              <button
                type="button"
                aria-label="清除搜索"
                onClick={() => setNavQuery("")}
                className="absolute right-2 top-[13px] grid size-4 -translate-y-1/2 place-items-center rounded text-txt3 hover:text-txt1"
              >
                <X className="size-3" />
              </button>
            )}
          </div>
          <div className="min-h-0 flex-1 space-y-1.5 overflow-y-auto pr-0.5">
            {filteredNav.length === 0 && (
              <div className="px-2 py-4 text-center text-2xs text-txt3">没有匹配的设置项</div>
            )}
            {filteredNav.map((group) => (
              <div key={group.id} className="space-y-0.5">
                <button
                  onClick={() => goSection(group)}
                  className={`flex h-7 w-full items-center gap-2 rounded-lg px-2 text-2xs font-semibold transition ${
                    section === group.id
                      ? group.children.length === 0
                        ? "bg-accentdim text-accent"
                        : "text-accent"
                      : "text-txt3 hover:bg-raised/60 hover:text-txt1"
                  }`}
                >
                  <group.icon className="size-3.5 shrink-0" />
                  <span className="truncate">{group.name}</span>
                </button>
                {group.children.map((child) => (
                  <button
                    key={child.id}
                    onClick={() => goSub(child.id)}
                    className={`relative flex h-7 w-full items-center rounded-lg pl-8 pr-2 text-xs transition ${
                      activeSub === child.id
                        ? "bg-accentdim font-semibold text-accent"
                        : "text-txt2 hover:bg-raised/60 hover:text-txt1"
                    }`}
                  >
                    {activeSub === child.id && (
                      <span className="absolute left-3.5 top-1/2 h-3.5 w-0.5 -translate-y-1/2 rounded-full bg-accent" />
                    )}
                    <span className="truncate">{child.name}</span>
                  </button>
                ))}
              </div>
            ))}
          </div>
          <div className="mt-2 border-t border-line/50 px-1.5 pt-2.5 text-2xs leading-relaxed text-txt3">
            配置保存在本地加密数据库，密钥不会写入明文日志。
          </div>
        </div>

        {/* 右侧内容 */}
        <div className="flex min-w-0 flex-1 flex-col">
          <div
            className="flex select-none items-center gap-2.5 border-b border-line/70 bg-panel/60 px-5 py-3"
            onDoubleClick={toggleMaximize}
            title="双击最大化 / 还原"
          >
            <span className="grid size-7 shrink-0 place-items-center rounded-lg bg-raised text-accent">
              <activeNav.icon className="size-4" />
            </span>
            <div className="min-w-0 flex-1">
              <div className="flex items-center gap-2">
                <span className="text-sm font-bold text-txt1">{activeNav.name}</span>
                {activeSubName && (
                  <span className="rounded-md bg-raised px-1.5 py-0.5 text-2xs font-medium text-txt2">
                    {activeSubName}
                  </span>
                )}
                {hasUnsavedChanges && (
                  <span className="inline-flex items-center gap-1 rounded-full bg-warn/15 px-2 py-0.5 text-2xs font-medium text-warn">
                    <span className="size-1.5 rounded-full bg-warn" />
                    未保存
                  </span>
                )}
              </div>
              <div className="truncate text-2xs text-txt3">{activeNav.desc}</div>
            </div>
            <button
              onClick={toggleMaximize}
              onDoubleClick={(e) => e.stopPropagation()}
              title={maximized ? "还原" : "最大化"}
              className="grid size-7 place-items-center rounded-lg text-txt2 transition hover:bg-raised hover:text-txt1"
            >
              {maximized ? (
                <Minimize2 className="size-4" />
              ) : (
                <Maximize2 className="size-4" />
              )}
            </button>
            <button
              onClick={closeDialog}
              onDoubleClick={(e) => e.stopPropagation()}
              aria-label="关闭设置"
              className="grid size-7 place-items-center rounded-lg text-txt2 transition hover:bg-raised hover:text-txt1"
            >
              <BrandIcon name="close" className="size-4" />
            </button>
          </div>

          <div
            ref={contentScrollRef}
            onScroll={handleContentScroll}
            data-density-surface="settings"
            className="min-h-0 flex-1 overflow-y-auto px-6 py-5"
          >
            <div className="mx-auto max-w-3xl">
            {shown.has("ai") && (
              <SubHeading
                id="ai"
                title="AI 配置"
                icon={Sparkles}
                register={registerSub}
              />
            )}
            {shown.has("ai") && (
              <div className="flex flex-col gap-3">
                <label className="flex cursor-pointer items-center gap-2 text-xs font-medium text-txt1">
                  <input
                    type="checkbox"
                    className="accent-accent"
                    checked={ai.enabled}
                    onChange={(e) => setAi({ ...ai, enabled: e.target.checked })}
                  />
                  启用内置 AI 助手
                </label>

                <Labeled label="供应商协议">
                  <select
                    className={`${inputCls} h-8`}
                    value={providerType}
                    onChange={(e) => switchProvider(e.target.value as AiProviderType)}
                  >
                    {AI_PROVIDERS.map((p) => (
                      <option key={p.type} value={p.type}>
                        {p.label}
                      </option>
                    ))}
                  </select>
                </Labeled>

                {(providerType === "OpenAI" ||
                  providerType === "Anthropic" ||
                  providerType === "Ollama") && (
                  <Labeled label="端点 Base URL">
                    <input
                      className={inputCls}
                      placeholder={providerDef.baseUrl}
                      value={ai.baseUrl}
                      onChange={(e) => setProviderField("baseUrl", e.target.value)}
                    />
                  </Labeled>
                )}
                {providerDef.needKey && (
                  <Labeled label="API Key（仅保存在本机，不写入明文日志）">
                    <input
                      type="password"
                      className={inputCls}
                      placeholder={providerType === "Anthropic" ? "sk-ant-..." : "sk-..."}
                      value={ai.apiKey}
                      onChange={(e) => setProviderField("apiKey", e.target.value)}
                    />
                  </Labeled>
                )}
                {providerType !== "Echo" && (
                  <Labeled label="模型">
                    <div className="flex items-center gap-2">
                      <input
                        className={`${inputCls} min-w-0 flex-1`}
                        placeholder={providerDef.model}
                        value={ai.model}
                        onChange={(e) => setProviderField("model", e.target.value)}
                      />
                      <button
                        type="button"
                        onClick={() => void fetchAiModels()}
                        disabled={fetchingModels}
                        className="flex h-8 shrink-0 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/70 px-2.5 text-xs font-medium text-txt1 transition hover:border-accent hover:text-accent disabled:opacity-50"
                      >
                        {fetchingModels && <Loader2 className="size-3.5 animate-spin" />}
                        获取模型
                      </button>
                    </div>
                    {fetchedModels.length > 0 && (
                      <div className="mt-1.5 flex items-center gap-2">
                        <select
                          className={`${inputCls} h-8 min-w-0 flex-1`}
                          value={fetchedModels.includes(ai.model) ? ai.model : ""}
                          onChange={(e) => {
                            if (e.target.value) setProviderField("model", e.target.value);
                          }}
                        >
                          <option value="">
                            选择已获取的模型（共 {fetchedModels.length} 个）…
                          </option>
                          {fetchedModels.map((m) => (
                            <option key={m} value={m}>
                              {m}
                            </option>
                          ))}
                        </select>
                      </div>
                    )}
                    {modelsError && (
                      <div className="mt-1 text-2xs text-danger">{modelsError}</div>
                    )}
                  </Labeled>
                )}
                {providerType === "Anthropic" && (
                  <Labeled label="最大输出 Token（maxTokens）">
                    <input
                      type="number"
                      min={1}
                      className={`${inputCls} !w-40`}
                      value={Number(ai.provider?.maxTokens ?? 4096)}
                      onChange={(e) =>
                        setProviderField("maxTokens", Number(e.target.value) || 4096)
                      }
                    />
                  </Labeled>
                )}
                {providerType === "Echo" && (
                  <div className="rounded-lg border border-line bg-input p-2.5 text-2xs text-txt3">
                    Echo 供应商无需端点 / 密钥 / 模型配置，用于本地连通性自测。
                  </div>
                )}

                <Labeled label="思考强度（Thinking / Reasoning Effort）">
                  <div className="flex flex-wrap items-center gap-1.5">
                    {(
                      [
                        ["off", "关闭"],
                        ["low", "低"],
                        ["medium", "中"],
                        ["high", "高"],
                      ] as const
                    ).map(([val, label]) => {
                      const active = (ai.thinkingEffort ?? "off") === val;
                      return (
                        <button
                          key={val}
                          type="button"
                          onClick={() => setAi({ ...ai, thinkingEffort: val })}
                          className={`h-7 rounded-lg border px-3 text-xs font-medium transition ${
                            active
                              ? "border-accent bg-accentdim text-accent"
                              : "border-line/80 bg-raised/50 text-txt2 hover:border-accent"
                          }`}
                        >
                          {label}
                        </button>
                      );
                    })}
                    <span className="ml-1 text-2xs text-txt3">
                      支持 OpenAI 推理模型、Claude Extended Thinking 与 Ollama 思考模式
                    </span>
                  </div>
                </Labeled>

                <Labeled label="提示词预设（自动注入角色与排障风格）">
                  <div className="flex flex-wrap gap-1.5">
                    {(
                      [
                        ["ops", "运维排障"],
                        ["security", "安全审计"],
                        ["script", "脚本编写"],
                        ["windows", "Windows / SMB"],
                        ["concise", "极简命令"],
                        ["", "自定义（无预设）"],
                      ] as const
                    ).map(([id, label]) => {
                      const active = (ai.promptPreset ?? "ops") === id;
                      return (
                        <button
                          key={id || "none"}
                          type="button"
                          onClick={() => setAi({ ...ai, promptPreset: id })}
                          className={`h-7 rounded-lg border px-2.5 text-2xs font-medium transition ${
                            active
                              ? "border-accent bg-accentdim text-accent"
                              : "border-line/80 bg-raised/50 text-txt2 hover:border-accent"
                          }`}
                        >
                          {label}
                        </button>
                      );
                    })}
                  </div>
                </Labeled>

                <Labeled label="附加系统提示（追加到预设与脱敏上下文之后）">
                  <textarea
                    className={`${inputCls} h-16 resize-none`}
                    placeholder="例如：优先用中文解释，输出可直接复制的排查命令"
                    value={ai.systemPrompt}
                    onChange={(e) => setAi({ ...ai, systemPrompt: e.target.value })}
                  />
                </Labeled>

                {/* AI 访问控制：保存时写入 settings.ai.accessPolicy */}
                <div className="border-t border-line pt-2">
                  <div className="pb-2 text-2xs font-semibold text-txt1">
                    AI 访问控制
                  </div>
                  <div className="flex flex-col gap-2.5 rounded-lg border border-line bg-input p-3">
                    <Labeled label="允许访问的机器（逗号分隔；留空=不限制，* = 通配）">
                      <input
                        className={inputCls}
                        placeholder="例如：192.168.1.10, prod-*, *"
                        value={accessPolicy.allowedHosts.join(", ")}
                        onChange={(e) =>
                          updateAccess({
                            allowedHosts: e.target.value
                              .split(",")
                              .map((s) => s.trim())
                              .filter(Boolean),
                          })
                        }
                      />
                    </Labeled>
                    <Labeled label="允许的动作（全部取消勾选 = 不限制，等同于全部允许）">
                      <div className="flex flex-wrap gap-x-4 gap-y-1.5">
                        {AI_ACTIONS.map((a) => (
                          <label
                            key={a.value}
                            className="flex cursor-pointer items-center gap-1.5 text-2xs text-txt2"
                          >
                            <input
                              type="checkbox"
                              className="accent-accent"
                              checked={accessPolicy.allowedActions.includes(a.value)}
                              onChange={(e) => {
                                const next = new Set(accessPolicy.allowedActions);
                                if (e.target.checked) next.add(a.value);
                                else next.delete(a.value);
                                updateAccess({ allowedActions: Array.from(next) });
                              }}
                            />
                            {a.label}
                          </label>
                        ))}
                      </div>
                    </Labeled>
                    <label className="flex cursor-pointer items-center gap-2 text-2xs text-txt2">
                      <input
                        type="checkbox"
                        className="accent-accent"
                        checked={accessPolicy.requireConfirmForWrite}
                        onChange={(e) =>
                          updateAccess({ requireConfirmForWrite: e.target.checked })
                        }
                      />
                      写操作需确认（写终端等动作由后端弹出确认框，不静默执行）
                    </label>

                    {/* 自动工具调用：默认开启（内置工具 + 写/危险操作交互式审批） */}
                    <div className="border-t border-line/60 pt-2">
                      <label className="flex cursor-pointer items-center gap-2 text-2xs text-txt2">
                        <input
                          type="checkbox"
                          className="accent-accent"
                          checked={autoTools.enabled}
                          onChange={(e) =>
                            setAi({
                              ...ai,
                              autoTools: { ...autoTools, enabled: e.target.checked },
                            })
                          }
                        />
                        允许 AI 自动调用内置工具（function calling，推荐开启）
                      </label>
                      <div className="mt-1 pl-5 text-2xs leading-relaxed text-txt3">
                        开启后 AI 可自动读取终端输出、连接列表与文件；执行命令等写 /
                        危险操作会在 AI 面板弹出审批卡片，经你点击「允许」后才会执行。
                      </div>
                      <div className="mt-2 flex items-center gap-2 pl-5">
                        <span className="text-2xs text-txt2">最大轮数</span>
                        <input
                          type="number"
                          min={1}
                          max={32}
                          className={`${inputCls} h-7 !w-20`}
                          value={autoTools.maxRounds}
                          onChange={(e) =>
                            setAi({
                              ...ai,
                              autoTools: {
                                ...autoTools,
                                // 钳制到后端允许的范围，避免负数/0 导致设置反序列化失败。
                                maxRounds: Math.max(
                                  1,
                                  Math.min(32, Number(e.target.value) || 8),
                                ),
                              },
                            })
                          }
                        />
                        <span className="text-2xs text-txt3">
                          （每轮最多 16 次工具调用，超出即停止）
                        </span>
                      </div>
                    </div>
                  </div>
                </div>

                <div className="flex items-center gap-2">
                  <button
                    onClick={() => void testAi()}
                    disabled={testing}
                    className="flex h-7 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-2.5 text-xs font-semibold hover:border-accent disabled:opacity-60"
                  >
                    {testing ? (
                      <Loader2 className="size-3.5 animate-spin" />
                    ) : (
                      <BrandIcon name="ai" className="size-3.5 text-accent" />
                    )}
                    测试连接
                  </button>
                  {testResult && (
                    <span
                      className={`text-xs ${
                        testResult.startsWith("连接成功")
                          ? "text-ok"
                          : "text-danger"
                      }`}
                    >
                      {testResult}
                    </span>
                  )}
                </div>
              </div>
            )}

            {shown.has("mcp") && (
              <SubHeading
                id="mcp"
                title="MCP 服务"
                icon={Cable}
                register={registerSub}
              />
            )}
            {shown.has("mcp") && (
              <div className="flex flex-col gap-3">
                {/* ── 外部 MCP 服务器（本应用作为客户端）── */}
                <div className="flex items-center gap-2 text-2xs font-semibold uppercase tracking-wider text-txt3">
                  <PlugZap className="size-3.5 text-accent" />
                  外部 MCP 服务器（本应用作为客户端）
                </div>
                <div className="flex flex-col gap-2 rounded-lg border border-line bg-input p-3">
                  <div className="flex items-center gap-2">
                    <span className="text-2xs leading-relaxed text-txt3">
                      连接后其工具可手动调用，也会进入内置 AI 的工具清单（受 scope 与风险授权约束）。
                    </span>
                    <div className="flex-1" />
                    <button
                      type="button"
                      onClick={addServer}
                      className="flex h-6 shrink-0 items-center gap-1 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 hover:border-accent hover:text-accent"
                    >
                      <Plus className="size-3" />
                      新增服务器
                    </button>
                  </div>
                  {mcpServers.length === 0 && (
                    <div className="rounded-md border border-dashed border-line px-2.5 py-2 text-2xs text-txt3">
                      尚未配置外部 MCP 服务器。
                    </div>
                  )}
                  {mcpServers.map((s) => {
                    const status = mcpStatus[s.id];
                    const connected = status != null;
                    const serverBusy = !!mcpBusy[s.id];
                    return (
                      <div
                        key={s.id}
                        className="rounded-lg border border-line/80 bg-panel/60 p-2.5"
                      >
                        <div className="flex flex-wrap items-center gap-2 pb-1.5">
                          <input
                            value={s.name}
                            onChange={(e) => updateServer(s.id, { name: e.target.value })}
                            className={`${inputCls} h-7 max-w-[220px]`}
                            placeholder="服务器名称"
                          />
                          <span
                            className={`rounded-full px-1.5 py-px text-2xs ${
                              connected ? "bg-ok/15 text-ok" : "bg-raised text-txt3"
                            }`}
                            title={status ?? undefined}
                          >
                            {connected ? "已连接" : "未连接"}
                          </span>
                          <label className="flex items-center gap-1 text-2xs text-txt2">
                            <input
                              type="checkbox"
                              className="accent-accent"
                              checked={s.enabled}
                              onChange={(e) =>
                                updateServer(s.id, { enabled: e.target.checked })
                              }
                            />
                            启用
                          </label>
                          <label className="flex items-center gap-1 text-2xs text-txt2">
                            <input
                              type="checkbox"
                              className="accent-accent"
                              checked={s.autoStart}
                              onChange={(e) =>
                                updateServer(s.id, { autoStart: e.target.checked })
                              }
                            />
                            启动时自动连接
                          </label>
                          <div className="flex-1" />
                          <button
                            type="button"
                            disabled={serverBusy || connected}
                            onClick={() => void connectServer(s)}
                            className="flex h-6 items-center gap-1 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 hover:border-accent hover:text-accent disabled:opacity-40"
                          >
                            {serverBusy ? (
                              <Loader2 className="size-3 animate-spin" />
                            ) : (
                              <PlugZap className="size-3" />
                            )}
                            连接
                          </button>
                          <button
                            type="button"
                            disabled={serverBusy || !connected}
                            onClick={() => void disconnectServer(s)}
                            className="flex h-6 items-center gap-1 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 hover:border-warn hover:text-warn disabled:opacity-40"
                          >
                            <Unplug className="size-3" />
                            断开
                          </button>
                          <button
                            type="button"
                            disabled={serverBusy}
                            onClick={() => void removeServer(s)}
                            title="删除该服务器配置"
                            className="grid size-6 place-items-center rounded-md text-txt3 hover:bg-raised hover:text-danger disabled:opacity-40"
                          >
                            <Trash2 className="size-3" />
                          </button>
                        </div>

                        <div className="grid grid-cols-2 gap-2">
                          <Labeled label="启动命令">
                            <input
                              className={`${inputCls} h-7`}
                              value={s.command}
                              onChange={(e) =>
                                updateServer(s.id, { command: e.target.value })
                              }
                              placeholder="npx / node / 可执行文件路径"
                            />
                          </Labeled>
                          <Labeled label='参数（空格分隔；含空格的参数用 "…"）'>
                            <input
                              className={`${inputCls} h-7`}
                              value={(s.args ?? []).join(" ")}
                              onChange={(e) =>
                                updateServer(s.id, { args: splitArgs(e.target.value) })
                              }
                              placeholder="-y @modelcontextprotocol/server-filesystem /tmp"
                            />
                          </Labeled>
                        </div>
                        <Labeled label="环境变量（每行 KEY=VALUE）">
                          <textarea
                            className={`${inputCls} mt-1 min-h-12 resize-y font-mono text-2xs`}
                            rows={2}
                            value={envToText(s.env)}
                            onChange={(e) =>
                              updateServer(s.id, { env: textToEnv(e.target.value) })
                            }
                            placeholder="HTTP_PROXY=http://127.0.0.1:7890"
                          />
                        </Labeled>

                        <label className="mt-1.5 flex cursor-pointer items-center gap-1.5 text-2xs text-txt2">
                          <input
                            type="checkbox"
                            className="accent-accent"
                            checked={!!s.scope}
                            onChange={(e) =>
                              updateScope(s.id, e.target.checked ? DEFAULT_MCP_SCOPE : null)
                            }
                          />
                          限制资源访问范围（主机 / 工具 / 风险上限）
                        </label>
                        {s.scope && (
                          <div className="mt-1 grid grid-cols-2 gap-2 rounded-md border border-line/60 bg-input/60 p-2">
                            <Labeled label="允许主机（逗号分隔；空=不限，支持 *）">
                              <input
                                className={`${inputCls} h-7`}
                                value={s.scope.allowedHosts.join(", ")}
                                onChange={(e) =>
                                  updateScope(s.id, {
                                    allowedHosts: splitList(e.target.value),
                                  })
                                }
                                placeholder="prod-*, 10.0.0.5"
                              />
                            </Labeled>
                            <Labeled label="允许工具（逗号分隔；空=不限，支持 read_*）">
                              <input
                                className={`${inputCls} h-7`}
                                value={s.scope.allowedTools.join(", ")}
                                onChange={(e) =>
                                  updateScope(s.id, {
                                    allowedTools: splitList(e.target.value),
                                  })
                                }
                                placeholder="read_*, list_*"
                              />
                            </Labeled>
                            <Labeled label="拒绝工具（优先于允许列表）">
                              <input
                                className={`${inputCls} h-7`}
                                value={s.scope.deniedTools.join(", ")}
                                onChange={(e) =>
                                  updateScope(s.id, {
                                    deniedTools: splitList(e.target.value),
                                  })
                                }
                                placeholder="delete_*"
                              />
                            </Labeled>
                            <Labeled label="最高风险级别">
                              <select
                                className={`${inputCls} h-7`}
                                value={s.scope.maxRisk}
                                onChange={(e) =>
                                  updateScope(s.id, { maxRisk: e.target.value })
                                }
                              >
                                <option value="ReadOnly">ReadOnly（只读）</option>
                                <option value="Write">Write（写）</option>
                                <option value="Dangerous">Dangerous（危险）</option>
                              </select>
                            </Labeled>
                          </div>
                        )}

                        {connected && (mcpTools[s.id]?.length ?? 0) > 0 && (
                          <div className="mt-1.5 flex flex-wrap gap-1">
                            {(mcpTools[s.id] ?? []).map((t) => (
                              <button
                                key={t.name}
                                type="button"
                                title={t.description}
                                onClick={() => {
                                  setCallServer(s.id);
                                  setCallTool(t.name);
                                }}
                                className="rounded border border-line/70 bg-raised/60 px-1.5 py-px font-mono text-2xs text-txt2 hover:border-accent hover:text-accent"
                              >
                                {t.name}
                              </button>
                            ))}
                          </div>
                        )}
                      </div>
                    );
                  })}

                  {/* 手动调用：连接后可立即验证工具与参数 */}
                  <div className="rounded-md border border-line/70 bg-panel/70 p-2.5">
                    <div className="pb-1 text-2xs font-semibold text-txt2">
                      手动调用工具
                    </div>
                    <div className="flex flex-wrap gap-2">
                      <select
                        className={`${inputCls} h-7 min-w-[160px] flex-1`}
                        value={callServer}
                        onChange={(e) => setCallServer(e.target.value)}
                      >
                        <option value="">选择已连接的服务器</option>
                        {mcpServers
                          .filter((s) => mcpStatus[s.id])
                          .map((s) => (
                            <option key={s.id} value={s.id}>
                              {s.name}
                            </option>
                          ))}
                      </select>
                      <input
                        className={`${inputCls} h-7 min-w-[140px] flex-1`}
                        value={callTool}
                        onChange={(e) => setCallTool(e.target.value)}
                        placeholder="工具名"
                      />
                      <button
                        type="button"
                        disabled={calling || !callServer || !callTool.trim()}
                        onClick={() => void invokeTool()}
                        className="flex h-7 items-center gap-1 rounded-md bg-accent px-2.5 text-2xs font-semibold text-onaccent disabled:opacity-40"
                      >
                        {calling ? (
                          <Loader2 className="size-3 animate-spin" />
                        ) : (
                          <Play className="size-3" />
                        )}
                        调用
                      </button>
                    </div>
                    <textarea
                      className={`${inputCls} mt-1.5 min-h-12 resize-y font-mono text-2xs`}
                      rows={2}
                      value={callArgs}
                      onChange={(e) => setCallArgs(e.target.value)}
                      placeholder='参数 JSON，例如 {"path":"/tmp"}'
                    />
                    {callResult && (
                      <pre className="mt-1.5 max-h-40 overflow-auto whitespace-pre-wrap break-all rounded bg-termbg p-2 font-mono text-2xs text-onterm">
                        {callResult}
                      </pre>
                    )}
                  </div>
                </div>

                <div className="flex items-center gap-2 text-2xs font-semibold uppercase tracking-wider text-txt3">
                  <Cable className="size-3.5 text-accent" />
                  本机服务端（JokerShell 作为 MCP Server）
                </div>
                {/* 内置 MCP HTTP 服务（推荐：直接复用当前 GUI 客户端进程，不再拉起第二个 app.exe） */}
                <div className="space-y-3 rounded-xl border border-line bg-input/90 p-3 text-2xs leading-relaxed text-txt2">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <span
                        className={`size-2 rounded-full ${
                          mcpHttpStatus?.running ? "bg-ok ring-2 ring-ok/25" : "bg-txt3/50"
                        }`}
                      />
                      <span className="text-xs font-semibold text-txt1">
                        内置 MCP HTTP 服务（复用当前客户端）
                      </span>
                      <span
                        className={`rounded-full px-2 py-0.5 text-[10px] font-semibold ${
                          mcpHttpStatus?.running
                            ? "bg-ok/15 text-ok"
                            : "bg-raised text-txt3"
                        }`}
                      >
                        {mcpHttpStatus?.running ? "运行中" : "已停止"}
                      </span>
                    </div>
                    <button
                      type="button"
                      disabled={mcpHttpBusy}
                      onClick={() => void applyMcpHttpNow({ enabled: !mcpHttpEnabled })}
                      className={`inline-flex h-7 items-center gap-1.5 rounded-lg px-3 text-xs font-semibold transition disabled:opacity-50 ${
                        mcpHttpEnabled
                          ? "border border-danger/40 bg-danger/10 text-danger hover:bg-danger/20"
                          : "bg-accent text-onaccent hover:brightness-110"
                      }`}
                    >
                      {mcpHttpBusy ? (
                        <Loader2 className="size-3.5 animate-spin" />
                      ) : mcpHttpEnabled ? (
                        <Unplug className="size-3.5" />
                      ) : (
                        <Play className="size-3.5" />
                      )}
                      {mcpHttpEnabled ? "停止服务" : "立即开启"}
                    </button>
                  </div>

                  <div className="text-txt3">
                    在当前桌面进程内直接暴露 MCP Streamable HTTP 端点（{serverInfo?.tools.length ?? 36} 个工具），
                    外部 AI 客户端直连即可共享当前已打开的会话与连接，无需另起第二个进程。所有配置修改实时生效。
                  </div>

                  {/* 监听地址与端口（默认 127.0.0.1:18923，可自定义其他 IP/端口） */}
                  <div className="flex flex-wrap items-end gap-2">
                    <label className="min-w-[160px] flex-1 space-y-1">
                      <span className="block text-[11px] text-txt3">监听地址（默认 127.0.0.1）</span>
                      <input
                        type="text"
                        value={mcpHttpHost}
                        onChange={(e) => setMcpHttpHost(e.target.value)}
                        placeholder="127.0.0.1 或 0.0.0.0"
                        className={`${inputCls} h-7 font-mono text-2xs`}
                      />
                    </label>
                    <label className="w-28 shrink-0 space-y-1">
                      <span className="block text-[11px] text-txt3">端口</span>
                      <input
                        type="number"
                        min={1024}
                        max={65535}
                        value={mcpHttpPort}
                        onChange={(e) => setMcpHttpPort(e.target.value)}
                        className={`${inputCls} h-7 font-mono text-2xs`}
                      />
                    </label>
                    <button
                      type="button"
                      disabled={mcpHttpBusy}
                      onClick={() => void applyMcpHttpNow()}
                      className="inline-flex h-7 shrink-0 items-center gap-1 rounded-lg border border-line/80 bg-raised px-2.5 text-2xs font-semibold text-txt1 transition hover:border-accent hover:text-accent disabled:opacity-50"
                    >
                      <RefreshCw className={`size-3 ${mcpHttpBusy ? "animate-spin" : ""}`} />
                      应用地址/端口
                    </button>
                  </div>

                  {mcpHttpHost.trim() !== "127.0.0.1" && mcpHttpHost.trim() !== "localhost" && (
                    <div className="rounded-lg border border-warn/40 bg-warn/10 px-2.5 py-1.5 text-2xs text-warn">
                      当前监听非回环地址（{mcpHttpHost.trim()}），将接受局域网/外部连接；强制 Bearer Token 鉴权已自动启用，请妥善保管 Token。
                    </div>
                  )}

                  {mcpHttpError && (
                    <div className="rounded-lg border border-danger/40 bg-danger/10 px-2.5 py-1.5 text-2xs text-danger">
                      {mcpHttpError}
                    </div>
                  )}

                  {/* 强制 Bearer Auth Token 管理区：首次仅显示一次 + 输入保险库主口令查看历史 Token */}
                  <div className="space-y-2 rounded-lg border border-line/80 bg-panel/80 p-2.5">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex items-center gap-1.5 font-semibold text-txt1">
                        <KeyRound className="size-3.5 text-accent" />
                        强制鉴权（Bearer Auth Token）
                      </div>
                      <div className="flex flex-wrap items-center gap-1.5">
                        {mcpHttpStatus?.hasToken && !mcpVisibleToken && (
                          <button
                            type="button"
                            onClick={() => {
                              if (!mcpHttpStatus.authRequiresVaultPassphrase) {
                                void revealMcpToken();
                              } else {
                                setMcpRevealErr("");
                                setMcpRevealOpen((v) => !v);
                              }
                            }}
                            className="inline-flex h-6 items-center gap-1 rounded-md border border-line/80 bg-raised/70 px-2 text-2xs text-txt2 transition hover:border-accent hover:text-accent"
                          >
                            <Eye className="size-3" />
                            查看历史 Token
                          </button>
                        )}
                        {mcpVisibleToken && (
                          <button
                            type="button"
                            onClick={() => {
                              setMcpVisibleToken(null);
                              setMcpTokenOnceBanner(false);
                            }}
                            className="inline-flex h-6 items-center gap-1 rounded-md border border-line/80 bg-raised/70 px-2 text-2xs text-txt2 transition hover:border-accent hover:text-accent"
                          >
                            <EyeOff className="size-3" />
                            隐藏
                          </button>
                        )}
                        {mcpHttpStatus?.hasToken && (
                          <button
                            type="button"
                            disabled={mcpHttpBusy}
                            onClick={() => void rotateMcpToken()}
                            className="inline-flex h-6 items-center gap-1 rounded-md border border-warn/40 bg-warn/10 px-2 text-2xs text-warn transition hover:border-warn disabled:opacity-50"
                          >
                            <RefreshCw className="size-3" />
                            重置 Token
                          </button>
                        )}
                      </div>
                    </div>

                    {mcpVisibleToken ? (
                      <div className="space-y-1.5">
                        {mcpTokenOnceBanner && (
                          <div className="rounded-md border border-warn/40 bg-warn/10 px-2 py-1 text-2xs text-warn">
                            Token 默认仅完整显示这一次，请立即复制保存；后续可通过输入凭证保险库主口令再次查看。
                          </div>
                        )}
                        <div className="flex items-center gap-1.5">
                          <code className="min-w-0 flex-1 overflow-x-auto rounded-md border border-accent/40 bg-termbg px-2 py-1 font-mono text-2xs text-onterm select-text">
                            {mcpVisibleToken}
                          </code>
                          <button
                            type="button"
                            onClick={() => {
                              void api
                                .clipboardWriteText(mcpVisibleToken)
                                .catch(() => navigator.clipboard.writeText(mcpVisibleToken))
                                .finally(() => onToast("info", "MCP Auth Token 已复制"));
                            }}
                            className="inline-flex h-7 shrink-0 items-center gap-1 rounded-md bg-accent px-2.5 text-2xs font-semibold text-onaccent hover:brightness-110"
                          >
                            <Copy className="size-3" />
                            复制 Token
                          </button>
                        </div>
                      </div>
                    ) : (
                      <div className="flex items-center justify-between gap-2 rounded-md border border-line/60 bg-input/70 px-2.5 py-1.5 font-mono text-2xs text-txt3">
                        <span>
                          {mcpHttpStatus?.hasToken
                            ? mcpHttpStatus.tokenMask
                            : "尚未生成（开启内置 HTTP 服务后自动生成并加密存入保险库）"}
                        </span>
                        <span className="shrink-0 font-sans text-[10px] text-ok">AES-256 加密保存</span>
                      </div>
                    )}

                    {mcpRevealOpen && mcpHttpStatus?.authRequiresVaultPassphrase && (
                      <div className="space-y-1.5 rounded-md border border-line/70 bg-input/80 p-2">
                        <div className="text-2xs text-txt2">
                          输入凭证保险库主口令以解密查看历史 Auth Token 与完整配置：
                        </div>
                        <div className="flex items-center gap-1.5">
                          <input
                            type="password"
                            autoComplete="off"
                            value={mcpRevealPass}
                            onChange={(e) => setMcpRevealPass(e.target.value)}
                            onKeyDown={(e) => {
                              if (e.key === "Enter" && !isImeComposing(e) && mcpRevealPass) void revealMcpToken();
                            }}
                            placeholder="请输入主口令…"
                            className={`${inputCls} h-7 min-w-0 flex-1`}
                          />
                          <button
                            type="button"
                            disabled={mcpRevealBusy || !mcpRevealPass}
                            onClick={() => void revealMcpToken()}
                            className="inline-flex h-7 shrink-0 items-center gap-1 rounded-md bg-accent px-2.5 text-2xs font-semibold text-onaccent disabled:opacity-50"
                          >
                            {mcpRevealBusy && <Loader2 className="size-3 animate-spin" />}
                            校验并查看
                          </button>
                        </div>
                        {mcpRevealErr && (
                          <div className="text-2xs text-danger">{mcpRevealErr}</div>
                        )}
                      </div>
                    )}
                  </div>
                </div>

                <Labeled label="外部客户端配置（实时刷新，选择接入方式与客户端后复制）">
                  <div className="flex flex-col gap-2 rounded-lg border border-line bg-input p-2.5">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap gap-1.5">
                        {MCP_CLIENTS.map((c) => (
                          <button
                            key={c.id}
                            type="button"
                            onClick={() => setConfigTarget(c.id)}
                            className={`h-6 rounded-md border px-2 text-2xs transition ${
                              configTarget === c.id
                                ? "border-accent bg-accentdim font-semibold text-accent"
                                : "border-line/80 bg-raised/60 text-txt2 hover:border-accent"
                            }`}
                          >
                            {c.name}
                          </button>
                        ))}
                      </div>
                      <div className="flex items-center rounded-lg border border-line/80 bg-panel p-0.5 text-2xs">
                        <button
                          type="button"
                          onClick={() => setMcpConfigMode("http")}
                          className={`h-5.5 rounded px-2 transition ${
                            mcpConfigMode === "http"
                              ? "bg-accentdim font-semibold text-accent"
                              : "text-txt3 hover:text-txt1"
                          }`}
                        >
                          内置 HTTP（推荐）
                        </button>
                        <button
                          type="button"
                          onClick={() => setMcpConfigMode("stdio")}
                          className={`h-5.5 rounded px-2 transition ${
                            mcpConfigMode === "stdio"
                              ? "bg-accentdim font-semibold text-accent"
                              : "text-txt3 hover:text-txt1"
                          }`}
                        >
                          独立 stdio
                        </button>
                      </div>
                    </div>
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-2xs text-txt3">授权级别</span>
                      <div className="flex items-center rounded-lg border border-line/80 bg-panel p-0.5">
                        {(
                          [
                            ["read", "只读（默认）"],
                            ["write", "允许写"],
                            ["dangerous", "允许危险"],
                          ] as const
                        ).map(([value, label]) => (
                          <button
                            key={value}
                            type="button"
                            onClick={() => {
                              setAllowLevel(value);
                              if (mcpHttpEnabled) {
                                void applyMcpHttpNow({ grantLevel: value, silent: true });
                              }
                            }}
                            className={`h-6 rounded px-2 text-2xs ${
                              allowLevel === value
                                ? "bg-accentdim font-semibold text-accent"
                                : "text-txt3 hover:text-txt1"
                            }`}
                          >
                            {label}
                          </button>
                        ))}
                      </div>
                      <label className="ml-auto flex cursor-pointer items-center gap-1.5 text-2xs text-txt2">
                        <input
                          type="checkbox"
                          className="accent-accent"
                          checked={mcpHttpAllowLocalFs}
                          onChange={(e) => {
                            const next = e.target.checked;
                            setMcpHttpAllowLocalFs(next);
                            if (mcpHttpEnabled) {
                              void applyMcpHttpNow({ allowLocalFs: next, silent: true });
                            }
                          }}
                        />
                        允许本机任意路径（local-fs）
                      </label>
                    </div>
                    <div className="text-2xs text-txt3">
                      {allowLevel === "read"
                        ? "只放行只读工具（查看连接/会话/终端/文件/设置/审计面状态）。"
                        : allowLevel === "write"
                          ? "额外放行写操作：增删改连接、连接/关闭/重连、写终端、文件写入、转发、设置更新。"
                          : "额外放行危险操作：命令执行、删除连接/文件、服务端审计面修改；请只在受控环境使用。"}
                    </div>

                    {/* 授权连接范围：支持手动输入 IP/别名、手工勾选已有连接、或按分组标签授权 */}
                    <div className="space-y-2.5 rounded-lg border border-line/70 bg-panel/70 p-3">
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div className="flex items-center gap-2">
                          <span className="text-2xs font-semibold text-txt1">
                            授权连接范围
                          </span>
                          <span
                            className={`rounded-full px-2 py-0.5 text-2xs font-medium ${
                              mcpAllowedTags.length === 0 && mcpAllowedHosts.length === 0
                                ? "bg-raised text-txt3"
                                : "bg-accentdim text-accent"
                            }`}
                          >
                            {mcpAllowedTags.length === 0 && mcpAllowedHosts.length === 0
                              ? "全部连接（不限）"
                              : `已限定 ${mcpAllowedHosts.length + mcpAllowedTags.length} 条规则`}
                          </span>
                        </div>
                        {(mcpAllowedTags.length > 0 || mcpAllowedHosts.length > 0) && (
                          <button
                            type="button"
                            onClick={() => {
                              setMcpAllowedTags([]);
                              setMcpAllowedHosts([]);
                            }}
                            className="text-2xs text-accent hover:underline"
                          >
                            清除限制（允许全部）
                          </button>
                        )}
                      </div>

                      {/* 1) 手动输入 IP / 主机 / 别名 */}
                      <div className="space-y-1.5">
                        <div className="text-2xs text-txt3">
                          方式一：手动输入 IP、网段通配符或连接别名（如{" "}
                          <code className="font-mono text-txt2">192.168.1.10</code>、
                          <code className="font-mono text-txt2">10.0.0.*</code>、
                          <code className="font-mono text-txt2">生产Web</code>）
                        </div>
                        <div className="flex items-center gap-1.5">
                          <input
                            type="text"
                            value={mcpHostInput}
                            onChange={(e) => setMcpHostInput(e.target.value)}
                            onKeyDown={(e) => {
                              if (e.key === "Enter" && !isImeComposing(e)) {
                                e.preventDefault();
                                addMcpHostsFromInput();
                              }
                            }}
                            placeholder="输入 IP / host:port / 连接别名，回车或点击添加（支持逗号分隔）"
                            className={`${inputCls} h-7 min-w-0 flex-1 font-mono text-2xs`}
                          />
                          <button
                            type="button"
                            onClick={addMcpHostsFromInput}
                            disabled={!mcpHostInput.trim()}
                            className="inline-flex h-7 shrink-0 items-center gap-1 rounded-lg border border-line/80 bg-raised px-2.5 text-2xs font-medium text-txt1 transition hover:border-accent hover:text-accent disabled:opacity-40"
                          >
                            <Plus className="size-3" />
                            添加
                          </button>
                        </div>
                        {mcpAllowedHosts.length > 0 && (
                          <div className="flex flex-wrap gap-1.5 pt-0.5">
                            {mcpAllowedHosts.map((h) => (
                              <span
                                key={h}
                                className="inline-flex items-center gap-1 rounded-md border border-accent/40 bg-accentdim px-2 py-0.5 font-mono text-2xs font-medium text-accent"
                              >
                                {h}
                                <button
                                  type="button"
                                  aria-label={`移除 ${h}`}
                                  onClick={() => toggleMcpHostValue(h)}
                                  className="rounded hover:bg-panel/60"
                                >
                                  <X className="size-3" />
                                </button>
                              </span>
                            ))}
                          </div>
                        )}
                      </div>

                      {/* 2) 手工勾选已有连接 */}
                      <div className="space-y-1.5 border-t border-line/50 pt-2">
                        <div className="flex items-center justify-between gap-2">
                          <span className="text-2xs text-txt3">
                            方式二：从已有连接中手工勾选（共 {savedProfiles.length} 个）
                          </span>
                          {savedProfiles.length > 4 && (
                            <div className="relative w-44">
                              <Search className="pointer-events-none absolute left-2 top-1/2 size-3 -translate-y-1/2 text-txt3" />
                              <input
                                type="text"
                                value={mcpProfileQuery}
                                onChange={(e) => setMcpProfileQuery(e.target.value)}
                                placeholder="筛选连接名或 IP…"
                                className="h-6 w-full rounded-md border border-line/70 bg-input pl-6 pr-2 text-2xs outline-none placeholder:text-txt3 focus:border-accent"
                              />
                            </div>
                          )}
                        </div>
                        {savedProfiles.length === 0 ? (
                          <div className="rounded-md bg-input/60 px-2.5 py-2 text-2xs text-txt3">
                            暂无已保存连接，创建连接后可在此直接勾选授权。
                          </div>
                        ) : (
                          <div className="max-h-36 space-y-1 overflow-y-auto rounded-md border border-line/60 bg-input/60 p-1.5">
                            {filteredMcpProfiles.length === 0 ? (
                              <div className="py-2 text-center text-2xs text-txt3">
                                没有匹配的连接
                              </div>
                            ) : (
                              filteredMcpProfiles.map((p) => {
                                const selected = isProfileSelectedForMcp(p);
                                const token = p.name.trim() || p.address.trim();
                                return (
                                  <button
                                    key={p.id}
                                    type="button"
                                    onClick={() => toggleMcpHostValue(token)}
                                    className={`flex w-full items-center gap-2 rounded-md px-2 py-1 text-left text-2xs transition ${
                                      selected
                                        ? "bg-accentdim text-accent ring-1 ring-inset ring-accent/30"
                                        : "text-txt2 hover:bg-raised/70 hover:text-txt1"
                                    }`}
                                  >
                                    <span
                                      className={`grid size-3.5 shrink-0 place-items-center rounded border ${
                                        selected
                                          ? "border-accent bg-accent text-onaccent"
                                          : "border-linehi bg-panel"
                                      }`}
                                    >
                                      {selected && <Check className="size-2.5" />}
                                    </span>
                                    <Server className="size-3 shrink-0 opacity-70" />
                                    <span className="min-w-0 flex-1 truncate font-medium">
                                      {p.name || p.address}
                                    </span>
                                    <span className="shrink-0 font-mono text-txt3">
                                      {p.address || p.protocol}
                                    </span>
                                    <span className="shrink-0 rounded bg-raised/90 px-1 py-0.5 font-mono text-[10px] uppercase text-txt3">
                                      {p.protocol}
                                    </span>
                                  </button>
                                );
                              })
                            )}
                          </div>
                        )}
                      </div>

                      {/* 3) 按分组/标签批量授权 */}
                      {availableTags.length > 0 && (
                        <div className="space-y-1.5 border-t border-line/50 pt-2">
                          <div className="text-2xs text-txt3">
                            方式三：按连接分组批量授权（与上方 IP/别名取并集）
                          </div>
                          <div className="flex flex-wrap gap-1.5">
                            {availableTags.map((tag) => {
                              const selected = mcpAllowedTags.includes(tag);
                              return (
                                <button
                                  key={tag}
                                  type="button"
                                  onClick={() =>
                                    setMcpAllowedTags((cur) =>
                                      cur.includes(tag)
                                        ? cur.filter((t) => t !== tag)
                                        : [...cur, tag],
                                    )
                                  }
                                  className={`h-6 rounded-md border px-2 text-2xs transition ${
                                    selected
                                      ? "border-accent bg-accentdim font-semibold text-accent"
                                      : "border-line/80 bg-raised/50 text-txt2 hover:border-accent"
                                  }`}
                                >
                                  {selected ? "✓ " : ""}
                                  {tag}
                                </button>
                              );
                            })}
                          </div>
                        </div>
                      )}
                    </div>

                    <textarea
                      readOnly
                      className={`${inputCls} h-36 resize-none font-mono text-2xs`}
                      value={configText}
                    />
                    <div className="text-2xs leading-relaxed text-txt3">
                      配置文件位置：{clientMeta.path}
                    </div>
                    <div className="flex flex-wrap items-center gap-2">
                      <button
                        type="button"
                        className="inline-flex h-7 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-2.5 text-xs hover:border-accent hover:text-accent"
                        onClick={() => {
                          void api
                            .clipboardWriteText(configText)
                            .catch(() => navigator.clipboard.writeText(configText))
                            .finally(() => onToast("info", "客户端配置已复制到剪贴板"));
                        }}
                      >
                        <Copy className="size-3.5" />
                        复制配置
                      </button>
                      <span className="text-2xs text-txt3">
                        command 为本机真实 exe 路径，args 已自动写入授权参数
                      </span>
                    </div>
                  </div>
                </Labeled>

                <Labeled label="授权参数速查（写入 args，或设环境变量 JSH_MCP_ALLOW）">
                  <div className="rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                    <div className="pb-1">
                      <code className="text-accent">--mcp-allow read</code>{" "}
                      默认：仅放行只读工具。
                    </div>
                    <div className="pb-1">
                      <code className="text-accent">--mcp-allow write</code>{" "}
                      放行写操作（连接管理 / 会话开关 / 文件写入 / 转发 / 设置更新）。
                    </div>
                    <div className="pb-1">
                      <code className="text-accent">--mcp-allow dangerous</code>{" "}
                      放行危险操作（命令执行 / 删除 / 服务端修改），隐含 write。
                    </div>
                    <div className="pb-1">
                      <code className="text-accent">--mcp-allow local-fs</code>{" "}
                      允许本机文件工具访问工作目录之外的路径（不放开写操作）。
                    </div>
                    <div className="pb-1">
                      <code className="text-accent">--mcp-allow host:&lt;IP或别名&gt;</code>{" "}
                      仅授权访问指定 IP、网段通配符（如 192.168.1.*）或连接别名，可逗号组合。
                    </div>
                    <div className="pb-1">
                      <code className="text-accent">--mcp-allow tag:&lt;分组名&gt;</code>{" "}
                      仅授权访问指定连接分组，与 host 规则取并集。
                    </div>
                    <div>
                      <code className="text-accent">--mcp-allow tool:&lt;名称&gt;</code>{" "}
                      精确放行单个工具，可与上述级别逗号组合。
                    </div>
                    <div className="mt-1.5 border-t border-line/50 pt-1.5 text-txt3">
                      当前进程授权：
                      {serverInfo?.grants.grantedRisks.join(", ") || "只读（默认）"}
                      {serverInfo?.grants.grantedTools.length
                        ? ` · 工具 ${serverInfo.grants.grantedTools.join(", ")}`
                        : ""}
                      {serverInfo?.grants.grantedScopes?.length
                        ? ` · 作用域 ${serverInfo.grants.grantedScopes.join(", ")}`
                        : ""}
                    </div>
                  </div>
                </Labeled>

                <Labeled label={`服务端工具目录（${serverInfo?.tools.length ?? 0}）`}>
                  <div className="max-h-64 overflow-y-auto rounded-lg border border-line bg-input p-2">
                    {(serverInfo?.tools ?? []).map((t) => (
                      <div
                        key={t.name}
                        className="flex items-start gap-2 rounded px-1.5 py-1 hover:bg-raised/50"
                      >
                        <span
                          className={`mt-0.5 shrink-0 rounded px-1 py-0.5 text-2xs ${riskCls(t.risk)}`}
                        >
                          {t.risk}
                        </span>
                        <div className="min-w-0">
                          <div className="font-mono text-2xs text-accent">{t.name}</div>
                          <div className="text-2xs leading-relaxed text-txt3">
                            {t.description}
                          </div>
                        </div>
                      </div>
                    ))}
                    {!serverInfo && (
                      <div className="p-2 text-2xs text-txt3">正在读取服务端信息…</div>
                    )}
                  </div>
                </Labeled>

                <Labeled label="MCP 审计（独立文件，JSON Lines）">
                  <div className="rounded-lg border border-line bg-input p-2.5">
                    <div className="flex items-center gap-2 pb-1.5">
                      <code className="min-w-0 flex-1 truncate text-2xs text-txt3">
                        {serverInfo?.auditLogPath ?? "data/logs/mcp-audit.log"}
                      </code>
                      <button
                        onClick={() => void refreshAudit()}
                        className="flex h-6 shrink-0 items-center gap-1 rounded border border-line bg-raised px-1.5 text-2xs hover:border-accent"
                      >
                        <BrandIcon name="refresh" className="size-3" />
                        刷新
                      </button>
                    </div>
                    <pre className="max-h-40 overflow-auto whitespace-pre-wrap rounded bg-termbg p-2 font-mono text-2xs leading-relaxed text-onterm">
                      {auditLines.length
                        ? auditLines.join("\n")
                        : "（暂无记录：MCP 服务端被调用后会写入工具名/决策/摘要/时间/会话）"}
                    </pre>
                  </div>
                </Labeled>

                <div className="text-2xs text-txt3">
                  提示：MCP 服务端与 GUI 共用 SQLite / 凭证后端和完整 AppRuntime；
                  写 / 危险工具在没有 GUI 时由启动授权代替人工确认，每次调用都记入审计。
                </div>
              </div>
            )}

            {shown.has("terminal") && (
              <SubHeading
                id="terminal"
                title="终端"
                icon={TerminalIcon}
                register={registerSub}
              />
            )}
            {shown.has("terminal") && (
              <div className="flex flex-col gap-4">
                <div className="flex items-center gap-1.5 text-2xs font-semibold uppercase tracking-wider text-txt3">
                  <BrandIcon name="terminal" className="size-3.5 text-accent" />
                  字体与排版
                </div>
                <Labeled label={`终端字号（${terminal.fontSize}px，Ctrl+滚轮 可临时缩放）`}>
                  <input
                    type="range"
                    min={9}
                    max={24}
                    value={terminal.fontSize}
                    onChange={(e) =>
                      setTerminal({
                        ...terminal,
                        fontSize: Number(e.target.value),
                      })
                    }
                    className="w-64 accent-accent"
                  />
                </Labeled>
                <Labeled label="字体栈（留空 = 默认等宽栈；中文自动走 CJK fallback）">
                  <div className="flex items-center gap-2">
                    <input
                      className={`${inputCls} h-8 min-w-0 flex-1 font-mono`}
                      placeholder={DEFAULT_TERM_FONT}
                      value={terminal.fontFamily ?? ""}
                      onChange={(e) =>
                        setTerminal({ ...terminal, fontFamily: e.target.value })
                      }
                    />
                    <button
                      type="button"
                      onClick={() => setTerminal({ ...terminal, fontFamily: "" })}
                      className="h-8 shrink-0 rounded-lg border border-line/80 bg-raised/60 px-2.5 text-2xs font-semibold text-txt2 hover:border-accent hover:text-accent"
                    >
                      恢复默认
                    </button>
                  </div>
                  <div className="pt-1 text-2xs text-txt3">
                    默认：{DEFAULT_TERM_FONT}
                  </div>
                </Labeled>
                <Labeled label={`行高（${(terminal.lineHeight ?? 1.25).toFixed(2)}）`}>
                  <input
                    type="range"
                    min={1}
                    max={2}
                    step={0.05}
                    value={terminal.lineHeight ?? 1.25}
                    onChange={(e) =>
                      setTerminal({
                        ...terminal,
                        lineHeight: Number(e.target.value),
                      })
                    }
                    className="w-64 accent-accent"
                  />
                </Labeled>
                <Labeled label="光标样式">
                  <div className="flex w-fit items-center rounded-lg border border-line/80 bg-input p-0.5">
                    {(
                      [
                        ["block", "方块"],
                        ["bar", "竖线"],
                        ["underline", "下划线"],
                      ] as const
                    ).map(([value, label]) => (
                      <button
                        key={value}
                        type="button"
                        onClick={() =>
                          setTerminal({ ...terminal, cursorStyle: value })
                        }
                        className={`h-6 rounded px-2.5 text-2xs ${
                          (terminal.cursorStyle ?? "block") === value
                            ? "bg-accentdim font-semibold text-accent"
                            : "text-txt3 hover:text-txt1"
                        }`}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </Labeled>
                <Labeled label="回滚行数">
                  <input
                    type="number"
                    min={100}
                    max={100000}
                    className={`${inputCls} !w-40`}
                    value={terminal.scrollback}
                    onChange={(e) =>
                      setTerminal({
                        ...terminal,
                        scrollback: Number(e.target.value) || 5000,
                      })
                    }
                  />
                </Labeled>
                <label className="flex cursor-pointer items-start gap-2.5 rounded-lg border border-line/60 bg-input/50 px-3 py-2">
                  <input
                    type="checkbox"
                    className="mt-0.5"
                    checked={terminal.confirmMultilinePaste ?? true}
                    onChange={(e) =>
                      setTerminal({
                        ...terminal,
                        confirmMultilinePaste: e.target.checked,
                      })
                    }
                  />
                  <span className="min-w-0">
                    <span className="block text-xs font-medium text-txt1">
                      粘贴多行内容前确认
                    </span>
                    <span className="block text-2xs text-txt3">
                      粘贴包含换行的命令时弹出预览确认，防止误执行；关闭后静默直接粘贴。
                    </span>
                  </span>
                </label>
                <div className="flex items-center gap-1.5 border-t border-line/60 pt-3 text-2xs font-semibold uppercase tracking-wider text-txt3">
                  <Palette className="size-3.5 text-accent" />
                  配色方案
                </div>
                <Labeled label={`配色方案（共 ${TERM_THEMES.length} 套内置，支持跟随界面明暗联动）`}>
                  <div className="flex flex-col gap-2">
                    <button
                      type="button"
                      onClick={() => setTerminal({ ...terminal, theme: AUTO_TERM_THEME_ID })}
                      className={`flex items-center justify-between gap-2 rounded-lg border px-3 py-2 text-left transition ${
                        terminal.theme === AUTO_TERM_THEME_ID
                          ? "border-accent bg-accentdim/50"
                          : "border-line bg-input hover:border-linehi"
                      }`}
                    >
                      <div className="min-w-0">
                        <div className="flex items-center gap-1.5 text-xs font-semibold text-txt1">
                          <span>跟随界面主题（护眼明暗联动）</span>
                          {terminal.theme === AUTO_TERM_THEME_ID && (
                            <span className="rounded-full bg-accent px-1.5 py-px text-[10px] font-bold text-onaccent">
                              已启用
                            </span>
                          )}
                        </div>
                        <div className="text-2xs text-txt3">
                          深色界面自动使用「护眼青灰」，浅色界面自动切换「暖纸米白」
                        </div>
                      </div>
                      <div className="flex shrink-0 items-center">
                        <span className="rounded-md border border-linehi/60 bg-raised/75 px-2 py-0.5 text-[10px] font-medium text-txt3">
                          {terminal.theme === AUTO_TERM_THEME_ID ? "明暗自动" : "点击启用"}
                        </span>
                      </div>
                    </button>
                    <div className="flex items-center gap-2">
                      <div className="relative min-w-0 flex-1">
                        <BrandIcon name="search" className="pointer-events-none absolute left-2.5 top-1/2 size-3.5 -translate-y-1/2 text-txt3" />
                        <input
                          className={`${inputCls} h-8 pl-8`}
                          placeholder="搜索主题名称…"
                          value={themeQuery}
                          onChange={(e) => setThemeQuery(e.target.value)}
                        />
                      </div>
                      <div className="flex shrink-0 items-center rounded-lg border border-line/80 bg-input p-0.5">
                        {([
                          ["all", "全部"],
                          ["dark", "深色"],
                          ["light", "浅色"],
                        ] as const).map(([mode, label]) => (
                          <button
                            key={mode}
                            onClick={() => setThemeMode(mode)}
                            className={`h-6 rounded px-2 text-2xs ${
                              themeMode === mode
                                ? "bg-accentdim font-semibold text-accent"
                                : "text-txt3 hover:text-txt1"
                            }`}
                          >
                            {label}
                          </button>
                        ))}
                      </div>
                    </div>
                    <div className="text-2xs text-txt3">
                      显示 {filteredThemes.length} / {TERM_THEMES.length} 套 · 深色 {darkThemes.length} · 浅色 {lightThemes.length}
                    </div>
                    {filteredThemes.length === 0 && (
                      <div className="grid h-20 place-items-center rounded-lg border border-line bg-input text-xs text-txt3">
                        没有匹配的主题
                      </div>
                    )}
                    {(["dark", "light"] as const).map((mode) => {
                      const group = mode === "dark" ? darkThemes : lightThemes;
                      if (group.length === 0) return null;
                      return (
                        <div key={mode}>
                          <div className="flex items-center gap-1.5 pb-1 text-2xs font-semibold text-txt3">
                            {mode === "dark" ? (
                              <Moon className="size-3" />
                            ) : (
                              <Sun className="size-3" />
                            )}
                            {mode === "dark" ? "深色主题" : "浅色主题"}
                            <span className="font-mono">{group.length}</span>
                          </div>
                          <div className="grid grid-cols-2 gap-2">
                            {group.map((t) => {
                              const active = (terminal.theme || "joker-dark") === t.id;
                              const c = getTermTheme(t.id).colors;
                              return (
                                <button
                                  key={t.id}
                                  onClick={() => setTerminal({ ...terminal, theme: t.id })}
                                  className={`flex items-center gap-2.5 rounded-lg border p-2 text-left transition ${
                                    active
                                      ? "border-accent bg-accentdim"
                                      : "border-line hover:border-linehi"
                                  }`}
                                >
                                  {/* 色卡预览：提示符 + ANSI 8 色条 */}
                                  <span
                                    className="flex h-12 w-[88px] shrink-0 flex-col justify-between rounded-md border border-line px-1.5 py-1 font-mono text-2xs"
                                    style={{ background: c.bg, color: c.fg }}
                                  >
                                    <span className="truncate">
                                      <span style={{ color: c.green }}>user@host</span>
                                      <span style={{ color: c.blue }}>:~</span>
                                      <span style={{ color: c.fg }}>$ </span>
                                      <span style={{ color: c.cursor }}>▌</span>
                                    </span>
                                    <span className="flex gap-[3px]">
                                      {[
                                        c.black,
                                        c.red,
                                        c.green,
                                        c.yellow,
                                        c.blue,
                                        c.magenta,
                                        c.cyan,
                                        c.white,
                                      ].map((col, i) => (
                                        <span
                                          key={i}
                                          className="h-2 flex-1 rounded-[2px] border border-black/10"
                                          style={{ background: col }}
                                        />
                                      ))}
                                    </span>
                                  </span>
                                  <span className="min-w-0 flex-1">
                                    <span className="flex items-center gap-1.5 pb-1">
                                      <span
                                        className={`truncate text-xs font-semibold ${
                                          active ? "text-accent" : "text-txt1"
                                        }`}
                                      >
                                        {t.name}
                                      </span>
                                      {!t.dark && (
                                        <span className="rounded bg-warn/15 px-1 text-2xs text-warn">
                                          亮色
                                        </span>
                                      )}
                                    </span>
                                    <span className="block truncate text-2xs text-txt3">
                                      {t.dark ? "深色" : "浅色"} · {t.id}
                                    </span>
                                  </span>
                                  {active && (
                                    <Check className="size-4 shrink-0 text-accent" />
                                  )}
                                </button>
                              );
                            })}
                          </div>
                        </div>
                      );
                    })}
                  </div>
                </Labeled>
                <div className="text-2xs text-txt3">
                  快捷键：Ctrl+F 搜索 · Ctrl+= / Ctrl+- / Ctrl+0 缩放 ·
                  Ctrl+Shift+C / Ctrl+Insert 复制 · Ctrl+Shift+V / Ctrl+V / Shift+Insert 粘贴
                </div>
              </div>
            )}

            {shown.has("appearance") && (
              <SubHeading
                id="appearance"
                title="外观与主题"
                icon={Palette}
                register={registerSub}
              />
            )}
            {shown.has("appearance") && (
              <div className="flex flex-col gap-4">
                {/* 1) 一键推荐主题套装 + 恢复默认 */}
                <div className="rounded-xl border border-line/70 bg-input/60 p-3">
                  <div className="mb-2 flex items-center justify-between gap-2">
                    <div>
                      <div className="text-xs font-semibold text-txt1">快捷主题套装</div>
                      <div className="text-2xs text-txt3">
                        一键搭配背景、强调色与护眼终端配色，点击即刻预览，保存后同步全部窗口
                      </div>
                    </div>
                    <button
                      type="button"
                      onClick={() => {
                        setBackground("joker");
                        applyBackground("joker");
                        setAccent("joker");
                        applyAccent("joker");
                        setTerminal((cur) => ({ ...cur, theme: "joker-dark" }));
                        setUiScale(100);
                        void applyUiScale(100);
                        setUiFontSize(13);
                        applyUiFontSize(13);
                        setUiDensity("comfortable");
                        applyUiDensity("comfortable");
                      }}
                      className="h-6 shrink-0 rounded-md border border-line/80 bg-raised/70 px-2 text-2xs text-txt2 transition hover:border-accent hover:text-accent"
                    >
                      恢复默认
                    </button>
                  </div>
                  <div className="grid grid-cols-2 gap-2 sm:grid-cols-3">
                    {[
                      { name: "Joker 经典", bg: "joker", ac: "joker", term: "joker-dark", tag: "深色" },
                      { name: "东京夜幕", bg: "tokyo", ac: "indigo", term: "tokyo-night", tag: "深色" },
                      { name: "北欧极光", bg: "nord", ac: "cyan", term: "twilight-blue", tag: "深色" },
                      { name: "纯黑曜石", bg: "obsidian", ac: "emerald", term: "soft-slate", tag: "OLED" },
                      { name: "极简纸白", bg: "lightpaper", ac: "blue-light", term: "soft-daylight", tag: "浅色" },
                      { name: "暖米日光", bg: "lightwarm", ac: "orange-light", term: "warm-paper", tag: "浅色" },
                    ].map((combo) => {
                      const bgPreset = getBackground(combo.bg);
                      const acPreset = getAccent(combo.ac);
                      const active =
                        (background || "joker") === combo.bg &&
                        (accent || "joker") === combo.ac;
                      return (
                        <button
                          key={combo.name}
                          type="button"
                          onClick={() => {
                            setBackground(combo.bg);
                            applyBackground(combo.bg);
                            setAccent(combo.ac);
                            applyAccent(combo.ac);
                            setTerminal((cur) => ({ ...cur, theme: combo.term }));
                          }}
                          className={`flex items-center gap-2 rounded-lg border px-2.5 py-2 text-left transition ${
                            active
                              ? "border-accent bg-accentdim shadow-xs"
                              : "border-line/70 bg-panel/60 hover:border-linehi"
                          }`}
                        >
                          <span
                            className="relative grid size-7 shrink-0 place-items-center overflow-hidden rounded-md border"
                            style={{
                              background: bgPreset.bg,
                              borderColor: bgPreset.linehi,
                            }}
                          >
                            <span
                              className="size-3 rounded-full"
                              style={{ background: acPreset.accent }}
                            />
                          </span>
                          <span className="min-w-0 flex-1">
                            <span className="block truncate text-xs font-semibold text-txt1">
                              {combo.name}
                            </span>
                            <span className="block text-2xs text-txt3">{combo.tag}</span>
                          </span>
                          {active && <Check className="size-3.5 shrink-0 text-accent" />}
                        </button>
                      );
                    })}
                  </div>
                </div>

                {/* 2) 背景配色（16 种，支持深/浅色筛选） */}
                <div className="rounded-xl border border-line/70 bg-input/60 p-3">
                  <div className="mb-2.5 flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <Moon className="size-3.5 text-accent" />
                      <span className="text-xs font-semibold text-txt1">
                        背景配色（{BACKGROUND_PRESETS.length} 种）
                      </span>
                    </div>
                    <div className="inline-flex rounded-lg border border-line/70 bg-panel p-0.5 text-2xs">
                      {(
                        [
                          ["all", "全部"],
                          ["dark", "深色"],
                          ["light", "浅色"],
                        ] as const
                      ).map(([k, label]) => (
                        <button
                          key={k}
                          type="button"
                          onClick={() => setBgFilter(k)}
                          className={`h-5.5 rounded-md px-2 transition ${
                            bgFilter === k
                              ? "bg-accentdim font-semibold text-accent"
                              : "text-txt3 hover:text-txt1"
                          }`}
                        >
                          {label}
                        </button>
                      ))}
                    </div>
                  </div>
                  <div className="grid grid-cols-2 gap-2 sm:grid-cols-3">
                    {BACKGROUND_PRESETS.filter((p) =>
                      bgFilter === "all"
                        ? true
                        : (p.surface ?? "dark") === bgFilter,
                    ).map((p) => {
                      const active = (background || "joker") === p.id;
                      const dotColor = getAccent(p.accent ?? "joker").accent;
                      return (
                        <button
                          key={p.id}
                          type="button"
                          onClick={() => {
                            setBackground(p.id);
                            applyBackground(p.id);
                            const nextLight = isLightBackground(p.id);
                            if (nextLight !== isLightBackground(background)) {
                              const nextAccent = accentForBackground(p.id);
                              setAccent(nextAccent);
                              applyAccent(nextAccent);
                            }
                            // 若当前不是自动联动模式，切深/浅背景时同步推荐对应的护眼终端配色，避免浅色界面仍留黑框
                            setTerminal((cur) => {
                              if (cur.theme === AUTO_TERM_THEME_ID) return cur;
                              const nextTerm = nextLight
                                ? p.id === "lightwarm"
                                  ? "warm-paper"
                                  : p.id.includes("sage") || p.id.includes("mint") || p.id.includes("cyan")
                                    ? "sage-light"
                                    : "soft-daylight"
                                : p.id.includes("forest") || p.id.includes("green")
                                  ? "forest-night"
                                  : p.id.includes("amber") || p.id.includes("espresso")
                                    ? "warm-espresso"
                                    : p.id === "nord" || p.id === "midnight"
                                      ? "twilight-blue"
                                      : p.id === "tokyo"
                                        ? "tokyo-night"
                                        : "soft-slate";
                              return { ...cur, theme: nextTerm };
                            });
                          }}
                          className={`flex flex-col gap-1.5 rounded-lg border p-2 text-left transition ${
                            active
                              ? "border-accent bg-accentdim ring-1 ring-inset ring-accent/30"
                              : "border-line/70 bg-panel/50 hover:border-linehi"
                          }`}
                        >
                          {/* 迷你窗口缩略预览 */}
                          <span
                            className="flex h-9 w-full flex-col overflow-hidden rounded-md border"
                            style={{ borderColor: p.line, background: p.bg }}
                          >
                            <span
                              className="flex h-3 items-center gap-1 border-b px-1.5"
                              style={{ background: p.panel, borderColor: p.line }}
                            >
                              <span className="size-1 rounded-full" style={{ background: dotColor }} />
                              <span className="size-1 rounded-full" style={{ background: p.linehi }} />
                              <span className="size-1 rounded-full" style={{ background: p.linehi }} />
                            </span>
                            <span className="flex flex-1">
                              <span
                                className="w-1/4 border-r"
                                style={{ background: p.panel, borderColor: p.line }}
                              />
                              <span className="flex flex-1 items-center justify-between px-1.5">
                                <span
                                  className="h-1.5 w-8 rounded-full"
                                  style={{ background: p.raised }}
                                />
                                <span
                                  className="text-[10px] font-bold leading-none"
                                  style={{ color: p.txt1 }}
                                >
                                  Aa
                                </span>
                              </span>
                            </span>
                          </span>
                          <span className="flex w-full items-center gap-1">
                            <span className="min-w-0 flex-1 truncate text-xs font-medium text-txt1">
                              {p.name.replace("（浅色）", "")}
                            </span>
                            <span className="shrink-0 text-[10px] text-txt3">
                              {p.surface === "light" ? "浅" : "深"}
                            </span>
                            {active && <Check className="size-3.5 shrink-0 text-accent" />}
                          </span>
                        </button>
                      );
                    })}
                  </div>
                </div>

                {/* 3) 界面强调色（每明暗系 10 种） */}
                <div className="rounded-xl border border-line/70 bg-input/60 p-3">
                  <div className="mb-2 flex items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <Sparkles className="size-3.5 text-accent" />
                      <span className="text-xs font-semibold text-txt1">
                        界面强调色（{isLightBackground(background) ? "浅色系" : "深色系"} · 10 种）
                      </span>
                    </div>
                    <span className="font-mono text-2xs text-txt3">
                      {getAccent(accent).accent}
                    </span>
                  </div>
                  <div className="grid grid-cols-2 gap-2 sm:grid-cols-5">
                    {ACCENT_PRESETS.filter(
                      (a) =>
                        (a.surface ?? "dark") ===
                        (isLightBackground(background) ? "light" : "dark"),
                    ).map((p) => {
                      const active = (accent || "joker") === p.id;
                      return (
                        <button
                          key={p.id}
                          type="button"
                          onClick={() => {
                            setAccent(p.id);
                            applyAccent(p.id);
                          }}
                          className={`flex items-center gap-2 rounded-lg border px-2 py-1.5 text-left transition ${
                            active
                              ? "border-accent bg-accentdim ring-1 ring-inset ring-accent/30"
                              : "border-line/70 bg-panel/50 hover:border-linehi"
                          }`}
                        >
                          <span
                            className="grid size-5 shrink-0 place-items-center rounded-md text-[10px] font-bold shadow-xs"
                            style={{ background: p.accent, color: p.onAccent }}
                          >
                            {active ? <Check className="size-3" /> : "J"}
                          </span>
                          <span className="min-w-0 flex-1 truncate text-2xs font-medium text-txt1">
                            {p.name}
                          </span>
                        </button>
                      );
                    })}
                  </div>
                </div>

                {/* 4) 显示缩放、字号与密度（紧凑三项卡片） */}
                <div className="rounded-xl border border-line/70 bg-input/60 p-3 space-y-3">
                  <div className="text-xs font-semibold text-txt1">显示与排版</div>
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div>
                      <div className="text-xs text-txt1">界面缩放</div>
                      <div className="text-2xs text-txt3">整体缩放控件与文字，不影响终端字号</div>
                    </div>
                    <div className="flex flex-wrap items-center gap-1">
                      {[85, 90, 100, 110, 125, 150].map((v) => (
                        <button
                          key={v}
                          type="button"
                          onClick={() => {
                            setUiScale(v);
                            void applyUiScale(v);
                          }}
                          className={`h-6.5 rounded-md border px-2 font-mono text-2xs font-medium transition ${
                            clampUiScale(uiScale) === v
                              ? "border-accent bg-accentdim text-accent"
                              : "border-line/70 bg-panel/60 text-txt2 hover:border-accent hover:text-accent"
                          }`}
                        >
                          {v}%
                        </button>
                      ))}
                    </div>
                  </div>
                  <div className="flex flex-wrap items-center justify-between gap-2 border-t border-line/45 pt-2.5">
                    <div>
                      <div className="text-xs text-txt1">界面字号</div>
                      <div className="text-2xs text-txt3">独立调节菜单、列表与弹框文字大小</div>
                    </div>
                    <div className="flex flex-wrap items-center gap-1">
                      {[11, 12, 13, 14, 15, 16].map((v) => (
                        <button
                          key={v}
                          type="button"
                          onClick={() => {
                            setUiFontSize(v);
                            applyUiFontSize(v);
                          }}
                          className={`h-6.5 rounded-md border px-2 font-mono text-2xs font-medium transition ${
                            clampUiFontSize(uiFontSize) === v
                              ? "border-accent bg-accentdim text-accent"
                              : "border-line/70 bg-panel/60 text-txt2 hover:border-accent hover:text-accent"
                          }`}
                        >
                          {v}px
                        </button>
                      ))}
                    </div>
                  </div>
                  <div className="flex flex-wrap items-center justify-between gap-2 border-t border-line/45 pt-2.5">
                    <div>
                      <div className="text-xs text-txt1">界面密度</div>
                      <div className="text-2xs text-txt3">调节标签栏、文件行与卡片的紧凑程度</div>
                    </div>
                    <div className="inline-flex rounded-lg border border-line/70 bg-panel p-0.5">
                      {(["comfortable", "compact"] as const).map((v) => (
                        <button
                          key={v}
                          type="button"
                          onClick={() => {
                            setUiDensity(v);
                            applyUiDensity(v);
                          }}
                          className={`h-6 rounded-md px-3 text-2xs font-medium transition ${
                            uiDensity === v
                              ? "bg-accentdim text-accent"
                              : "text-txt2 hover:text-txt1"
                          }`}
                        >
                          {uiDensityLabel(v)}
                        </button>
                      ))}
                    </div>
                  </div>
                </div>

                {/* 5) 实时窗口预览 */}
                <div className="rounded-xl border border-line/70 bg-panel/80 p-3">
                  <div className="mb-2 flex items-center justify-between">
                    <span className="text-2xs font-semibold text-txt2">实时效果预览</span>
                    <span className="font-mono text-2xs text-txt3">
                      {getBackground(background).name} · {getAccent(accent).name}
                    </span>
                  </div>
                  <div
                    className="overflow-hidden rounded-lg border"
                    style={{ borderColor: previewBg.linehi, background: previewBg.bg }}
                  >
                    <div
                      className="flex items-center justify-between border-b px-3 py-1.5"
                      style={{ background: previewBg.panel, borderColor: previewBg.line }}
                    >
                      <div className="flex items-center gap-1.5">
                        <span className="size-2 rounded-full bg-danger/80" />
                        <span className="size-2 rounded-full bg-warn/80" />
                        <span className="size-2 rounded-full bg-ok/80" />
                        <span
                          className="ml-1.5 text-2xs font-semibold"
                          style={{ color: previewBg.txt1 }}
                        >
                          JokerShell — 生产集群 SSH
                        </span>
                      </div>
                      <span className="rounded-md bg-accentdim px-1.5 py-0.5 font-mono text-[10px] font-semibold text-accent">
                        已连接
                      </span>
                    </div>
                    <div className="flex flex-wrap items-center gap-2 px-3 py-2.5">
                      <span className="inline-flex h-7 items-center gap-1.5 rounded-lg bg-accent px-2.5 text-xs font-semibold text-onaccent">
                        <Palette className="size-3.5" />
                        主要操作
                      </span>
                      <span className="rounded-lg bg-accentdim px-2 py-1 text-xs font-semibold text-accent">
                        选中标签
                      </span>
                      <span
                        className="rounded-lg border px-2 py-1 text-xs"
                        style={{
                          background: previewBg.raised,
                          borderColor: previewBg.line,
                          color: previewBg.txt1,
                        }}
                      >
                        次要按钮
                      </span>
                      <span className="ml-auto text-2xs" style={{ color: previewBg.txt3 }}>
                        正文 / 弱提示文字
                      </span>
                    </div>
                  </div>
                </div>
              </div>
            )}

            {shown.has("graphics") && (
              <SubHeading
                id="graphics"
                title="图形"
                icon={Maximize2}
                register={registerSub}
              />
            )}
            {shown.has("graphics") && (
              <div className="flex flex-col gap-4">
                <div className="rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                  <div className="mb-1.5 flex items-center gap-2 font-semibold text-txt1">
                    <Maximize2 className="size-4 text-accent" />
                    远程桌面分辨率
                  </div>
                  RDP/VNC 画面尺寸，默认 1600×900。修改在下次连接或重连时生效；
                  「跟随窗口」通过 DisplayControl 动态调整，服务器（如 Win7）不支持时
                  保持连接时的尺寸并等比缩放显示。
                  <div className="mt-2 flex flex-wrap items-center gap-1.5">
                    {(
                      [
                        ["1280x720", "1280×720"],
                        ["1600x900", "1600×900"],
                        ["1920x1080", "1920×1080"],
                        ["window", "跟随窗口"],
                      ] as const
                    ).map(([value, label]) => (
                      <button
                        key={value}
                        type="button"
                        onClick={() =>
                          setGraphics({ ...graphics, resolution: value })
                        }
                        className={`h-7 rounded-lg border px-2.5 text-2xs font-semibold transition ${
                          graphics.resolution === value
                            ? "border-accent bg-accentdim text-accent"
                            : "border-line/80 bg-raised/60 text-txt2 hover:border-accent hover:text-accent"
                        }`}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>
                <div className="rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                  <div className="mb-1.5 flex items-center gap-2 font-semibold text-txt1">
                    <Maximize2 className="size-4 text-accent" />
                    帧率上限
                  </div>
                  前端合批上屏的帧率上限（RDP 出帧由服务端控制，VNC 按此节流）。
                  低配机器或大分辨率下 30 fps 更稳，高刷屏可选 60 fps。
                  <div className="mt-2 flex flex-wrap items-center gap-1.5">
                    {([30, 60] as const).map((v) => (
                      <button
                        key={v}
                        type="button"
                        onClick={() => setGraphics({ ...graphics, fps: v })}
                        className={`h-7 rounded-lg border px-2.5 text-2xs font-semibold transition ${
                          graphics.fps === v
                            ? "border-accent bg-accentdim text-accent"
                            : "border-line/80 bg-raised/60 text-txt2 hover:border-accent hover:text-accent"
                        }`}
                      >
                        {v} fps
                      </button>
                    ))}
                  </div>
                </div>
                <div className="rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                  <div className="mb-1.5 flex items-center gap-2 font-semibold text-txt1">
                    <Play className="size-4 text-accent" />
                    视频解码
                  </div>
                  H.264 解码偏好。自动：有 GPU 硬解就用，失败自动回落 CPU；
                  优先 GPU：同样回落，但探测不到硬件时会记录原因；
                  仅 CPU：强制软件解码（兼容 / 省电 / 排障）。
                  没有可用解码组件时不会宣告 AVC，服务器继续用 RemoteFX / 位图。
                  <div className="mt-2 flex flex-wrap items-center gap-1.5">
                    {(
                      [
                        ["auto", "自动"],
                        ["gpu", "优先 GPU"],
                        ["cpu", "仅 CPU"],
                      ] as const
                    ).map(([value, label]) => (
                      <button
                        key={value}
                        type="button"
                        onClick={() => setGraphics({ ...graphics, decode: value })}
                        className={`h-7 rounded-lg border px-2.5 text-2xs font-semibold transition ${
                          (graphics.decode ?? "auto") === value
                            ? "border-accent bg-accentdim text-accent"
                            : "border-line/80 bg-raised/60 text-txt2 hover:border-accent hover:text-accent"
                        }`}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>
                <div className="rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                  <div className="mb-1.5 flex items-center gap-2 font-semibold text-txt1">
                    <HardDrive className="size-4 text-accent" />
                    RDP 共享目录（驱动器重定向）
                  </div>
                  把本机一个专用目录映射为 RDP 会话内的
                  <code className="mx-1 rounded bg-raised px-1">\\tsclient\J</code>
                  （Windows 通常同时分配一个盘符）。默认关闭、默认只读；映射只属于当前
                  RDP 会话，断开即撤销，其它用户的会话看不到，但同一远端会话内的任何
                  进程都能访问。
                  <label className="mt-2 flex items-center gap-2 text-txt1">
                    <input
                      type="checkbox"
                      checked={rdpShare.enabled}
                      onChange={(e) => {
                        if (e.target.checked) {
                          // 首次启用必须先确认风险，不直接落值。
                          setShareConfirm("enable");
                        } else {
                          updateShare({ enabled: false });
                          setShareConfirm(null);
                        }
                      }}
                    />
                    启用共享目录
                  </label>

                  {shareConfirm === "enable" && (
                    <div className="mt-2 rounded-md border border-red-500/40 bg-red-500/10 p-2 text-red-300">
                      <div className="font-semibold">安全风险确认</div>
                      远端会话中的<b>任何进程</b>（包括恶意软件、被接管的会话、管理员）
                      都能读取该目录；读写模式下还能修改或删除目录内容。请只选择专用目录，
                      不要放入凭据或敏感文件。
                      <div className="mt-2 flex gap-2">
                        <button
                          type="button"
                          onClick={() => {
                            updateShare({ enabled: true });
                            setShareConfirm(null);
                          }}
                          className="h-6 rounded border border-red-400/60 bg-red-500/20 px-2 font-semibold text-red-200"
                        >
                          确认启用
                        </button>
                        <button
                          type="button"
                          onClick={() => setShareConfirm(null)}
                          className="h-6 rounded border border-line px-2 text-txt2"
                        >
                          取消
                        </button>
                      </div>
                    </div>
                  )}

                  {rdpShare.enabled && (
                    <div className="mt-2 flex flex-col gap-2">
                      <label className="flex flex-col gap-1">
                        <span className="text-txt3">
                          共享目录（留空 = 应用数据目录下的 rdp-share；相对路径按程序目录解析）
                        </span>
                        <input
                          value={rdpShare.directory}
                          onChange={(e) => updateShare({ directory: e.target.value })}
                          placeholder="例如 D:\\rdp-share"
                          spellCheck={false}
                          className="h-7 rounded-md border border-line bg-raised px-2 font-mono text-2xs text-txt1 outline-none focus:border-accent"
                        />
                      </label>
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="text-txt3">访问模式：</span>
                        {(
                          [
                            [true, "只读（推荐）"],
                            [false, "读写"],
                          ] as const
                        ).map(([readOnly, label]) => (
                          <button
                            key={label}
                            type="button"
                            onClick={() => {
                              if (readOnly) {
                                updateShare({ readOnly: true });
                                setShareConfirm(null);
                              } else if (rdpShare.readOnly) {
                                // 切到读写必须再次确认。
                                setShareConfirm("write");
                              }
                            }}
                            className={`h-7 rounded-lg border px-2.5 text-2xs font-semibold transition ${
                              rdpShare.readOnly === readOnly
                                ? "border-accent bg-accentdim text-accent"
                                : "border-line/80 bg-raised/60 text-txt2 hover:border-accent hover:text-accent"
                            }`}
                          >
                            {label}
                          </button>
                        ))}
                      </div>
                      {shareConfirm === "write" && (
                        <div className="rounded-md border border-red-500/40 bg-red-500/10 p-2 text-red-300">
                          <div className="font-semibold">确认切换为读写？</div>
                          远端将能创建、修改和删除该目录中的文件。确认后请在保存设置时一并保存。
                          <div className="mt-2 flex gap-2">
                            <button
                              type="button"
                              onClick={() => {
                                updateShare({ readOnly: false });
                                setShareConfirm(null);
                              }}
                              className="h-6 rounded border border-red-400/60 bg-red-500/20 px-2 font-semibold text-red-200"
                            >
                              确认读写
                            </button>
                            <button
                              type="button"
                              onClick={() => setShareConfirm(null)}
                              className="h-6 rounded border border-line px-2 text-txt2"
                            >
                              取消
                            </button>
                          </div>
                        </div>
                      )}
                      {rdpShare.readOnly ? (
                        <div className="rounded-md border border-amber-500/30 bg-amber-500/10 p-2 text-amber-300">
                          只读：远端只能读取/复制该目录中的文件。需要从远端“复制出来”时再切换为读写。
                        </div>
                      ) : (
                        <div className="rounded-md border border-red-500/40 bg-red-500/10 p-2 text-red-300">
                          读写：远端可修改/删除该目录内容，且同一会话内的任何进程都能访问。
                          仅用于你信任的会话与专用目录。
                        </div>
                      )}
                    </div>
                  )}
                </div>
              </div>
            )}

            {shown.has("shortcuts") && (
              <SubHeading
                id="shortcuts"
                title="快捷键总览"
                icon={Keyboard}
                register={registerSub}
              />
            )}
            {shown.has("shortcuts") && (
              <div className="flex flex-col gap-3">
                {/* 窗口关闭行为设置 */}
                <div className="flex items-center justify-between gap-4 rounded-lg border border-line bg-input p-3">
                  <div className="min-w-0 flex-1">
                    <div className="text-xs font-semibold text-txt1">点击窗口关闭按钮（×）时</div>
                    <div className="mt-0.5 text-2xs leading-relaxed text-txt3">
                      最小化到系统托盘后，后台 SSH / RDP / SMB 会话将保持连接，点击托盘图标可随时恢复。
                    </div>
                  </div>
                  <select
                    className={`${inputCls} h-8 !w-40 shrink-0`}
                    value={closeAction}
                    onChange={(e) => {
                      const v = e.target.value as "ask" | "tray" | "quit";
                      setCloseAction(v);
                      try {
                        window.localStorage.setItem("jsh.closeAction", v);
                      } catch {}
                    }}
                  >
                    <option value="ask">每次询问</option>
                    <option value="tray">最小化到系统托盘</option>
                    <option value="quit">直接退出应用</option>
                  </select>
                </div>

                <div className="flex items-center justify-between gap-3 rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                  <span>
                    点击带「修改」的快捷键即可按下新组合键自定义；Ctrl+Shift+/ 可随时打开快捷键总览。
                  </span>
                  <button
                    type="button"
                    onClick={() => {
                      resetCustomShortcuts();
                      setCustomShortcuts({});
                      setRecordingShortcut(null);
                      onToast("info", "已恢复全部默认快捷键");
                    }}
                    className="shrink-0 rounded-md border border-line/80 bg-raised/70 px-2 py-1 text-2xs text-txt2 transition hover:border-accent hover:text-accent"
                  >
                    恢复默认
                  </button>
                </div>
                {(["全局", "终端内", "终端外"] as const).map((scope) => {
                  const rows = SHORTCUT_CATALOG.filter((s) => s.scope === scope);
                  if (rows.length === 0) return null;
                  return (
                    <div key={scope}>
                      <div className="pb-1 text-2xs font-semibold text-txt3">{scope}</div>
                      <div className="overflow-hidden rounded-lg border border-line/70">
                        {rows.map((s, i) => {
                          const isRec = s.id != null && recordingShortcut === s.id;
                          const displayKeys =
                            (s.id && customShortcuts[s.id]) || s.keys;
                          return (
                            <div
                              key={`${scope}-${s.label}-${i}`}
                              className={`flex items-center gap-3 px-2.5 py-1.5 text-xs ${
                                i % 2 === 0 ? "bg-input/40" : ""
                              }`}
                            >
                              <kbd
                                className={`shrink-0 rounded border px-1.5 py-0.5 font-mono text-2xs ${
                                  isRec
                                    ? "border-accent bg-accentdim text-accent"
                                    : "border-line/80 bg-raised/70 text-txt1"
                                }`}
                              >
                                {isRec ? "请按下新组合键… (Esc 取消)" : displayKeys}
                              </kbd>
                              <span className="min-w-0 flex-1 truncate text-txt2">{s.label}</span>
                              {s.id && (
                                <button
                                  type="button"
                                  onClick={() =>
                                    setRecordingShortcut(isRec ? null : s.id ?? null)
                                  }
                                  className={`shrink-0 rounded-md border px-2 py-0.5 text-2xs transition ${
                                    isRec
                                      ? "border-accent text-accent"
                                      : "border-line/70 text-txt3 hover:border-accent hover:text-accent"
                                  }`}
                                >
                                  {isRec ? "取消" : "修改"}
                                </button>
                              )}
                            </div>
                          );
                        })}
                      </div>
                    </div>
                  );
                })}
              </div>
            )}

            {shown.has("vault") && (
              <SubHeading
                id="vault"
                title="凭证保险库"
                icon={ShieldCheck}
                register={registerSub}
              />
            )}
            {shown.has("vault") && (
              <div className="flex flex-col gap-3">
                <div className="rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                  <div className="mb-1.5 flex items-center gap-2 font-semibold text-txt1">
                    <ShieldCheck className="size-4 text-accent" />
                    凭证保险库
                  </div>
                  主口令保险库是默认凭证后端：凭证以主口令加密后落盘到 SQLite
                  （Argon2id 派生密钥 + AES-256-GCM 加密），随机盐与加密后的数据密钥分开存放，
                  主口令与明文凭证都不写磁盘。首次设置主口令后，DK 保存在本地
                  `data/vault.key`，之后每次启动自动按需解密：连接与增删改凭证无需再输口令；
                  仅首次设置、主动锁定后恢复、修改主口令或导出凭证时需要主口令。
                  主口令丢失后无法找回或重置，请务必妥善保存。
                </div>

                {!vault && (
                  <div className="text-xs text-txt3">正在读取凭证后端状态…</div>
                )}

                {vault?.mode === "keyring" && (
                  <div className="rounded-lg border border-ok/30 bg-ok/10 p-3 text-xs leading-relaxed text-txt2">
                    <div className="pb-1 font-semibold text-ok">当前使用系统密钥环</div>
                    密码、私钥与 NT hash 由操作系统凭据库加密保存并绑定当前用户，重启后依然可用，
                    无需设置主口令。只有 keyring 不可用时才需要本保险库。
                  </div>
                )}

                {vault?.mode === "unavailable" && (
                  <div className="rounded-lg border border-danger/40 bg-danger/10 p-3 text-xs text-danger">
                    当前没有可用的凭证后端：系统密钥环不可用，且保险库初始化失败。请检查数据目录权限。
                  </div>
                )}

                {vault?.mode === "vault" && !vault.initialized && (
                  <>
                    <div className="rounded-lg border border-warn/40 bg-warn/10 p-3 text-xs leading-relaxed text-txt2">
                      请设置主口令以启用加密持久化。主口令一旦丢失无法恢复，已保存的凭证将永久无法解密。
                    </div>
                    <Labeled label="新主口令（至少 8 个字符）">
                      <input
                        type="password"
                        className={inputCls}
                        value={vaultPass}
                        onChange={(e) => setVaultPass(e.target.value)}
                      />
                    </Labeled>
                    <Labeled label="确认主口令">
                      <input
                        type="password"
                        className={inputCls}
                        value={vaultConfirm}
                        onChange={(e) => setVaultConfirm(e.target.value)}
                      />
                    </Labeled>
                    <div>
                      <button
                        disabled={vaultBusy || vaultPass.length < 8 || vaultPass !== vaultConfirm}
                        onClick={() =>
                          void runVault(() => api.vaultInitialize(vaultPass), "凭证保险库已初始化")
                        }
                        className="flex h-8 items-center gap-1.5 rounded-lg bg-accent px-3 text-xs font-semibold text-onaccent disabled:opacity-50"
                      >
                        <ShieldCheck className="size-3.5" />
                        设置主口令并启用
                      </button>
                    </div>
                  </>
                )}

                {vault?.mode === "vault" && vault.initialized && !vault.unlocked && (
                  <>
                    <div className="rounded-lg border border-warn/40 bg-warn/10 p-3 text-xs leading-relaxed text-txt2">
                      凭证引擎当前不可用（主动锁定后本地密钥已清除，或密钥与保险库不匹配）。
                      日常连接与增删改凭证无需解锁；此状态需输入主口令重新启用按需解密。
                    </div>
                    <Labeled label="主口令">
                      <input
                        type="password"
                        className={inputCls}
                        value={vaultPass}
                        onChange={(e) => setVaultPass(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === "Enter" && !isImeComposing(e) && vaultPass) {
                            void runVault(
                              () => api.vaultUnlock(vaultPass),
                              "主口令校验通过，凭证按需解密已恢复",
                            );
                          }
                        }}
                      />
                    </Labeled>
                    <div>
                      <button
                        disabled={vaultBusy || !vaultPass}
                        onClick={() =>
                          void runVault(
                            () => api.vaultUnlock(vaultPass),
                            "主口令校验通过，凭证按需解密已恢复",
                          )
                        }
                        className="flex h-8 items-center gap-1.5 rounded-lg bg-accent px-3 text-xs font-semibold text-onaccent disabled:opacity-50"
                      >
                        <ShieldCheck className="size-3.5" />
                        解锁并恢复按需解密
                      </button>
                    </div>
                  </>
                )}

                {vault?.mode === "vault" && vault.unlocked && (
                  <>
                    <div className="rounded-lg border border-ok/30 bg-ok/10 p-3 text-xs leading-relaxed text-txt2">
                      <div className="pb-1 font-semibold text-ok">凭证引擎就绪</div>
                      凭证按需解密：连接机器、增删改连接均无需解锁；只有首次设置、改主口令、导出凭证才需要主口令。
                    </div>
                    <div>
                      <button
                        disabled={vaultBusy}
                        onClick={() =>
                          void runVault(
                            () => api.vaultLock(),
                            "已锁定：本地密钥已清除，下次使用需输入主口令",
                          )
                        }
                        className="flex h-8 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-3 text-xs font-semibold hover:border-accent disabled:opacity-50"
                      >
                        锁定并清除本地密钥
                      </button>
                      <div className="pt-1 text-2xs leading-relaxed text-txt3">
                        主动锁定会同时清除内存 DK 与本地 vault.key，之后连接或保存凭证前需先用主口令解锁。
                      </div>
                    </div>
                    <div className="border-t border-line pt-2 text-xs font-semibold text-txt1">
                      修改主口令
                    </div>
                    <Labeled label="当前主口令（校验通过后才可修改）">
                      <input
                        type="password"
                        autoComplete="off"
                        className={inputCls}
                        value={vaultOldPass}
                        onChange={(e) => setVaultOldPass(e.target.value)}
                      />
                    </Labeled>
                    <Labeled label="新主口令（至少 8 个字符）">
                      <input
                        type="password"
                        autoComplete="new-password"
                        className={inputCls}
                        value={vaultNewPass}
                        onChange={(e) => setVaultNewPass(e.target.value)}
                      />
                    </Labeled>
                    <Labeled label="再次输入新主口令">
                      <input
                        type="password"
                        autoComplete="new-password"
                        className={inputCls}
                        value={vaultNewConfirm}
                        onChange={(e) => setVaultNewConfirm(e.target.value)}
                      />
                    </Labeled>
                    <div>
                      <button
                        disabled={
                          vaultBusy ||
                          !vaultOldPass ||
                          vaultNewPass.length < 8 ||
                          vaultNewPass !== vaultNewConfirm
                        }
                        onClick={() =>
                          void runVault(async () => {
                            await api.vaultChangePassphrase(vaultOldPass, vaultNewPass);
                            setVaultOldPass("");
                            setVaultNewPass("");
                            setVaultNewConfirm("");
                          }, "原主口令校验通过，主口令已修改（凭证无需重新加密）")
                        }
                        className="flex h-8 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-3 text-xs font-semibold hover:border-accent disabled:opacity-50"
                      >
                        校验原口令并修改
                      </button>
                    </div>
                    <div className="border-t border-line pt-2 text-xs font-semibold text-txt1">
                      导出凭证（需重新输入主口令）
                    </div>
                    <div className="text-2xs leading-relaxed text-txt3">
                      导出的 JSON 包含明文密码/私钥，请妥善保管并及时删除。
                    </div>
                    <Labeled label="主口令">
                      <input
                        type="password"
                        autoComplete="off"
                        className={inputCls}
                        value={vaultExportPass}
                        onChange={(e) => setVaultExportPass(e.target.value)}
                      />
                    </Labeled>
                    <div>
                      <button
                        disabled={vaultBusy || !vaultExportPass}
                        onClick={() =>
                          void runVault(async () => {
                            const json = await api.vaultExport(vaultExportPass);
                            setVaultExportPass("");
                            const blob = new Blob([json], { type: "application/json" });
                            const url = URL.createObjectURL(blob);
                            const a = document.createElement("a");
                            a.href = url;
                            a.download = `jokershell-credentials-${new Date().toISOString().slice(0, 10)}.json`;
                            a.click();
                            URL.revokeObjectURL(url);
                          }, "凭证已导出")
                        }
                        className="flex h-8 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-3 text-xs font-semibold hover:border-accent disabled:opacity-50"
                      >
                        校验主口令并导出
                      </button>
                    </div>
                  </>
                )}
              </div>
            )}

            {shown.has("hostkeys") && (
              <SubHeading
                id="hostkeys"
                title="主机密钥 (known_hosts)"
                icon={ShieldCheck}
                register={registerSub}
              />
            )}
            {shown.has("hostkeys") && (
              <div className="flex flex-col gap-3">
                <div className="rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                  <div className="mb-1.5 flex items-center gap-2 font-semibold text-txt1">
                    <ShieldCheck className="size-4 text-accent" />
                    导入 OpenSSH known_hosts
                  </div>
                  支持标准行、`[host]:port`、逗号多主机、通配符与哈希化主机
                  （`|1|salt|hash`）。已信任的指纹永远不会被覆盖：同主机已有不同指纹时
                  先报告冲突，由你确认后才追加（多密钥并存）。注释与空行忽略，坏行单独计数。
                </div>
                <div className="flex flex-wrap items-center gap-2">
                  <button
                    type="button"
                    disabled={knownHostsBusy}
                    onClick={() => void pickKnownHostsFile()}
                    className="flex h-8 items-center gap-1.5 rounded-lg bg-accent px-3 text-xs font-semibold text-onaccent disabled:opacity-50"
                  >
                    {knownHostsBusy ? (
                      <Loader2 className="size-3.5 animate-spin" />
                    ) : (
                      <ShieldCheck className="size-3.5" />
                    )}
                    选择文件导入…
                  </button>
                  <button
                    type="button"
                    disabled={knownHostsBusy || !knownHostsText.trim()}
                    onClick={() => void importKnownHosts({ text: knownHostsText })}
                    className="flex h-8 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-3 text-xs font-semibold hover:border-accent disabled:opacity-50"
                  >
                    导入下方文本
                  </button>
                </div>
                <textarea
                  className={`${inputCls} h-28 resize-y font-mono`}
                  placeholder={"或粘贴 known_hosts 内容，例如：\nexample.com ssh-ed25519 AAAAC3Nza...\n[example.com]:2222 SHA256:..."}
                  value={knownHostsText}
                  onChange={(e) => setKnownHostsText(e.target.value)}
                />
                {knownHostsResult && (
                  <div className="rounded-lg border border-line bg-panel p-3 text-2xs text-txt2">
                    <div className="pb-1 font-semibold text-txt1">导入结果</div>
                    <div className="flex flex-wrap gap-x-4 gap-y-1">
                      <span className="text-ok">导入 {knownHostsResult.imported}</span>
                      <span className="text-txt3">跳过（已存在）{knownHostsResult.skipped}</span>
                      <span className={knownHostsResult.conflicts ? "text-warn" : "text-txt3"}>
                        冲突 {knownHostsResult.conflicts}
                      </span>
                      <span className={knownHostsResult.invalid ? "text-danger" : "text-txt3"}>
                        坏行 {knownHostsResult.invalid}
                      </span>
                    </div>
                    {knownHostsResult.conflicts > 0 && (
                      <>
                        <div className="pt-2 leading-relaxed text-txt3">
                          以下主机已信任其它指纹，默认<b className="text-warn">未导入</b>
                          （防中间人替换）。确认来源可信后可追加为多密钥。
                        </div>
                        <div className="max-h-40 overflow-y-auto pt-1.5">
                          {knownHostsResult.conflictDetails.map((c, i) => (
                            <div
                              key={`${c.host}-${c.incoming}-${i}`}
                              className="border-t border-line/50 py-1 font-mono text-2xs first:border-t-0"
                            >
                              <div className="truncate text-txt1" title={c.host}>
                                {c.host}
                                {c.algorithm ? (
                                  <span className="ml-1 text-txt3">[{c.algorithm}]</span>
                                ) : null}
                              </div>
                              <div className="truncate text-warn" title={c.incoming}>
                                待导入 {c.incoming}
                              </div>
                              <div className="truncate text-txt3" title={c.existing.join("\n")}>
                                已信任 {c.existing.join(", ")}
                              </div>
                            </div>
                          ))}
                        </div>
                        <button
                          type="button"
                          disabled={knownHostsBusy}
                          onClick={() =>
                            void importKnownHosts(knownHostsSourceRef.current ?? {}, true)
                          }
                          className="mt-2 flex h-8 items-center gap-1.5 rounded-lg border border-warn/50 bg-warn/10 px-3 text-xs font-semibold text-warn hover:border-warn disabled:opacity-50"
                        >
                          仍要导入冲突条目（追加 {knownHostsResult.conflicts} 条）
                        </button>
                      </>
                    )}
                  </div>
                )}
              </div>
            )}

            {shown.has("audit") && (
              <SubHeading
                id="audit"
                title="审计日志"
                icon={ScrollText}
                register={registerSub}
              />
            )}
            {shown.has("audit") && (
              <div className="flex flex-col gap-3">
                <div className="rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                  <div className="mb-1.5 flex items-center gap-2 font-semibold text-txt1">
                    <ScrollText className="size-4 text-accent" />
                    全局审计日志
                  </div>
                  日志写入程序自身目录下的 logs/年-月-日/时/ 子目录，与凭证隔离；凭证/密钥永不写入日志。
                  时间戳格式 yyyy/mm/dd/hh/mm/ss。
                </div>
                <label className="flex cursor-pointer items-center gap-2 text-xs">
                  <input
                    type="checkbox"
                    className="accent-accent"
                    checked={logging.enabled}
                    onChange={(e) => setLogging({ ...logging, enabled: e.target.checked })}
                  />
                  启用全局审计日志（总开关，关闭后以下两类均不写入）
                </label>
                <label className="flex cursor-pointer items-start gap-2 text-xs">
                  <input
                    type="checkbox"
                    className="mt-0.5 accent-accent"
                    checked={logging.transferLog}
                    onChange={(e) => setLogging({ ...logging, transferLog: e.target.checked })}
                  />
                  <span>
                    记录所有上传 / 下载
                    <span className="block text-2xs text-txt3">
                      transfers.log：时间戳 · 主机名 · IP · 方向 · 本地路径 ↔ 目标路径
                    </span>
                  </span>
                </label>
                <label className="flex cursor-pointer items-start gap-2 text-xs">
                  <input
                    type="checkbox"
                    className="mt-0.5 accent-accent"
                    checked={logging.commandLog}
                    onChange={(e) => setLogging({ ...logging, commandLog: e.target.checked })}
                  />
                  <span>
                    记录所有终端命令与回显
                    <span className="block text-2xs text-txt3">
                      commands.log：时间戳 · 主机名 · IP · CMD / OUT（隐私登录会话来源显示为 privacy / ***）
                    </span>
                  </span>
                </label>
                <div className="rounded-lg border border-line bg-panel p-3 text-2xs text-txt2">
                  <div className="pb-1 font-semibold text-txt1">隐私登录 vs 合规</div>
                  隐私登录会隐藏客户端指纹并对日志中的来源主机/IP 脱敏；全局日志开启时命令历史仍会记录，
                  从而兼顾隐私保护与安全审计。
                </div>
                <div>
                  <button
                    onClick={() => void api.openLogDir().catch((e) => onToast("error", String(e)))}
                    className="flex h-8 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-3 text-xs font-semibold hover:border-accent"
                  >
                    <ScrollText className="size-3.5 text-accent" />
                    打开日志目录
                  </button>
                </div>
              </div>
            )}

            {shown.has("cleanup") && (
              <SubHeading
                id="cleanup"
                title="会话结束清理"
                icon={Trash2}
                register={registerSub}
              />
            )}
            {shown.has("cleanup") && (
              <div className="flex flex-col gap-3">
                <div className="rounded-lg border border-line bg-input p-3 text-2xs leading-relaxed text-txt2">
                  <div className="mb-1.5 flex items-center gap-2 font-semibold text-txt1">
                    <Trash2 className="size-4 text-accent" />
                    会话结束清理
                  </div>
                  会话断开时，只清理这一个会话在本机产生的痕迹，不影响其他会话，也不整目录清空。
                  开启「服务端自动清理」后，SSH 登录成功会立即向目标发送自动清理命令，
                  擦除认证瞬间写入的登录记录（登录 → 清理 → 进入控制台），关闭时再补一次。
                  单个连接也可在新建/编辑的「高级」区勾选「登录即清」单独开启（优先于这里的全局开关）。
                </div>
                <label className="flex cursor-pointer items-center gap-2 text-xs">
                  <input
                    type="checkbox"
                    className="accent-accent"
                    checked={cleanup.enabled}
                    onChange={(e) => setCleanup({ ...cleanup, enabled: e.target.checked })}
                  />
                  启用会话结束清理（总开关，默认关闭）
                </label>
                <label className="flex cursor-pointer items-start gap-2 text-xs">
                  <input
                    type="checkbox"
                    className="mt-0.5 accent-accent"
                    checked={cleanup.purgeAudit}
                    onChange={(e) =>
                      setCleanup({ ...cleanup, purgeAudit: e.target.checked })
                    }
                  />
                  <span>
                    清理该会话的审计日志行
                    <span className="block text-2xs text-txt3">
                      commands.log / transfers.log 中仅含该会话 sid 的行；其他会话的行保留
                    </span>
                  </span>
                </label>
                <label className="flex cursor-pointer items-start gap-2 text-xs">
                  <input
                    type="checkbox"
                    className="mt-0.5 accent-accent"
                    disabled={!cleanup.enabled}
                    checked={cleanup.enabled && cleanup.server}
                    onChange={(e) => setCleanup({ ...cleanup, server: e.target.checked })}
                  />
                  <span>
                    服务端自动清理（SSH 登录记录；需先开启上方总开关，开启后默认生效）
                    <span className="block text-2xs text-txt3">
                      登录成功后立即擦除目标侧本次登录写入的 utmp/wtmp/btmp/lastlog/auth
                      条目（登录 → 清理 → 进入控制台，记录只存活秒级，异常断开也干净）；
                      正常关闭会话时再做一次幂等清理（覆盖期间 sudo 等新产生的行）。
                      经 exec 通道，需目标 root 或 sudo NOPASSWD，否则自动跳过；每次执行
                      记入本机 commands.log（SERVER-CHANGE）。断开瞬间仍可能残留一条匿名
                      dead 行（不含用户名）；journald 持久日志与日志轮转副本不在覆盖内。
                    </span>
                  </span>
                </label>
                <div className="text-2xs text-txt3">
                  自动清理由会话关闭触发；MCP 客户端在 dangerous 授权下也可用
                  ssh_server_modify 直接调整目标审计面。
                </div>
              </div>
            )}

            {section === "about" && (
              <div className="flex flex-col gap-3 text-xs leading-relaxed text-txt2">
                <div className="flex items-center gap-3 pb-1">
                  <Mascot
                    state="cheer"
                    tone={isLightBackground(background) ? "light" : "dark"}
                    size={64}
                    alt="JokerShell 吉祥物"
                  />
                  <div className="min-w-0">
                    <div className="text-sm font-bold text-txt1">JokerShell</div>
                    <div className="text-2xs text-txt3">
                      版本 v{serverInfo?.version ?? __APP_VERSION__} · 构建 Tauri 2 + React/TS
                    </div>
                    <div className="text-2xs text-txt3">
                      本地优先的远程连接工作台
                    </div>
                  </div>
                </div>
                <UpdatePanel autoCheck />
                <div className="rounded-xl border border-line/70 bg-input/60 p-3">
                  <div className="flex flex-wrap items-center justify-between gap-3">
                    <div className="min-w-0 flex-1">
                      <div className="pb-1 text-xs font-semibold text-txt1">迁移到原生桌面版</div>
                      <div className="text-2xs leading-relaxed text-txt2">
                        只导出界面偏好（分组、列表分组与密度、分屏布局、快捷键、文件面板宽度、设置弹窗尺寸、关闭行为），不含密码、凭证、终端内容或浏览器会话。
                      </div>
                      {!isTauri && (
                        <div className="pt-1 text-2xs text-txt3">
                          浏览器预览模式无法写入本地文件，请在桌面版中使用。
                        </div>
                      )}
                      {migrationNotice && (
                        <div
                          className={`pt-1 break-all text-2xs ${
                            migrationNotice.kind === "error"
                              ? "text-danger"
                              : migrationNotice.kind === "ok"
                                ? "text-ok"
                                : "text-txt3"
                          }`}
                        >
                          {migrationNotice.text}
                        </div>
                      )}
                    </div>
                    <button
                      type="button"
                      disabled={!isTauri || exportingMigration}
                      onClick={() => void exportMigrationFile()}
                      className="flex h-8 shrink-0 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-3 text-xs font-semibold text-txt1 transition hover:border-accent/60 hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                    >
                      {exportingMigration ? (
                        <Loader2 className="size-3.5 animate-spin" />
                      ) : (
                        <Download className="size-3.5" />
                      )}
                      {exportingMigration ? "导出中…" : "导出迁移文件…"}
                    </button>
                  </div>
                </div>
                <div className="grid gap-2.5 sm:grid-cols-2">
                  <div className="rounded-xl border border-line/70 bg-input/60 p-3">
                    <div className="pb-1 text-xs font-semibold text-txt1">技术架构</div>
                    <div className="text-2xs leading-relaxed text-txt2">
                      Rust 异步核心（tokio + EventBus）+ Tauri 2 桌面运行时 + React / xterm.js 界面，本地优先、低占用启动。
                    </div>
                  </div>
                  <div className="rounded-xl border border-line/70 bg-input/60 p-3">
                    <div className="pb-1 text-xs font-semibold text-txt1">多协议支持</div>
                    <div className="text-2xs leading-relaxed text-txt2">
                      SSH / SFTP、RDP（TLS + CredSSP NLA）、VNC（RFB / VeNCrypt）、FTP / FTPS、SMB、Telnet、串口与本地终端。
                    </div>
                  </div>
                </div>
                <div className="rounded-xl border border-line/70 bg-input/60 p-3">
                  <div className="pb-1 text-xs font-semibold text-txt1">凭证与数据安全</div>
                  <div className="text-2xs leading-relaxed text-txt2">
                    默认使用 Argon2id + AES-256-GCM 加密凭证保险库落盘，支持按需解锁与加密导出；亦可通过环境变量{" "}
                    <code className="font-mono text-accent">JSH_CREDENTIAL_BACKEND=keyring</code>{" "}
                    切换为系统密钥环存储。
                  </div>
                </div>
                <div className="text-2xs text-txt3">
                  开源组件：russh · IronRDP · rmcp · portable-pty · sysinfo · xterm.js · Tauri
                </div>
              </div>
            )}
            </div>
          </div>

          <div className="flex items-center gap-3 border-t border-line/70 bg-panel/60 px-5 py-3">
            <span className="text-2xs text-txt3">
              {hasUnsavedChanges ? "有未保存的更改，点击右侧保存生效" : "所有设置均已同步"}
            </span>
            <div className="flex-1" />
            <button
              disabled={saving}
              onClick={closeDialog}
              className="h-8 rounded-lg border border-line/80 bg-raised/60 px-3.5 text-xs font-semibold text-txt1 transition hover:border-linehi disabled:opacity-50"
            >
              取消
            </button>
            <button
              disabled={saving}
              onClick={() => void save()}
              className="flex h-8 items-center gap-1.5 rounded-lg bg-accent px-4 text-xs font-semibold text-onaccent transition hover:brightness-110 disabled:opacity-60"
            >
              {saving ? (
                <>
                  <Loader2 className="size-3.5 animate-spin" />
                  保存中…
                </>
              ) : (
                <>
                  保存设置
                  <Check className="size-3.5" />
                </>
              )}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

const inputCls =
  "w-full rounded-lg border border-line/80 bg-input px-2.5 text-xs outline-none placeholder:text-txt3 focus:border-accent";

/** 工具风险徽标配色。 */
function riskCls(risk: string): string {
  switch (risk) {
    case "ReadOnly":
      return "bg-ok/15 text-ok";
    case "Write":
      return "bg-warn/15 text-warn";
    default:
      return "bg-danger/15 text-danger";
  }
}

/** 大区内的小节标题：同时作为导航滚动定位的锚点。 */
function SubHeading({
  id,
  title,
  icon: Icon,
  register,
}: {
  id: SubId;
  title: string;
  icon: React.ComponentType<{ className?: string }>;
  register: (id: SubId, el: HTMLElement | null) => void;
}) {
  return (
    <div
      ref={(el) => register(id, el)}
      className="mt-7 mb-3 flex scroll-mt-4 items-center gap-2 border-b border-line/60 pb-2 text-xs font-semibold text-txt1 first:mt-0"
    >
      <span className="grid size-5 place-items-center rounded-md bg-accentdim text-accent">
        <Icon className="size-3.5" />
      </span>
      {title}
    </div>
  );
}

function Labeled({
  label,
  children,
}: {
  label: string;
  children: React.ReactNode;
}) {
  return (
    <div>
      <div className="pb-1 text-2xs text-txt2">{label}</div>
      {children}
    </div>
  );
}
