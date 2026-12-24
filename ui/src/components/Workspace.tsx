import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type DragEvent,
} from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import "@xterm/xterm/css/xterm.css";
import {
  AlertCircle,
  ArrowDown,
  ArrowDownAZ,
  ArrowUp,
  ArrowUpDown,
  Archive,
  Brain,
  Cable,
  Check,
  ChevronDown,
  ChevronsDownUp,
  ClipboardPaste,
  Columns2,
  Copy,
  Cpu,
  Download,
  ExternalLink,
  Eye,
  EyeOff,
  FileEdit,
  FilePlus,
  FileText,
  FolderDown,
  FolderOpen,
  FolderPlus,
  FolderUp,
  HardDrive,
  Home,
  ImagePlus,
  Info,
  LayoutList,
  ListTree,
  Loader2,
  Maximize2,
  MemoryStick,
  MonitorDot,
  MoreHorizontal,
  Network,
  Palette,
  Pencil,
  Plus,
  RefreshCw,
  Rows2,
  Search,
  Send,
  ShieldCheck,
  Square,
  TerminalSquare,
  Trash2,
  Unplug,
  Upload,
  Wrench,
  X,
} from "lucide-react";
import SettingsButton from "./SettingsButton";
import { terminalOutput } from "../lib/terminalOutput";
import TopBar from "./TopBar";
import {
  ContextMenu,
  type ContextMenuEntry,
  type ContextMenuHeader,
} from "./ContextMenu";
import FileEditor, { type EditorTarget } from "./FileEditor";
import FileTree from "./FileTree";
import PromptDialog from "./PromptDialog";
import {
  SplitView,
  makeLeaf,
  findPane,
  findPaneInDirection,
  firstLeafId,
  splitLeaf,
  closeLeaf,
  setLeafSession,
  setSplitRatio,
  pruneSessions,
  countLeaves,
  fromPaneTemplate,
  loadPaneTemplate,
  savePaneTemplate,
  resolveLeafTabState,
  resolveLeafFileContext,
  type PaneNode,
  type PaneDirection,
} from "./SplitView";
import {
  AUTO_TERM_THEME_ID,
  DEFAULT_TERM_FONT,
  TERM_THEMES,
  resolveTermTheme,
  toXtermTheme,
} from "../lib/termThemes";
import { colorizePlainTerminalChunk } from "../lib/termColorize";
import {
  ZmodemDetector,
  zmodemToastText,
  type ZmodemSignal,
} from "../lib/zmodemDetect";
import { FileTypeIcon, fileTypeLabel } from "../lib/fileIcon";
import {
  joinEntryPath,
  replaceEntryName,
  validateEntryName,
} from "../lib/filePath";
import { protoIconColor, protoIconMeta } from "../lib/protoIcon";
import {
  AI_TOOL_STATUS_LABEL,
  isPendingTool,
  type AiTimelineItem,
  type AiToolCard,
} from "../lib/aiTypes";
import { OsIcon } from "../lib/osIcon";
import AppLogo from "../lib/appLogo";
import { BrandIcon } from "../lib/brandIcon";
import Mascot from "../lib/mascot";
import type { FileItem } from "../App";
import {
  GFX_FLAG_FULL_REFRESH,
  GFX_FORMAT_RGBA8,
  GfxSurface,
  type GfxFrameHeader,
} from "../lib/gfx";
import {
  api,
  b64ToBytes,
  onEvent,
  isTauri,
  isRemoteFileClipboard,
  isRemoteTextClipboard,
  markRemoteFileClipboard,
  markRemoteTextClipboard,
  subscribeGfxFrames,
  type AppSettings,
  type Metrics,
  type Profile,
  type SessionInfo,
  type RecordingStatus,
} from "../lib/bridge";
import TransfersPanel from "./TransfersPanel";
import {
  summarizeTransfer,
  transferPercent,
  type TransferAction,
  type TransferTaskView,
} from "../lib/transfer";
import { isImeComposing } from "../lib/ime";
import {
  beginDirLoad,
  clearedFilePanelTransientState,
  isCurrentDirLoad,
  isFilePanelTargetCurrent,
  planPathJump,
} from "../lib/filePanel";
import {
  completeVncPaste,
  handleVncPasteKeyUp,
  startVncPaste,
  type VncPastePending,
} from "../lib/vncPaste";
import {
  aiDraftFor,
  appendAiImages,
  beginAiSend,
  finishAiSend,
  patchAiDraft,
  type AiDraftMap,
  type AiDraftState,
} from "../lib/aiDrafts";

export type RightPanel = "monitor" | "ai" | "forward" | "transfers";

/** 标签上展示的会话状态（后端状态 + 前端重连中/失败合并）。 */
type TabState = "connecting" | "ready" | "reconnecting" | "failed" | "disconnected";

/** 命令面板 / 快捷键通过 ref 调用的工作区命令（App 持有 ref）。 */
export interface WorkspaceHandle {
  /** 拆分当前聚焦窗格。 */
  splitActivePane(direction: PaneDirection): void;
  /** 按几何方向切换窗格焦点。 */
  focusPaneDirection(dir: "left" | "right" | "up" | "down"): void;
  /** 开关左侧文件工作区。 */
  toggleFiles(): void;
  /** 设置右侧面板（null = 收起）。 */
  setRightPanel(panel: RightPanel | null): void;
  /** 重置当前标签为单窗格。 */
  resetPanes(): void;
}

interface WorkspaceProps {
  view: "connections" | "workspace";
  opening: Profile[];
  openingTab?: Profile;
  onFocusOpening: (id: string) => void;
  onDuplicate: (session: SessionInfo) => void;
  onGoWorkspace: () => void;
  sessions: SessionInfo[];
  activeSid: number;
  onSwitch: (sid: number) => void;
  onClose: (sid: number) => void;
  metrics: Metrics | null;
  cwd: string;
  sftpKind: number;
  fileEntries: FileItem[];
  fileStatus: string;
  /** 按会话索引的文件面板数据：分屏文件叶子不能复用活动会话的数据。 */
  cwdBySid?: Record<number, string>;
  sftpKinds?: Record<number, number>;
  fileEntriesBySid?: Record<number, FileItem[]>;
  transferText: string;
  /** 统一传输中心任务（含历史），由 App 的事件流维护。 */
  transferTasks: TransferTaskView[];
  /** 传输面板操作：暂停/恢复/取消/重试/清空。 */
  onTransferAction: (action: TransferAction, id?: number) => void;
  /** 从后端重新拉取任务列表（面板打开时同步历史）。 */
  onTransferRefresh?: () => void;
  /** AI 面板时间线（文本段与工具卡片按到达顺序）。 */
  aiItems: AiTimelineItem[];
  /** 当前会话是否有在途 AI 请求（显示停止按钮）。 */
  aiBusy: boolean;
  /** 有新的 AI 请求入队：立即置忙碌，慢请求也能被停止（按发起会话 sid）。 */
  onAiStarted?: (sid: number) => void;
  authReport: string;
  terminalSettings: AppSettings["terminal"];
  onSilenceMultilinePaste?: () => void;
  onAiTextReset: (sid: number) => void;
  onOpenSettings: () => void;
  onBackToConnections: () => void;
  /** 会话级错误（重连失败等）：在标签与会话头部内联展示。 */
  sessionErrors: Record<number, string>;
  /** 后端上报的会话状态（Connecting/Active/Failed… 原样字符串）。 */
  sessionStates: Record<number, string>;
  /** 正在重连的会话：标签显示转圈，关闭事件暂不销毁标签。 */
  reconnecting: Record<number, boolean>;
  /** 后台有输出、尚未查看的会话：标签显示小圆点。 */
  outputTabs?: Record<number, boolean>;
  /** 原地重连（复用同一 sid，失败保留标签与终端缓冲）。 */
  onReconnect: (sid: number) => void;
  /** 打开连接编辑对话框（从会话错误横幅跳转）。 */
  onEditProfile: (profileId: string) => void;
  /** 关闭/忽略会话错误提示。 */
  onDismissSessionError: (sid: number) => void;
  /** 拆分窗口模式：只显示一个会话，隐藏连接管理与新建标签入口。 */
  detached?: boolean;
  /** 把标签拆出到独立窗口（仅主窗口提供）。 */
  onDetach?: (sid: number) => void;
  /** 拆分窗口把会话交回主窗口（关闭本窗口）。 */
  onReattach?: () => void;
  /** 标签拖拽结束（屏幕坐标）：窗口外=拆分，另一窗口内=合并。 */
  onTabDragEnd?: (sid: number, screenX: number, screenY: number) => void;
  onToast: (kind: "error" | "info", text: string) => void;
  /** 当前界面背景是否为浅色：吉祥物等品牌资产据此选择明/暗版本。 */
  themeLight?: boolean;
  /** 在终端顶栏快捷切换终端配色方案（支持 "auto" 跟随界面明暗）。 */
  onChangeTermTheme?: (themeId: string) => void;
}

const WorkspacePage = forwardRef<WorkspaceHandle, WorkspaceProps>(function WorkspacePage(
  {
    view,
    opening,
    openingTab,
    onFocusOpening,
    onDuplicate,
    onGoWorkspace,
    sessions,
    activeSid,
    onSwitch,
    onClose,
    metrics,
    cwd,
    sftpKind,
    fileEntries,
    fileStatus,
    cwdBySid,
    sftpKinds,
    fileEntriesBySid,
    transferText,
    transferTasks,
    onTransferAction,
    onTransferRefresh,
    aiItems,
    aiBusy,
    onAiStarted,
    authReport,
    terminalSettings,
    onSilenceMultilinePaste,
    onAiTextReset,
    onOpenSettings,
    onBackToConnections,
    sessionErrors,
    sessionStates,
    reconnecting,
    outputTabs,
    onReconnect,
    onEditProfile,
    onDismissSessionError,
    detached = false,
    onDetach,
    onReattach,
    onTabDragEnd,
    onToast,
    themeLight = false,
    onChangeTermTheme,
  },
  ref,
) {
  // 待连接标签仅提供标题栏信息，不加入 sessions、不创建可交互的窗格。
  const active: SessionInfo = openingTab ? {
    sid: 0, profileId: openingTab.id, proto: openingTab.protocol,
    name: openingTab.name, addr: openingTab.address, user: openingTab.username,
  } : sessions.find((s) => s.sid === activeSid)!;
  const proto = active.proto;
  // 协议能力：文件面板 / 监控面板并非对所有协议都有意义。
  // Telnet / VNC / RDP 没有可浏览的文件系统；Telnet / FTP / VNC / RDP 也不应展示本机指标。
  const canFiles = proto === "SSH" || proto === "FTP" || proto === "SMB" || proto === "LOCAL";
  const canMonitor = proto === "SSH" || proto === "LOCAL";
  const isGraphics = proto === "RDP" || proto === "VNC";
  // 连接管理视图下只保留标签栏常驻，隐藏下方工作区内容。
  const compact = view === "connections";
  // 工作区主区域：远端文件“拖出下载”的高亮。
  const [mainDropActive, setMainDropActive] = useState(false);
  // 左侧文件面板宽度：支持拖拽右侧分隔条左右调宽（220–640px，双击恢复默认 272px），持久化到 localStorage。
  const [filePanelWidth, setFilePanelWidth] = useState<number>(() => {
    try {
      const saved = Number(localStorage.getItem("jsh:filePanelWidth"));
      if (Number.isFinite(saved) && saved >= 220 && saved <= 640) return saved;
    } catch {
      // 忽略存储不可用
    }
    return 272;
  });
  const [resizingFiles, setResizingFiles] = useState(false);
  const startResizeFilePanel = useCallback(
    (ev: React.MouseEvent<HTMLDivElement>) => {
      if (ev.button !== 0) return;
      ev.preventDefault();
      const startX = ev.clientX;
      const startW = filePanelWidth;
      let latestW = startW;
      setResizingFiles(true);
      const prevCursor = document.body.style.cursor;
      const prevSelect = document.body.style.userSelect;
      document.body.style.cursor = "col-resize";
      document.body.style.userSelect = "none";
      const onMove = (e: MouseEvent) => {
        const maxW = Math.min(640, Math.max(320, Math.floor(window.innerWidth * 0.55)));
        latestW = Math.min(maxW, Math.max(220, Math.round(startW + (e.clientX - startX))));
        setFilePanelWidth(latestW);
      };
      const onUp = () => {
        setResizingFiles(false);
        document.body.style.cursor = prevCursor;
        document.body.style.userSelect = prevSelect;
        window.removeEventListener("mousemove", onMove);
        window.removeEventListener("mouseup", onUp);
        try {
          localStorage.setItem("jsh:filePanelWidth", String(latestW));
        } catch {
          // 忽略存储不可用
        }
      };
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
    },
    [filePanelWidth],
  );
  // 终端顶栏配色快捷面板开关
  const [termThemeMenuOpen, setTermThemeMenuOpen] = useState(false);
  const termThemeMenuRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!termThemeMenuOpen) return;
    const onDown = (e: MouseEvent) => {
      if (termThemeMenuRef.current && !termThemeMenuRef.current.contains(e.target as Node)) {
        setTermThemeMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setTermThemeMenuOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey);
    };
  }, [termThemeMenuOpen]);

  // 标签右键菜单
  const [tagMenu, setTagMenu] = useState<{
    x: number;
    y: number;
    kind: "session" | "files" | "panel";
    sid?: number;
  } | null>(null);

  // ─── 每会话视图状态 ───────────────────────────────────────────────────
  // 这些状态以前是全局单例，切换标签会串台（A 的文件路径 / 右侧面板出现在 B）。
  // 现在统一按 sid 存 Map，渲染时只取活动会话的一份；切回标签即恢复。
  const [filesOpen, setFilesOpen] = useState<Record<number, boolean>>({});
  const [rightPanels, setRightPanels] = useState<Record<number, RightPanel | null>>({});
  const [paneTrees, setPaneTrees] = useState<Record<number, PaneNode>>({});
  const [activePanes, setActivePanes] = useState<Record<number, string | null>>({});
  const [filePaths, setFilePaths] = useState<Record<number, string>>({});
  const [fileViews, setFileViews] = useState<Record<number, "flat" | "tree">>({});
  // AI 草稿 / 图片 / sending 按 sid 隔离，切换标签或异步完成都不会串台。
  const [aiDrafts, setAiDrafts] = useState<AiDraftMap>({});
  const updateAiDraft = useCallback(
    (sid: number, updater: (draft: AiDraftState) => AiDraftState) => {
      setAiDrafts((cur) => patchAiDraft(cur, sid, updater));
    },
    [],
  );
  // 等待输入：只由终端 OSC 133 prompt 标记（133;B）驱动，没有信号不臆测。
  const [waitingInput, setWaitingInput] = useState<Record<number, boolean>>({});
  const onPromptState = useCallback((sid: number, waiting: boolean) => {
    setWaitingInput((cur) => (cur[sid] === waiting ? cur : { ...cur, [sid]: waiting }));
  }, []);
  // 标签栏溢出：切换标签（含 Ctrl+Tab / 命令面板）后把当前标签滚入视野。
  const tabStripRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const el = tabStripRef.current?.querySelector<HTMLElement>(
      openingTab ? '[data-opening-active="true"]' : `[data-tab-sid="${activeSid}"]`,
    );
    el?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [activeSid, sessions.length, openingTab]);

  const showFiles = filesOpen[activeSid] ?? true;
  const rightPanel = openingTab ? null : rightPanels[activeSid] ?? null;
  // 树还没进 state 时给一个稳定的临时叶子；下面的 effect 会把它落进 Map。
  const paneTree = useMemo(
    () => paneTrees[activeSid] ?? makeLeaf(activeSid),
    [paneTrees, activeSid],
  );
  const activePaneId = activePanes[activeSid] ?? null;

  // 兼容原全局 setter 的调用形式（值或函数），把写入限定到当前标签。
  const setShowFiles = useCallback(
    (v: boolean | ((prev: boolean) => boolean)) => {
      setFilesOpen((cur) => {
        const prev = cur[activeSid] ?? true;
        const next = typeof v === "function" ? v(prev) : v;
        return { ...cur, [activeSid]: next };
      });
    },
    [activeSid],
  );
  const setRightPanel = useCallback(
    (v: RightPanel | null | ((prev: RightPanel | null) => RightPanel | null)) => {
      setRightPanels((cur) => {
        const prev = cur[activeSid] ?? null;
        const next = typeof v === "function" ? v(prev) : v;
        return { ...cur, [activeSid]: next };
      });
    },
    [activeSid],
  );
  const setPaneTree = useCallback(
    (v: PaneNode | ((prev: PaneNode) => PaneNode)) => {
      setPaneTrees((cur) => {
        const prev = cur[activeSid] ?? makeLeaf(activeSid);
        const next = typeof v === "function" ? v(prev) : v;
        return { ...cur, [activeSid]: next };
      });
    },
    [activeSid],
  );
  const setActivePaneId = useCallback(
    (v: string | null) => {
      setActivePanes((cur) => ({ ...cur, [activeSid]: v }));
    },
    [activeSid],
  );

  // 会话录像 / Agent 转发开关：均默认关闭，需显式开启。
  const [recordingEnabled, setRecordingEnabled] = useState(false);
  const [agentForwarding, setAgentForwarding] = useState(false);
  const [recStatus, setRecStatus] = useState<RecordingStatus | null>(null);
  useEffect(() => {
    void api.getSessionRecordingEnabled().then(setRecordingEnabled);
    void api.getAgentForwarding().then(setAgentForwarding);
    let alive = true;
    let unlisten: (() => void) | undefined;
    void onEvent("session:recording", (p: { enabled?: boolean }) => {
      if (!alive || typeof p?.enabled !== "boolean") return;
      setRecordingEnabled(p.enabled);
    }).then((u) => {
      if (alive) unlisten = u;
      else u();
    });
    return () => {
      alive = false;
      unlisten?.();
    };
  }, []);
  useEffect(() => {
    if (!isTauri || activeSid <= 0) {
      setRecStatus(null);
      return;
    }
    let alive = true;
    const refresh = () => {
      void api.getSessionRecording(activeSid).then((s) => {
        if (alive) setRecStatus(s);
      });
    };
    refresh();
    const timer = window.setInterval(refresh, 2000);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [activeSid, recordingEnabled]);

  // 切换会话后，若当前右侧面板不被新协议支持，自动关闭，避免误导。
  useEffect(() => {
    if (!canMonitor && rightPanel === "monitor") setRightPanel(null);
    if (proto !== "SSH" && rightPanel === "forward") setRightPanel(null);
  }, [canMonitor, proto, rightPanel, setRightPanel]);

  // 监控面板采集按需开启：仅当前会话面板可见时通知后端采集，收起/切走即暂停，
  // 避免后台每 3s 对远端执行命令拖慢 SSH 会话。
  useEffect(() => {
    if (!isTauri || activeSid <= 0 || !canMonitor) return;
    const watching = view === "workspace" && rightPanel === "monitor";
    void api.setMetricsWatch(activeSid, watching).catch(() => {});
    return () => {
      if (watching) void api.setMetricsWatch(activeSid, false).catch(() => {});
    };
  }, [activeSid, canMonitor, rightPanel, view]);

  const copyIp = (addr: string) => void navigator.clipboard.writeText(addr);

  /**
   * “拖出下载”统一入口：提升到 WorkspacePage 顶层，不依赖文件面板是否挂载。
   * 终端主区域与本地文件面板的放置都走这里。
   */
  const handleRemoteDrop = useCallback(
    (payload: RemoteDragPayload) => {
      // 下载目标是 payload 所属的远端会话（不是当前活动标签）：本地面板/终端
      // 都可能收到来自其它标签的拖拽，用错 sid 会读错会话。
      const sid = payload.sid;
      if (!isTauri) {
        onToast("error", "下载需要 Tauri 桌面环境（浏览器预览不支持）");
        return;
      }
      const mode = payload.mode;
      // 目录：FTP/SMB 递归列目录逐文件流式下载；SFTP 压缩下载。
      void (async () => {
        try {
          const dialog = await import("@tauri-apps/plugin-dialog");
          if (payload.isDir) {
            const localDir = (await dialog.open({ directory: true })) as string | null;
            if (!localDir) return;
            if (mode === "smb") {
              const r = await api.smbDownloadDir(sid, payload.path, localDir);
              onToast(
                "info",
                `目录下载完成：${payload.name}（${r.files} 个文件${r.skipped ? `，跳过 ${r.skipped} 个目录链接` : ""}）`,
              );
            } else if (mode === "ftp") {
              const r = await api.ftpDownloadTree(sid, payload.path, localDir);
              onToast(
                "info",
                `目录下载完成：${payload.name}（${r.files} 个文件${r.skippedLinks ? `，跳过 ${r.skippedLinks} 个链接` : ""}${r.restFallbacks ? `，${r.restFallbacks} 个文件回退全量` : ""}）`,
              );
            } else {
              const msg = await api.downloadCompressed(sid, payload.path, localDir);
              onToast("info", msg || `目录下载完成：${payload.name}`);
            }
          } else {
            const local = (await dialog.save({ defaultPath: payload.name })) as string | null;
            if (!local) return;
            if (mode === "ftp") {
              // 本地已有同名文件时询问是否断点续传（REST 不可用会自动回退全量）。
              const info = await api.localPathInfo(local);
              let resume = true;
              if (info.exists && !info.isDir && info.size > 0) {
                const { ask } = await import("@tauri-apps/plugin-dialog");
                resume = await ask(
                  `本地已存在同名文件（${formatBytes(info.size)}），是否从断点续传？\n选择「否」将覆盖原文件。`,
                  { title: "FTP 断点续传", kind: "warning" },
                );
              }
              const out = await api.ftpDownloadResume(sid, payload.path, local, resume);
              if (out.restFallback) {
                onToast("info", `下载完成：${payload.name}（服务器不支持 REST，已回退全量）`);
              } else if (out.resumedFrom > 0) {
                onToast("info", `下载完成：${payload.name}（从 ${formatBytes(out.resumedFrom)} 续传）`);
              } else {
                onToast("info", `下载完成：${payload.name}`);
              }
              return;
            } else if (mode === "smb") {
              const r = await api.smbDownloadFile(sid, payload.path, local);
              onToast("info", `下载完成：${payload.name}（${formatBytes(r.bytes)}）`);
              return;
            } else {
              await api.startDownload(sid, payload.path, local);
            }
            onToast("info", `下载完成：${payload.name}`);
          }
        } catch (e) {
          onToast("error", `下载失败：${String(e)}`);
        }
      })();
    },
    [onToast],
  );

  // 批量关闭：按当前标签顺序计算要关闭的会话
  const closeOthers = (sid: number) => {
    sessions.filter((s) => s.sid !== sid).forEach((s) => onClose(s.sid));
  };
  const closeRight = (sid: number) => {
    const idx = sessions.findIndex((s) => s.sid === sid);
    // 找不到时绝不能 slice(0)：那会关掉全部标签（菜单打开期间标签可能已消失）。
    if (idx < 0) return;
    sessions.slice(idx + 1).forEach((s) => onClose(s.sid));
  };
  const closeAll = () => sessions.forEach((s) => onClose(s.sid));

  // ─── 嵌套分屏布局（按标签各存一份，结构按 profile 持久化）──────────────
  // 新会话入列时补一棵树：首个同 profile 标签优先恢复持久化模板，
  // 其余标签默认单窗格，避免第二个同名标签也被套成多窗格。
  useEffect(() => {
    setPaneTrees((cur) => {
      let next = cur;
      for (const s of sessions) {
        if (next[s.sid]) continue;
        const profileHasTree = Object.keys(next).some(
          (k) =>
            sessions.find((x) => x.sid === Number(k))?.profileId === s.profileId,
        );
        const tpl = profileHasTree ? null : loadPaneTemplate(s.profileId);
        next = {
          ...next,
          [s.sid]: tpl ? fromPaneTemplate(tpl, s.sid) : makeLeaf(s.sid),
        };
      }
      return next === cur ? cur : next;
    });
  }, [sessions]);

  // 会话关闭（撤销窗口结束后）：清掉对应的等待输入标记，避免长期运行累积。
  useEffect(() => {
    const ids = new Set(sessions.map((s) => s.sid));
    setWaitingInput((cur) => {
      const stale = Object.keys(cur).filter((k) => !ids.has(Number(k)));
      if (stale.length === 0) return cur;
      const next = { ...cur };
      for (const k of stale) delete next[Number(k)];
      return next;
    });
  }, [sessions]);

  // 会话关闭：清空其它标签树里引用它的窗格而保留布局。
  // 标签自己的树保持原样：关闭有 8 秒撤销窗口，撤销后要原样恢复。
  useEffect(() => {
    const ids = new Set(sessions.map((s) => s.sid));
    setPaneTrees((cur) => {
      let changed = false;
      const next: Record<number, PaneNode> = {};
      for (const [k, t] of Object.entries(cur)) {
        const key = Number(k);
        if (!ids.has(key)) {
          next[key] = t;
          continue;
        }
        const pruned = pruneSessions(t, ids);
        if (pruned !== t) changed = true;
        next[key] = pruned;
      }
      return changed ? next : cur;
    });
  }, [sessions]);

  // 撤销窗口（8s）结束后再真正丢弃已关闭标签的窗格树，避免长期运行累积；
  // 这里用 30s 留出余量，覆盖撤销后再次关闭等滞后路径。
  useEffect(() => {
    const timer = window.setTimeout(() => {
      const ids = new Set(sessions.map((s) => s.sid));
      setPaneTrees((cur) => {
        let changed = false;
        const next: Record<number, PaneNode> = {};
        for (const [k, t] of Object.entries(cur)) {
          if (ids.has(Number(k))) next[Number(k)] = t;
          else changed = true;
        }
        return changed ? next : cur;
      });
    }, 30_000);
    return () => window.clearTimeout(timer);
  }, [sessions]);

  // activePaneId 失效（初始化 / 关窗格）时回退到当前树的一个叶子。
  useEffect(() => {
    if (!activePaneId || !findPane(paneTree, activePaneId)) {
      setActivePaneId(firstLeafId(paneTree));
    }
  }, [paneTree, activePaneId, setActivePaneId]);

  // 结构变化后防抖写回 localStorage（拖分隔条会高频触发）。
  // 同一 profile 有多个标签时只保存第一个标签的树，避免后一个单窗格标签
  // 覆盖前一个的分屏布局（恢复时也只套给第一个标签）。
  useEffect(() => {
    const timer = window.setTimeout(() => {
      const savedProfiles = new Set<string>();
      for (const s of sessions) {
        if (!s.profileId || savedProfiles.has(s.profileId)) continue;
        savedProfiles.add(s.profileId);
        const tree = paneTrees[s.sid];
        if (tree) savePaneTemplate(s.profileId, tree);
      }
    }, 400);
    return () => window.clearTimeout(timer);
  }, [paneTrees, sessions]);

  // 分屏内聚焦只切换窗格焦点，不再切换活动标签：
  // 每个标签有自己的窗格树，若聚焦即切标签会把刚点的分屏整棵树换掉。
  const focusPane = (paneId: string, _sid: number | null) => {
    setActivePaneId(paneId);
  };
  const splitPane = (paneId: string, direction: PaneDirection) =>
    setPaneTree((t) => splitLeaf(t, paneId, direction));
  const closePane = (paneId: string) =>
    setPaneTree((t) => closeLeaf(t, paneId) ?? makeLeaf(activeSid));
  const assignSession = (paneId: string, sid: number | null) => {
    setPaneTree((t) => setLeafSession(t, paneId, sid));
  };

  // App 的命令面板 / 快捷键通过 ref 调用这些动作（始终使用最新树与焦点）。
  useImperativeHandle(
    ref,
    () => ({
      splitActivePane(direction) {
        splitPane(activePaneId ?? firstLeafId(paneTree), direction);
      },
      focusPaneDirection(dir) {
        const from = activePaneId ?? firstLeafId(paneTree);
        const target = findPaneInDirection(paneTree, from, dir);
        if (!target) return;
        const leaf = findPane(paneTree, target);
        focusPane(target, leaf?.kind === "leaf" ? leaf.sessionId : null);
      },
      toggleFiles() {
        setShowFiles((v) => !v);
      },
      setRightPanel(panel) {
        setRightPanel(panel);
      },
      resetPanes() {
        const next = makeLeaf(activeSid);
        setPaneTree(next);
        setActivePaneId(next.id);
      },
    }),
    [
      activePaneId,
      paneTree,
      activeSid,
      setShowFiles,
      setRightPanel,
      setPaneTree,
      setActivePaneId,
    ],
  );

  // 文件面板路径 / 视图按会话保存；首次进入给协议相关的默认路径。
  const fileMode: "sftp" | "local" | "ftp" | "smb" =
    active.proto === "FTP"
      ? "ftp"
      : active.proto === "SMB"
        ? "smb"
        : active.proto === "SSH"
          ? "sftp"
          : "local";
  const filePath =
    filePaths[activeSid] ??
    (fileMode === "local" ? DRIVES_PATH : fileMode === "sftp" ? "/" : "");
  const fileView = fileViews[activeSid] ?? "tree";
  // 传给 FilePanel 的回调必须稳定：loadFtp 等 effect 依赖它们的身份。
  const setActiveFilePath = useCallback(
    (p: string) => setFilePaths((cur) => ({ ...cur, [activeSid]: p })),
    [activeSid],
  );
  const setActiveFileView = useCallback(
    (v: "flat" | "tree") => setFileViews((cur) => ({ ...cur, [activeSid]: v })),
    [activeSid],
  );

  const renderLeaf = (
    sid: number | null,
    paneId: string,
    ownerTabSid: number,
  ) => {
    if (sid == null) return null;
    // 每个窗格只挂载自己映射的会话：所有标签的窗格树都常驻（见下方渲染），
    // 隐藏标签里的终端实例因此不会因切标签被卸载，缓冲/回滚得以保留。
    const shown = sessions.filter((x) => x.sid === sid);
    return (
      <>
        {shown.map((s) => {
          const gfx = s.proto === "RDP" || s.proto === "VNC";
          const isFtp = s.proto === "FTP";
          const isSmbFileOnlyLeaf = s.proto === "SMB" && !s.smbWmi;
          const isFileOnlyLeaf = isFtp || isSmbFileOnlyLeaf;
          // 可见/焦点由叶子所属标签决定，而不是叶子映射会话的 sid。
          const { tabVisible, active } = resolveLeafTabState(
            ownerTabSid,
            activeSid,
            paneId,
            activePaneId,
          );
          const leafFile = resolveLeafFileContext(s.sid, {
            activeSid,
            cwd,
            sftpKind,
            fileEntries,
            cwdBySid,
            sftpKinds,
            fileEntriesBySid,
          });
          const leafPath = filePaths[s.sid] ?? "";
          const leafView = fileViews[s.sid] ?? "tree";
          return (
            <div
              key={s.sid}
              className="flex min-h-0 flex-1 flex-col"
            >
              {gfx ? (
                <GraphicsView
                  sid={s.sid}
                  proto={s.proto}
                  active={active && !compact}
                  onToast={onToast}
                  detached={detached}
                />
              ) : isFileOnlyLeaf ? (
                <div className="flex min-h-0 flex-1 justify-center bg-bg/40 p-3">
                  <div className="flex min-h-0 w-full max-w-5xl flex-1 flex-col overflow-hidden rounded-xl border border-line/80 bg-panel/60 shadow-sm">
                    <FilePanel
                      sid={s.sid}
                      cwd={leafFile.cwd}
                      sftpKind={leafFile.sftpKind}
                      entries={leafFile.fileEntries}
                      status={fileStatus}
                      path={leafPath}
                      onPathChange={(next) =>
                        setFilePaths((cur) =>
                          cur[s.sid] === next ? cur : { ...cur, [s.sid]: next },
                        )
                      }
                      fileView={leafView}
                      onFileViewChange={(view) =>
                        setFileViews((cur) =>
                          cur[s.sid] === view ? cur : { ...cur, [s.sid]: view },
                        )
                      }
                      onToast={onToast}
                      onRemoteDownload={handleRemoteDrop}
                      mode={isFtp ? "ftp" : "smb"}
                      transferTasks={transferTasks}
                      centered
                    />
                  </div>
                </div>
              ) : (
                <TerminalView
                  sid={s.sid}
                  visible={tabVisible && !compact}
                  active={active && !compact}
                  reconnecting={!!reconnecting[s.sid]}
                  proto={s.proto}
                  fontSize={terminalSettings.fontSize}
                  scrollback={terminalSettings.scrollback}
                  themeId={terminalSettings.theme}
                  themeLight={themeLight}
                  fontFamily={terminalSettings.fontFamily ?? ""}
                  lineHeight={terminalSettings.lineHeight ?? 1.25}
                  cursorStyle={terminalSettings.cursorStyle ?? "block"}
                  confirmMultilinePaste={terminalSettings.confirmMultilinePaste ?? true}
                  onSilenceMultilinePaste={onSilenceMultilinePaste}
                  onToast={onToast}
                  prefill={detached}
                  onReconnect={() => onReconnect(s.sid)}
                  onPromptState={onPromptState}
                />
              )}
            </div>
          );
        })}
      </>
    );
  };

  // 标签状态：前端重连/错误优先，其次映射后端 SessionState。
  const tabState = (sid: number): TabState => {
    if (openingTab && sid === 0) return "connecting";
    if (reconnecting[sid]) return "reconnecting";
    if (sessionErrors[sid]) return "failed";
    const st = sessionStates[sid];
    if (st === "Connecting" || st === "Authenticating") return "connecting";
    if (st === "Failed") return "failed";
    if (st === "Suspended") return "reconnecting";
    if (st === "Disconnected" || st === "Disconnecting") return "disconnected";
    return "ready";
  };
  const tabStateLabel = (st: TabState): string =>
    st === "reconnecting"
      ? "重连中"
      : st === "connecting"
        ? "连接中"
        : st === "failed"
          ? "连接失败"
          : st === "disconnected"
            ? "已断开"
            : "就绪";

  return (
    <div className={compact ? "shrink-0" : "flex min-h-0 flex-1"}>
      {/* 左侧活动栏（连接管理视图下隐藏，标签栏常驻） */}
      {!compact && (
      <div className="flex w-[52px] shrink-0 flex-col items-center gap-1 border-r border-line/80 bg-panel/60 py-2.5">
        {detached ? (
          <div
            className="grid size-9 place-items-center rounded-xl text-onaccent shadow-[0_4px_14px_-4px_var(--color-accent)]"
            style={{
              background:
                "linear-gradient(135deg, color-mix(in srgb, var(--color-accent) 88%, #fff 12%), var(--color-accent))",
            }}
          >
            <AppLogo mono className="size-5" />
          </div>
        ) : (
          <button
            type="button"
            title="返回连接管理"
            onClick={onBackToConnections}
            className="grid size-9 place-items-center rounded-xl text-onaccent shadow-[0_4px_14px_-4px_var(--color-accent)] transition hover:brightness-110 active:scale-95"
            style={{
              background:
                "linear-gradient(135deg, color-mix(in srgb, var(--color-accent) 88%, #fff 12%), var(--color-accent))",
            }}
          >
            <AppLogo mono className="size-5" />
          </button>
        )}
        <div className="my-1.5 h-px w-6 bg-line/80" />
        {!openingTab && <>
        {canFiles && active.proto !== "FTP" && !(active.proto === "SMB" && !active.smbWmi) && (
          <SideIcon
            label="文件工作区"
            active={showFiles}
            onClick={() => setShowFiles((v) => !v)}
          >
            <BrandIcon name="folder" className="size-4" />
          </SideIcon>
        )}
        {canMonitor && (
          <SideIcon
            label="监控"
            active={rightPanel === "monitor"}
            onClick={() =>
              setRightPanel(rightPanel === "monitor" ? null : "monitor")
            }
          >
            <MonitorDot className="size-4" />
          </SideIcon>
        )}
        {active.proto === "SSH" && (
          <SideIcon
            label="端口转发"
            active={rightPanel === "forward"}
            onClick={() =>
              setRightPanel(rightPanel === "forward" ? null : "forward")
            }
          >
            <BrandIcon name="forward" className="size-4" />
          </SideIcon>
        )}
        <SideIcon
          label="传输"
          active={rightPanel === "transfers"}
          onClick={() =>
            setRightPanel(rightPanel === "transfers" ? null : "transfers")
          }
        >
          <BrandIcon name="transfer" className="size-4" />
        </SideIcon>
        <SideIcon
          label="AI 助手"
          active={rightPanel === "ai"}
          onClick={() => setRightPanel(rightPanel === "ai" ? null : "ai")}
        >
          <BrandIcon name="ai" className="size-4" />
        </SideIcon>
        </>}
        <div className="flex-1" />
        <SideIcon label="设置" active={false} onClick={onOpenSettings}>
          <BrandIcon name="settings" className="size-4" />
        </SideIcon>
      </div>
      )}

      <div className="flex min-w-0 flex-1 flex-col">
        {/* 标签栏只承载「会话」层：连接管理走右侧导航按钮，
            文件工作区 / 工具面板走左侧活动栏（P1-4 导航分层）。 */}
        <div className="flex h-[var(--dens-tabbar-h)] shrink-0 items-stretch gap-1 border-b border-line/80 bg-panel/50 px-2">
          {/* 终端标签：溢出时横向滚动，当前标签自动滚入视野 */}
          <div ref={tabStripRef} className="flex min-w-0 items-stretch gap-1 overflow-x-auto">
            {sessions.map((s) => (
              <TagItem
                key={s.sid}
                tabSid={s.sid}
                active={s.sid === activeSid && !compact}
                label={s.name}
                proto={s.proto}
                osKind={s.osKind}
                state={tabState(s.sid)}
                hasOutput={!!outputTabs?.[s.sid]}
                waiting={!!waitingInput[s.sid]}
                draggable
                onDragEnd={(e) => onTabDragEnd?.(s.sid, e.screenX, e.screenY)}
                onClick={() => {
                  onGoWorkspace();
                  onSwitch(s.sid);
                }}
                onDoubleClick={() => onBackToConnections()}
                onClose={() => onClose(s.sid)}
                onContextMenu={(e) => {
                  e.preventDefault();
                  setTagMenu({
                    x: e.clientX,
                    y: e.clientY,
                    kind: "session",
                    sid: s.sid,
                  });
                }}
              />
            ))}
            {opening.map((p) => (
              <button
                key={`opening-${p.id}`}
                type="button"
                data-opening-active={openingTab?.id === p.id && !compact}
                onClick={() => onFocusOpening(p.id)}
                className="my-[var(--dens-tag-my)] flex h-[var(--dens-tag-h)] max-w-52 shrink-0 items-center gap-1.5 rounded-lg border border-transparent px-2.5 text-xs text-txt2 hover:bg-raised/45 data-[opening-active=true]:border-linehi/65 data-[opening-active=true]:bg-raised data-[opening-active=true]:text-txt1"
              >
                <Loader2 className="size-3 shrink-0 animate-spin text-accent" aria-label="连接中" />
                <span className="truncate">{p.name}</span>
              </button>
            ))}
          </div>
          {!detached && (
          <button
            title="新建终端标签页（Ctrl+T）"
            onClick={() =>
              void api
                .newLocalSession()
                .catch((e) => onToast("error", `打开本地终端失败：${String(e)}`))
            }
            className="my-2 grid w-7 place-items-center rounded-lg text-txt3 transition hover:bg-raised hover:text-accent"
          >
            <Plus className="size-3.5" />
          </button>
          )}
          <div className="flex-1" />
          {/* 统一导航按钮：与视图互斥，始终固定在标签栏最右侧 */}
          <div className="my-2 w-px bg-line" />
          {compact ? (
            <button
              title="返回工作区（会话保持连接）"
              onClick={onGoWorkspace}
              className="my-2 flex shrink-0 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-2.5 text-2xs font-semibold text-txt1 transition hover:border-accent/50 hover:bg-raised hover:text-accent"
            >
              <MonitorDot className="size-3.5 text-accent" />
              返回工作区
            </button>
          ) : detached ? (
            <button
              title="把会话交回主窗口（关闭本窗口）"
              onClick={onReattach}
              className="my-2 flex shrink-0 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-2.5 text-2xs font-semibold text-txt1 transition hover:border-accent/50 hover:bg-raised hover:text-accent"
            >
              <ListTree className="size-3.5 text-accent" />
              交回主窗口
            </button>
          ) : (
            <button
              title="返回连接管理（会话保持连接）"
              onClick={onBackToConnections}
              className="my-2 flex shrink-0 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/60 px-2.5 text-2xs font-semibold text-txt1 transition hover:border-accent/50 hover:bg-raised hover:text-accent"
            >
              <ListTree className="size-3.5 text-accent" />
              返回连接管理
            </button>
          )}
        </div>

        {/* 返回连接管理期间保持已有终端及其输出订阅，避免切回来时重建所有窗格。 */}
        <div className={compact ? "hidden" : "flex min-h-0 flex-1"}>
          {openingTab && (
            <div className="shrink-0 border-r border-line/70 bg-panel/20 p-3 text-xs text-txt3" style={{ width: filePanelWidth }}>
              <div className="flex items-center gap-2 font-semibold text-txt2">
                <BrandIcon name="folder" className="size-4" />远程文件
              </div>
              <div className="mt-4">等待 SSH 连接…</div>
            </div>
          )}
          {!openingTab && showFiles &&
            canFiles &&
            active.proto !== "FTP" &&
            !(active.proto === "SMB" && !active.smbWmi) && (
            <>
              <FilePanel
                sid={activeSid}
                cwd={cwd}
                sftpKind={sftpKind}
                entries={fileEntries}
                status={fileStatus}
                path={filePath}
                onPathChange={setActiveFilePath}
                fileView={fileView}
                onFileViewChange={setActiveFileView}
                onToast={onToast}
                onRemoteDownload={handleRemoteDrop}
                mode={fileMode}
                transferTasks={transferTasks}
                width={filePanelWidth}
              />
              <div
                role="separator"
                aria-orientation="vertical"
                aria-label="调整文件面板宽度"
                title="左右拖动调整文件栏宽度 · 双击恢复默认"
                onMouseDown={startResizeFilePanel}
                onDoubleClick={() => {
                  setFilePanelWidth(272);
                  try {
                    localStorage.setItem("jsh:filePanelWidth", "272");
                  } catch {
                    // 忽略存储不可用
                  }
                }}
                className={`group relative z-20 -ml-[3px] w-1.5 shrink-0 cursor-col-resize select-none transition-colors ${
                  resizingFiles ? "bg-accent/70" : "hover:bg-accent/45"
                }`}
              />
            </>
          )}
          {/* 终端 / 图形：所有会话常驻挂载（切标签不丢缓冲）；同时作为“拖出下载”目标 */}
          <div
            className={`relative flex min-w-0 flex-1 flex-col border-r border-line transition-shadow ${
              mainDropActive ? "ring-2 ring-inset ring-accent bg-accent/5" : ""
            }`}
            onDragOver={(ev) => {
              if (dtTypes(ev.dataTransfer).includes(REMOTE_DRAG_MIME)) {
                ev.preventDefault();
                ev.dataTransfer.dropEffect = "copy";
                setMainDropActive(true);
              }
            }}
            onDragLeave={(ev) => {
              if (!ev.currentTarget.contains(ev.relatedTarget as Node | null)) {
                setMainDropActive(false);
              }
            }}
            onDrop={(ev) => {
              setMainDropActive(false);
              const raw = ev.dataTransfer.getData(REMOTE_DRAG_MIME);
              if (!raw) return;
              ev.preventDefault();
              const payload = parseDragPayload<RemoteDragPayload>(raw);
              // sid 必须匹配当前会话，避免串台。
              if (!payload || payload.sid !== activeSid) return;
              handleRemoteDrop(payload);
            }}
          >
            <div className="flex h-10 shrink-0 items-center gap-2 border-b border-line/60 bg-panel/45 px-3">
              <span className="grid size-6 shrink-0 place-items-center rounded-md bg-accentdim text-accent">
                <BrandIcon name="terminal" className="size-3.5" />
              </span>
              <span className="shrink-0 whitespace-nowrap text-xs font-semibold text-txt1">
                {isGraphics
                  ? "图形会话"
                  : active.proto === "FTP"
                    ? "FTP 文件"
                    : active.proto === "SMB" && !active.smbWmi
                      ? "SMB 文件"
                      : "终端"}
              </span>
              <span className="h-3.5 w-px shrink-0 bg-line/80" />
              <span
                className="shrink-0 whitespace-nowrap rounded-md px-1.5 py-0.5 font-mono text-2xs font-bold"
                style={{
                  color: protoIconMeta(active.proto).color,
                  background: `color-mix(in srgb, ${protoIconMeta(active.proto).color} 14%, transparent)`,
                }}
              >
                {active.proto}
              </span>
              <span className="truncate font-mono text-2xs text-txt2">
                {active.user}@{active.addr}
              </span>
              {authReport && (
                <span className="max-w-60 truncate rounded-md bg-raised px-1.5 py-0.5 text-2xs text-txt3">
                  auth: {authReport}
                </span>
              )}
              {tabState(activeSid) !== "ready" && (
                <span
                  className={`rounded-md px-1.5 py-0.5 text-2xs font-semibold ${
                    tabState(activeSid) === "failed"
                      ? "bg-danger/10 text-danger"
                      : tabState(activeSid) === "disconnected"
                        ? "bg-raised text-txt3"
                        : "bg-warn/10 text-warn"
                  }`}
                >
                  {tabStateLabel(tabState(activeSid))}
                </span>
              )}
              {waitingInput[activeSid] && (
                <span
                  className="flex items-center gap-1 rounded-md bg-warn/10 px-1.5 py-0.5 text-2xs font-semibold text-warn"
                  title="shell 通过 OSC 133 提示符标记报告正在等待输入"
                >
                  <span className="size-1.5 rounded-full bg-warn" />
                  等待输入
                </span>
              )}
              <div className="flex-1" />
              {!openingTab && <>
              {/* 分屏控制：单窗格时直接从顶栏拆分，告别双层标题栏 */}
              <div className="flex items-center rounded-lg border border-line/60 bg-bg/50 p-0.5">
                <button
                  type="button"
                  title="左右分屏"
                  className="grid size-6 place-items-center rounded-md text-txt3 transition hover:bg-raised hover:text-txt1"
                  onClick={() => splitPane(activePaneId ?? firstLeafId(paneTree), "horizontal")}
                >
                  <Columns2 className="size-3.5" />
                </button>
                <button
                  type="button"
                  title="上下分屏"
                  className="grid size-6 place-items-center rounded-md text-txt3 transition hover:bg-raised hover:text-txt1"
                  onClick={() => splitPane(activePaneId ?? firstLeafId(paneTree), "vertical")}
                >
                  <Rows2 className="size-3.5" />
                </button>
                {countLeaves(paneTree) > 1 && (
                  <button
                    type="button"
                    title="重置为单窗格布局"
                    className="grid size-6 place-items-center rounded-md text-accent transition hover:bg-raised"
                    onClick={() => {
                      const next = makeLeaf(activeSid);
                      setPaneTree(next);
                      setActivePaneId(next.id);
                    }}
                  >
                    <Maximize2 className="size-3.5" />
                  </button>
                )}
              </div>
              <div className="flex items-center rounded-lg border border-line/60 bg-bg/50 p-0.5">
                <button
                  type="button"
                  title="复制当前会话（同配置新开标签）"
                  className="grid size-6 place-items-center rounded-md text-txt3 transition hover:bg-raised hover:text-txt1"
                  onClick={() => onDuplicate(active)}
                >
                  <Copy className="size-3.5" />
                </button>
                <button
                  type="button"
                  title="复制 IP 地址"
                  className="grid size-6 place-items-center rounded-md text-txt3 transition hover:bg-raised hover:text-txt1"
                  onClick={() => copyIp(active.addr)}
                >
                  <Network className="size-3.5" />
                </button>
                {active.proto !== "FTP" && !(active.proto === "SMB" && !active.smbWmi) && (
                  <button
                    type="button"
                    title={
                      reconnecting[activeSid]
                        ? "正在重新连接…"
                        : "重新连接（原地重连：保留标签、终端缓冲与分屏）"
                    }
                    disabled={reconnecting[activeSid]}
                    className="grid size-6 place-items-center rounded-md text-txt3 transition hover:bg-raised hover:text-txt1 disabled:opacity-50"
                    onClick={() => onReconnect(activeSid)}
                  >
                    <BrandIcon
                      name="refresh"
                      className={`size-3.5 ${reconnecting[activeSid] ? "animate-spin" : ""}`}
                    />
                  </button>
                )}
              </div>
              {!isGraphics &&
                active.proto !== "FTP" &&
                !(active.proto === "SMB" && !active.smbWmi) && (
                  <>
                    <button
                      type="button"
                      title={
                        recordingEnabled
                          ? `关闭会话录像（文件在用户数据目录 sessions/；已录 ${recStatus?.bytes ?? 0} 字节）`
                          : "开启会话录像（默认关闭；含敏感输出，仅存本机）"
                      }
                      className={`inline-flex h-7 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-lg border px-2 text-2xs font-semibold transition ${
                        recordingEnabled
                          ? "border-danger/40 bg-danger/10 text-danger"
                          : "border-line/60 bg-bg/50 text-txt3 hover:bg-raised hover:text-txt1"
                      }`}
                      onClick={() => {
                        const next = !recordingEnabled;
                        setRecordingEnabled(next);
                        void api.setSessionRecording(next).then(() =>
                          onToast("info", next ? "会话录像已开启" : "会话录像已关闭"),
                        );
                      }}
                    >
                      <span
                        className={`size-1.5 rounded-full ${
                          recordingEnabled ? "animate-pulse bg-danger" : "bg-txt3/70"
                        }`}
                      />
                      <span>录像</span>
                    </button>
                    {recordingEnabled && recStatus?.active && (
                      <span
                        className="max-w-[200px] truncate text-2xs text-danger"
                        title={recStatus.path}
                      >
                        REC {recStatus.path}
                      </span>
                    )}
                  </>
                )}
              {proto === "SSH" && (
                <button
                  type="button"
                  title={
                    agentForwarding
                      ? "SSH Agent 转发已开启（需本机 ssh-agent；关闭以提升安全性）"
                      : "开启 SSH Agent 转发（默认关闭，需本机 ssh-agent，对新建连接生效）"
                  }
                  className={`inline-flex h-7 shrink-0 items-center gap-1 whitespace-nowrap rounded-lg border px-2 text-2xs font-semibold transition ${
                    agentForwarding
                      ? "border-ok/40 bg-ok/10 text-ok"
                      : "border-line/60 bg-bg/50 text-txt3 hover:bg-raised hover:text-txt1"
                  }`}
                  onClick={() => {
                    const next = !agentForwarding;
                    setAgentForwarding(next);
                    void api.setAgentForwarding(next).then(() =>
                      onToast(
                        "info",
                        next ? "Agent 转发已开启（对新建连接生效）" : "Agent 转发已关闭",
                      ),
                    );
                  }}
                >
                  Agent转发 {agentForwarding ? "开" : "关"}
                </button>
              )}
              {!isGraphics &&
                active.proto !== "FTP" &&
                !(active.proto === "SMB" && !active.smbWmi) &&
                onChangeTermTheme && (() => {
                  const resolved = resolveTermTheme(terminalSettings.theme, themeLight);
                  const isAuto = terminalSettings.theme === AUTO_TERM_THEME_ID;
                  const quickBgSwatches = [
                    { id: "warm-paper", label: "暖纸", bg: "#f6f1e7", fg: "#3b352c" },
                    { id: "sage-light", label: "豆沙绿", bg: "#edf3ee", fg: "#2a3830" },
                    { id: "soft-daylight", label: "柔白", bg: "#f2f4f7", fg: "#2d3540" },
                    { id: "soft-slate", label: "青灰", bg: "#1c222b", fg: "#cbd5e1" },
                    { id: "forest-night", label: "松林", bg: "#1d2622", fg: "#cfd9cf" },
                    { id: "warm-espresso", label: "暖咖", bg: "#241f1c", fg: "#dad2c8" },
                    { id: "twilight-blue", label: "暮蓝", bg: "#1b2333", fg: "#cdd7e6" },
                    { id: "joker-dark", label: "深黑", bg: "#0a0e13", fg: "#d8e2ec" },
                  ] as const;
                  const softIds = new Set([
                    "soft-slate",
                    "forest-night",
                    "warm-espresso",
                    "twilight-blue",
                    "warm-paper",
                    "sage-light",
                    "soft-daylight",
                  ]);
                  const hiIds = new Set(["high-contrast-dark", "high-contrast-light", "cyber-vivid"]);
                  const softThemes = TERM_THEMES.filter((t) => softIds.has(t.id));
                  const otherDark = TERM_THEMES.filter((t) => t.dark && !softIds.has(t.id) && !hiIds.has(t.id));
                  const otherLight = TERM_THEMES.filter((t) => !t.dark && !softIds.has(t.id) && !hiIds.has(t.id));
                  const hiThemes = TERM_THEMES.filter((t) => hiIds.has(t.id));
                  const renderThemeRow = (t: (typeof TERM_THEMES)[number]) => {
                    const selected = !isAuto && terminalSettings.theme === t.id;
                    return (
                      <button
                        key={t.id}
                        type="button"
                        onClick={() => {
                          onChangeTermTheme(t.id);
                          setTermThemeMenuOpen(false);
                        }}
                        className={`flex w-full items-center gap-2 rounded-lg px-2 py-1.5 text-left text-2xs transition ${
                          selected
                            ? "bg-accentdim font-semibold text-accent"
                            : "text-txt2 hover:bg-raised hover:text-txt1"
                        }`}
                      >
                        <span
                          className="flex h-4 w-7 shrink-0 items-center justify-center gap-0.5 rounded border border-line/70 px-0.5"
                          style={{ background: t.colors.bg }}
                        >
                          <span className="size-1.5 rounded-full" style={{ background: t.colors.blue }} />
                          <span className="size-1.5 rounded-full" style={{ background: t.colors.green }} />
                          <span className="size-1.5 rounded-full" style={{ background: t.colors.red }} />
                        </span>
                        <span className="min-w-0 flex-1 truncate">{t.name}</span>
                        {selected && <Check className="size-3 shrink-0 text-accent" />}
                      </button>
                    );
                  };
                  return (
                    <div ref={termThemeMenuRef} className="relative">
                      <button
                        type="button"
                        title="切换终端底色与配色方案（支持护眼非黑底色与跟随界面明暗）"
                        className={`inline-flex h-7 shrink-0 items-center gap-1.5 rounded-lg border px-2 text-2xs transition ${
                          termThemeMenuOpen
                            ? "border-accent/60 bg-accentdim text-accent"
                            : "border-line/60 bg-bg/50 text-txt2 hover:border-accent/50 hover:bg-raised hover:text-txt1"
                        }`}
                        onClick={() => setTermThemeMenuOpen((v) => !v)}
                      >
                        <span
                          className="size-2.5 rounded-full border border-linehi/80"
                          style={{ background: resolved.colors.bg, boxShadow: `inset 0 0 0 1px ${resolved.colors.cursor}` }}
                        />
                        <Palette className="size-3 text-txt3" />
                        <span>{isAuto ? "跟随主题" : "配色"}</span>
                      </button>
                      {termThemeMenuOpen && (
                        <div className="animate-jsh-pop absolute right-0 top-9 z-40 flex max-h-[440px] w-72 flex-col overflow-hidden rounded-xl border border-linehi/80 bg-panel/96 p-2.5 shadow-2xl backdrop-blur-md">
                          <button
                            type="button"
                            onClick={() => {
                              onChangeTermTheme(AUTO_TERM_THEME_ID);
                              setTermThemeMenuOpen(false);
                            }}
                            className={`mb-2 flex w-full shrink-0 items-center justify-between gap-2 rounded-lg border px-2.5 py-2 text-left transition ${
                              isAuto
                                ? "border-accent bg-accentdim/60 text-accent"
                                : "border-line/80 bg-input/70 text-txt2 hover:border-linehi hover:text-txt1"
                            }`}
                          >
                            <div className="min-w-0">
                              <div className="text-2xs font-semibold leading-snug">跟随界面主题（护眼联动）</div>
                              <div className="mt-0.5 text-[10px] leading-snug text-txt3">
                                浅色→暖纸米白 · 深色→护眼青灰
                              </div>
                            </div>
                            {isAuto ? (
                              <span className="flex shrink-0 items-center gap-0.5 rounded-md bg-accent/18 px-1.5 py-0.5 text-[10px] font-semibold text-accent">
                                <Check className="size-3" />
                                已启用
                              </span>
                            ) : (
                              <span className="shrink-0 rounded-md border border-linehi/60 bg-raised/75 px-1.5 py-0.5 text-[10px] font-medium text-txt3">
                                自动
                              </span>
                            )}
                          </button>
                          <div className="mb-2 shrink-0">
                            <div className="mb-1 px-0.5 text-[10px] font-semibold text-txt3">护眼底色快选</div>
                            <div className="grid grid-cols-4 gap-1.5">
                              {quickBgSwatches.map((sw) => {
                                const activeSw = !isAuto && terminalSettings.theme === sw.id;
                                return (
                                  <button
                                    key={sw.id}
                                    type="button"
                                    onClick={() => {
                                      onChangeTermTheme(sw.id);
                                      setTermThemeMenuOpen(false);
                                    }}
                                    className={`flex h-7 items-center justify-center rounded-lg border text-[10px] font-medium transition ${
                                      activeSw
                                        ? "border-accent ring-1 ring-accent"
                                        : "border-line/80 hover:border-linehi"
                                    }`}
                                    style={{ background: sw.bg, color: sw.fg }}
                                  >
                                    {sw.label}
                                  </button>
                                );
                              })}
                            </div>
                          </div>
                          <div className="flex min-h-0 flex-1 flex-col gap-0.5 overflow-y-auto border-t border-line/60 pt-1.5 pr-0.5">
                            <div className="px-1 pt-0.5 text-[10px] font-semibold text-txt3">护眼柔和（推荐）</div>
                            {softThemes.map(renderThemeRow)}
                            <div className="px-1 pt-1.5 text-[10px] font-semibold text-txt3">深色经典</div>
                            {otherDark.map(renderThemeRow)}
                            <div className="px-1 pt-1.5 text-[10px] font-semibold text-txt3">浅色经典</div>
                            {otherLight.map(renderThemeRow)}
                            <div className="px-1 pt-1.5 text-[10px] font-semibold text-txt3">高对比 / 鲜彩</div>
                            {hiThemes.map(renderThemeRow)}
                          </div>
                        </div>
                      )}
                    </div>
                  );
                })()}
              {!isGraphics &&
                active.proto !== "FTP" &&
                !(active.proto === "SMB" && !active.smbWmi) && (
                <button
                  type="button"
                  title="搜索终端内容 (Ctrl+F)"
                  className="inline-flex h-7 shrink-0 items-center gap-1.5 rounded-lg border border-line/60 bg-bg/50 px-2 text-2xs text-txt2 transition hover:border-accent/50 hover:bg-raised hover:text-txt1"
                  onClick={() =>
                    window.dispatchEvent(
                      new CustomEvent("jsh:term-search", { detail: { sid: activeSid } }),
                    )
                  }
                >
                  <Search className="size-3 text-txt3" />
                  <span>搜索</span>
                  <kbd className="rounded bg-input px-1 py-px font-mono text-[10px] text-txt3">
                    Ctrl+F
                  </kbd>
                </button>
              )}
              </>}
            </div>
            {/* 会话级状态/错误内联横幅：重连/断联/失败均保留标签与终端缓冲，可重试 / 编辑连接 / 关闭。 */}
            {sessionErrors[activeSid] && (() => {
              const st = tabState(activeSid);
              const isReconnectingBanner = st === "connecting";
              const isDisconnectedBanner = st === "disconnected";
              return (
                <div
                  className={`flex shrink-0 items-start gap-2 border-b px-3 py-1.5 text-2xs text-txt1 ${
                    isReconnectingBanner
                      ? "border-warn/30 bg-warn/10"
                      : isDisconnectedBanner
                        ? "border-linehi/60 bg-raised/70"
                        : "border-danger/30 bg-danger/10"
                  }`}
                >
                  <Mascot
                    state={isReconnectingBanner ? "thinking" : "confused"}
                    tone={themeLight ? "light" : "dark"}
                    size={40}
                    className="mt-0.5 shrink-0"
                  />
                  <div className="min-w-0 flex-1">
                    <div
                      className={`font-semibold ${
                        isReconnectingBanner
                          ? "text-warn"
                          : isDisconnectedBanner
                            ? "text-txt1"
                            : "text-danger"
                      }`}
                    >
                      会话「{active.name}」
                      {isReconnectingBanner
                        ? "正在自动重连…"
                        : isDisconnectedBanner
                          ? tabStateLabel("disconnected")
                          : tabStateLabel("failed")}
                    </div>
                    <div className="break-all text-2xs leading-relaxed text-txt2">
                      {sessionErrors[activeSid]}
                    </div>
                  </div>
                  <button
                    className="h-6 shrink-0 rounded-md bg-accent px-2 text-2xs font-semibold text-onaccent hover:brightness-110"
                    onClick={() => onReconnect(activeSid)}
                  >
                    {isReconnectingBanner ? "立即重试" : isDisconnectedBanner ? "重连" : "重试"}
                  </button>
                  <button
                    className="h-6 shrink-0 rounded-md border border-line bg-raised px-2 text-2xs text-txt1 hover:border-accent/50 hover:text-accent"
                    onClick={() => onEditProfile(active.profileId)}
                  >
                    编辑连接
                  </button>
                  <button
                    className="h-6 shrink-0 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 hover:border-danger/50 hover:text-danger"
                    onClick={() => onClose(activeSid)}
                  >
                    关闭
                  </button>
                  <button
                    className="grid size-6 shrink-0 place-items-center rounded-md text-txt3 hover:bg-raised hover:text-txt1"
                    title="忽略提示（保留标签）"
                    onClick={() => onDismissSessionError(activeSid)}
                  >
                    <X className="size-3" />
                  </button>
                </div>
              );
            })()}
            {/* 每个标签一棵窗格树，全部常驻挂载（非活动标签 display:none）：
                切标签只切可见性，终端实例不卸载，缓冲/回滚不丢。
                外层留出呼吸边距并用圆角卡片包裹，深浅主题下都呈现柔和精致的终端画布。 */}
            <div className="relative flex min-h-0 flex-1 flex-col bg-bg/40 p-2">
              <div className="relative flex min-h-0 flex-1 flex-col overflow-hidden rounded-xl border border-line/80 shadow-[0_8px_28px_-14px_rgba(0,0,0,0.45)]">
                {openingTab && (
                  <div role="status" className="flex flex-1 items-start gap-2 bg-termbg p-4 font-mono text-xs text-txt2">
                    <Loader2 className="size-4 shrink-0 animate-spin text-accent" />
                    <span>正在连接 {openingTab.address}…</span>
                  </div>
                )}
                {sessions.map((s) => {
                  const tree = paneTrees[s.sid];
                  if (!tree) return null; // ensure effect 会在下一帧补齐
                  const isCurrent = s.sid === activeSid;
                  return (
                    <div
                      key={s.sid}
                      className="min-h-0 flex-1 flex-col"
                      style={{ display: isCurrent ? "flex" : "none" }}
                    >
                      <SplitView
                        tree={tree}
                        sessions={sessions}
                        activePaneId={
                          isCurrent ? activePaneId : (activePanes[s.sid] ?? null)
                        }
                        onFocusPane={focusPane}
                        onSplitPane={splitPane}
                        onClosePane={closePane}
                        onRatioChange={(splitId, ratio) =>
                          setPaneTrees((cur) => ({
                            ...cur,
                            [s.sid]: setSplitRatio(cur[s.sid] ?? tree, splitId, ratio),
                          }))
                        }
                        onAssignSession={assignSession}
                        renderLeaf={(leafSid, paneId) =>
                          renderLeaf(leafSid, paneId, s.sid)
                        }
                      />
                    </div>
                  );
                })}
              </div>
            </div>
          </div>
          {/* 右侧面板 */}
          {rightPanel && (
            <div className="flex w-[320px] shrink-0 flex-col gap-2 overflow-y-auto border-l border-line/60 bg-bg/60 p-2.5">
              {/* 面板标签已并入活动栏：这里保留标题与收起入口。 */}
              <div className="flex h-5 shrink-0 items-center gap-1.5 px-0.5">
                <span className="text-2xs font-semibold text-txt2">
                  {rightPanel === "monitor"
                    ? "监控"
                    : rightPanel === "ai"
                      ? "AI 助手"
                      : rightPanel === "transfers"
                        ? "传输"
                        : "端口转发"}
                </span>
                <div className="flex-1" />
                <button
                  title="收起面板"
                  className="grid size-5 place-items-center rounded text-txt3 hover:bg-raised hover:text-txt1"
                  onClick={() => setRightPanel(null)}
                >
                  <BrandIcon name="close" className="size-3" />
                </button>
              </div>
              {rightPanel === "monitor" && canMonitor && (
                <MonitorPanel metrics={metrics} addr={active.addr} proto={proto} />
              )}
              {rightPanel === "forward" && proto === "SSH" && (
                <ForwardCard sid={activeSid} onToast={onToast} />
              )}
              {rightPanel === "transfers" && (
                <TransfersPanel
                  tasks={transferTasks}
                  onAction={onTransferAction}
                  onRefresh={onTransferRefresh}
                />
              )}
              {rightPanel === "ai" && (
                <AiCard
                  aiItems={aiItems}
                  aiBusy={aiBusy}
                  onAiStarted={onAiStarted}
                  onReset={onAiTextReset}
                  sid={activeSid}
                  draft={aiDraftFor(aiDrafts, activeSid)}
                  updateDraft={updateAiDraft}
                  onToast={onToast}
                  tone={themeLight ? "light" : "dark"}
                />
              )}
            </div>
          )}
        </div>

      </div>

      {/* 标签右键菜单 */}
      {tagMenu && (
        <ContextMenu
          x={tagMenu.x}
          y={tagMenu.y}
          onClose={() => setTagMenu(null)}
          items={
            tagMenu.kind === "session"
              ? [
                  { label: "关闭", onClick: () => onClose(tagMenu.sid!) },
                  {
                    label: "关闭其他",
                    onClick: () => closeOthers(tagMenu.sid!),
                  },
                  {
                    label: "关闭右侧标签",
                    onClick: () => closeRight(tagMenu.sid!),
                  },
                  ...(detached
                    ? []
                    : [
                        {
                          label: "在新窗口中打开",
                          onClick: () => onDetach?.(tagMenu.sid!),
                        },
                      ]),
                  {
                    label: "关闭全部",
                    onClick: closeAll,
                    danger: true,
                  },
                  {
                    label: "复制IP地址",
                    onClick: () =>
                      copyIp(
                        sessions.find((s) => s.sid === tagMenu.sid)?.addr ??
                          active.addr,
                      ),
                  },
                  {
                    label: "新建终端标签页",
                    onClick: () =>
                      void api
                        .newLocalSession()
                        .catch((e) =>
                          onToast("error", `打开本地终端失败：${String(e)}`),
                        ),
                  },
                  {
                    label: recordingEnabled ? "关闭会话录像" : "开启会话录像（默认关闭）",
                    onClick: () => {
                      const next = !recordingEnabled;
                      setRecordingEnabled(next);
                      void api.setSessionRecording(next);
                    },
                  },
                  {
                    label: "查看会话录像状态",
                    onClick: () => {
                      void api.getSessionRecording(tagMenu.sid!).then((s) => {
                        onToast(
                          "info",
                          !s.enabled
                            ? "会话录像未开启"
                            : s.active
                              ? `录像中：${s.path}（已录 ${s.bytes} 字节）`
                              : "录像已开启，等待终端输出",
                        );
                      });
                    },
                  },
                ]
              : tagMenu.kind === "files"
                ? [
                    { label: "关闭文件工作区", onClick: () => setShowFiles(false) },
                    {
                      label: "复制IP地址",
                      onClick: () => copyIp(active.addr),
                    },
                  ]
                : [
                    {
                      label: "关闭面板",
                      onClick: () => setRightPanel(null),
                    },
                    ...(canMonitor
                      ? [
                          {
                            label: "切换为监控",
                            onClick: () => setRightPanel("monitor" as const),
                          },
                        ]
                      : []),
                    {
                      label: "切换为 AI 助手",
                      onClick: () => setRightPanel("ai"),
                    },
                    ...(proto === "SSH"
                      ? [
                          {
                            label: "切换为端口转发",
                            onClick: () => setRightPanel("forward" as const),
                          },
                        ]
                      : []),
                  ]
          }
        />
      )}
    </div>
  );
});

export default WorkspacePage;

/** 标签项（带关闭 × + 右键） */
function TagItem({
  active,
  label,
  proto,
  osKind,
  state,
  hasOutput,
  waiting,
  tabSid,
  onClick,
  onDoubleClick,
  onClose,
  hideClose,
  onContextMenu,
  draggable = false,
  onDragEnd,
}: {
  active: boolean;
  label: string;
  proto: string;
  osKind?: string;
  /** 会话状态徽标（连接中 / 重连中 / 失败）；文件与面板标签不传。 */
  state?: "connecting" | "ready" | "reconnecting" | "failed" | "disconnected";
  /** 后台有新输出（未查看）。 */
  hasOutput?: boolean;
  /** shell 通过 OSC 133 明确报告正在等待输入（没有信号时恒为 false）。 */
  waiting?: boolean;
  /** 会话 sid：用于标签溢出时把当前标签滚入视野。 */
  tabSid?: number;
  onClick: () => void;
  onDoubleClick?: () => void;
  onClose: () => void;
  hideClose?: boolean;
  onContextMenu: (e: React.MouseEvent) => void;
  /** 可拖拽（仅真实会话标签；拖出窗口=拆分，拖到其它窗口=合并）。 */
  draggable?: boolean;
  onDragEnd?: (e: React.DragEvent<HTMLDivElement>) => void;
}) {
  const meta = protoIconMeta(proto);
  const ProtoIcon = meta.icon;
  return (
    <div
      data-tab-sid={tabSid}
      onContextMenu={onContextMenu}
      onDoubleClick={onDoubleClick}
      draggable={draggable}
      onDragStart={(e) => {
        if (!draggable) return;
        e.dataTransfer.effectAllowed = "move";
        e.dataTransfer.setData("text/plain", label);
      }}
      onDragEnd={onDragEnd}
      title={onDoubleClick ? "单击打开 · 双击返回连接管理" : undefined}
      className={`group relative my-[var(--dens-tag-my)] flex h-[var(--dens-tag-h)] max-w-52 shrink-0 cursor-pointer items-center gap-1.5 rounded-lg border px-2.5 transition-all ${
        active
          ? "border-linehi/65 bg-raised/95 text-txt1 shadow-[inset_0_1px_0_rgba(255,255,255,0.06),0_2px_8px_rgba(0,0,0,0.22)]"
          : "border-transparent text-txt2 hover:border-line/50 hover:bg-raised/45 hover:text-txt1"
      }`}
      onClick={onClick}
    >
      {active && (
        <span className="absolute inset-x-3 -bottom-1 h-[2px] rounded-full bg-accent shadow-[0_0_8px_var(--color-accent)]" />
      )}
      <ProtoIcon
        className="size-3 shrink-0"
        style={{ color: protoIconColor(proto) }}
      />
      {/* FILE/PANEL 是虚拟标签，没有主机 OS；其余标签在协议图标旁并列 OS 图标。 */}
      {proto !== "FILE" && proto !== "PANEL" && (
        <OsIcon kind={osKind} className="size-3" />
      )}
      <span className="truncate text-xs font-medium">{label}</span>
      {state === "connecting" || state === "reconnecting" ? (
        <Loader2
          className="size-3 shrink-0 animate-spin text-warn"
          aria-label={state === "reconnecting" ? "重连中" : "连接中"}
        />
      ) : state === "failed" ? (
        <AlertCircle className="size-3 shrink-0 text-danger" aria-label="连接失败" />
      ) : state === "disconnected" ? (
        <Unplug className="size-3 shrink-0 text-txt3" aria-label="已断开" />
      ) : null}
      {hasOutput && (
        <span
          className="size-1.5 shrink-0 rounded-full bg-accent"
          title="后台有新输出"
          aria-label="后台有新输出"
        />
      )}
      {waiting && (
        <span
          className="size-1.5 shrink-0 rounded-full bg-warn"
          title="等待输入（OSC 133 提示符标记）"
          aria-label="等待输入"
        />
      )}
      {!hideClose && (
        <button
          title="关闭（Ctrl+Shift+W）"
          className={`ml-0.5 grid size-4 shrink-0 place-items-center rounded text-txt3 transition hover:bg-line hover:text-danger group-hover:opacity-100 ${
            active ? "opacity-70" : "opacity-0"
          }`}
          onClick={(e) => {
            e.stopPropagation();
            onClose();
          }}
        >
          <X className="size-3" />
        </button>
      )}
    </div>
  );
}


// ─── 终端（xterm.js；实例按会话保活）────────────────────────────────────

// 关闭标签有 8 秒撤销窗口：组件卸载时按 sid 暂存最后的终端画面，
// 同一 sid 重新挂载（撤销关闭）时写回，缓冲仍可读。上限 50 条防止长期运行泄漏。
const terminalSnapshots = new Map<number, string>();
function rememberTerminalSnapshot(sid: number, text: string): void {
  if (!text) return;
  terminalSnapshots.delete(sid);
  terminalSnapshots.set(sid, text);
  while (terminalSnapshots.size > 50) {
    const oldest = terminalSnapshots.keys().next().value;
    if (oldest === undefined) break;
    terminalSnapshots.delete(oldest);
  }
}

const inputCls =
  "w-full rounded-md border border-line bg-input px-2.5 text-xs outline-none placeholder:text-txt3 focus:border-accent";

/** 右侧图标条按钮 */
function SideIcon({
  label,
  active,
  onClick,
  children,
}: {
  label: string;
  active: boolean;
  onClick: () => void;
  children: React.ReactNode;
}) {
  return (
    <button
      title={label}
      onClick={onClick}
      className={`relative grid size-9 place-items-center rounded-xl transition ${
        active
          ? "bg-accentdim text-accent"
          : "text-txt3 hover:bg-raised/70 hover:text-txt1"
      }`}
    >
      {children}
      {active && (
        <span className="absolute -left-2 top-1/2 h-5 w-[2px] -translate-y-1/2 rounded-r bg-accent" />
      )}
    </button>
  );
}


function TerminalView({
  sid,
  reconnecting,
  visible,
  active = true,
  proto,
  fontSize,
  scrollback,
  themeId,
  themeLight = false,
  fontFamily,
  lineHeight,
  cursorStyle,
  confirmMultilinePaste = true,
  onSilenceMultilinePaste,
  onToast,
  onReconnect,
  prefill,
  onPromptState,
}: {
  sid: number;
  reconnecting: boolean;
  /** 是否参与布局显示（同一标签内所有分屏窗格均为 true）。 */
  visible: boolean;
  /** 是否是当前窗口/标签/窗格中拥有焦点的那个终端。 */
  active?: boolean;
  /** 会话协议：SSH 显示「服务端修改」入口，其他协议隐藏。 */
  proto: string;
  fontSize: number;
  scrollback: number;
  themeId: string;
  themeLight?: boolean;
  /** 空串 = 默认等宽栈（DEFAULT_TERM_FONT）。 */
  fontFamily: string;
  lineHeight: number;
  cursorStyle: "block" | "bar" | "underline";
  /** 粘贴包含换行的多行命令前是否弹确认提示（false 时静默直接粘贴）。 */
  confirmMultilinePaste?: boolean;
  /** 用户在确认框勾选「以后不再提示」时持久化静默设置。 */
  onSilenceMultilinePaste?: () => void;
  onToast: (kind: "error" | "info", text: string) => void;
  onReconnect?: () => void;
  /** 拆分窗口移动标签：挂载时从后端恢复历史画面。 */
  prefill?: boolean;
  /** OSC 133 提示符标记驱动的「等待输入」状态（回调给标签/面板展示）。 */
  onPromptState?: (sid: number, waiting: boolean) => void;
}) {
  const containerRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<any>(null);
  // toast 回调走 ref，避免被 term:out 监听的异步闭包捕获成旧值。
  const onToastRef = useRef(onToast);
  onToastRef.current = onToast;
  // UI 层去重：同一会话同一命令只提示一次（ref Set，跨 effect 重跑仍保留）。
  const zmodemNotifiedRef = useRef<Set<ZmodemSignal>>(new Set());
  const visibleRef = useRef(visible);
  visibleRef.current = visible;
  const activeRef = useRef(active);
  activeRef.current = active;
  const confirmMultilinePasteRef = useRef(confirmMultilinePaste);
  confirmMultilinePasteRef.current = confirmMultilinePaste;
  const onSilenceMultilinePasteRef = useRef(onSilenceMultilinePaste);
  onSilenceMultilinePasteRef.current = onSilenceMultilinePaste;
  const [termCtx, setTermCtx] = useState<{ x: number; y: number } | null>(null);
  // 多行粘贴二次确认：防止误贴含换行的脚本/多条命令直接执行；支持勾选静默。
  const [pendingPaste, setPendingPaste] = useState<{
    text: string;
    lines: number;
  } | null>(null);
  const [silenceFuturePaste, setSilenceFuturePaste] = useState(false);
  // SSH 服务端修改弹框（登录审计面：pam_lastlog / auditd 排除）。
  const [serverModOpen, setServerModOpen] = useState(false);
  const fitRef = useRef<any>(null);
  const searchRef = useRef<any>(null);
  const [showSearch, setShowSearch] = useState(false);
  const [searchText, setSearchText] = useState("");
  // font 是「设置值 + 本地 Ctrl+滚轮/快捷键缩放」的合成结果；设置里的 fontSize prop
  // 变化时必须同步，否则已存在的终端不会热更新字号。
  const [font, setFont] = useState(fontSize);
  useEffect(() => {
    setFont(fontSize);
  }, [fontSize]);
  // 等待输入：仅由 OSC 133;B（prompt 结束、可以输入）点亮，133;C/D 熄灭。
  const [waitingInput, setWaitingInput] = useState(false);
  const waitingInputRef = useRef(false);
  // 终端选区状态：用于底部轻量浮动操作条（显示选中统计 + 一键复制/清除）。
  const [selectionInfo, setSelectionInfo] = useState<{
    text: string;
    lines: number;
    chars: number;
  } | null>(null);
  const onPromptStateRef = useRef(onPromptState);
  onPromptStateRef.current = onPromptState;
  const fontSizeRef = useRef(fontSize);
  fontSizeRef.current = fontSize;
  // 动态 import 完成前 prop 可能已变化，创建 Terminal 时取最新值而不是旧闭包。
  const settingsRef = useRef({
    fontSize,
    scrollback,
    themeId,
    themeLight,
    fontFamily,
    lineHeight,
    cursorStyle,
  });
  settingsRef.current = {
    fontSize,
    scrollback,
    themeId,
    themeLight,
    fontFamily,
    lineHeight,
    cursorStyle,
  };
  /** 行高/字体/光标样式的统一钳制：非法设置值不能把终端渲染搞坏。 */
  const termLineHeight = Math.min(2, Math.max(1, Number(lineHeight) || 1.25));
  const termFontFamily = fontFamily.trim() || DEFAULT_TERM_FONT;
  const termCursorStyle: "block" | "bar" | "underline" =
    cursorStyle === "bar" || cursorStyle === "underline" ? cursorStyle : "block";

  const sentSize = useRef<{ cols: number; rows: number } | null>(null);
  const doFit = useCallback(() => {
    if (!visibleRef.current || !containerRef.current?.clientWidth) return;
    try {
      fitRef.current?.fit();
      const t = termRef.current;
      if (t && t.cols > 0 && t.rows > 0) {
        if (sentSize.current?.cols === t.cols && sentSize.current?.rows === t.rows) return;
        const size = { cols: t.cols, rows: t.rows };
        sentSize.current = size;
        void api.resizeTerminal(sid, size.cols, size.rows).catch(() => {
          if (sentSize.current === size) sentSize.current = null;
        });
      }
    } catch {
      /* 容器未就绪（隐藏态） */
    }
  }, [sid]);

  // 关闭搜索框必须把焦点交还终端，否则 Esc/X 之后键盘事件落在已卸载的输入框上，
  // 用户需要再点一次终端才能继续输入。
  const closeSearch = useCallback(() => {
    setShowSearch(false);
    requestAnimationFrame(() => termRef.current?.focus());
  }, []);

  /** 复制终端选中文本：空选区不覆盖剪贴板；Tauri 下优先走原生剪贴板接口。 */
  const copyTerminalText = useCallback((text: string) => {
    if (!text) return;
    if (isTauri) {
      void api
        .clipboardWriteText(text)
        .catch(() => navigator.clipboard.writeText(text).catch(() => {}));
    } else {
      void navigator.clipboard.writeText(text).catch(() => {});
    }
  }, []);

  /** 读取系统剪贴板文本：Tauri 下优先走 Rust 原生剪贴板（不受 WebView 权限限制）。 */
  const readTerminalClipboard = useCallback(async (): Promise<string> => {
    if (isTauri) {
      try {
        const text = await api.clipboardReadText();
        if (text != null) return text;
      } catch {
        // 失败时退回 Web Clipboard API
      }
    }
    return navigator.clipboard.readText().catch(() => "");
  }, []);

  /** 统一粘贴入口：含换行且未静默时弹出多行确认，防止误贴脚本立即执行。 */
  const requestPaste = useCallback((text: string) => {
    if (!text) return;
    if (confirmMultilinePasteRef.current && /[\r\n]/.test(text)) {
      const normalized = text.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
      const lines = normalized.split("\n").length;
      setSilenceFuturePaste(false);
      setPendingPaste({ text, lines });
      return;
    }
    termRef.current?.paste(text);
  }, []);

  const pasteFromClipboard = useCallback(async () => {
    const text = await readTerminalClipboard();
    if (text) requestPaste(text);
  }, [readTerminalClipboard, requestPaste]);

  const cancelPendingPaste = useCallback(() => {
    setPendingPaste(null);
    setSilenceFuturePaste(false);
    requestAnimationFrame(() => termRef.current?.focus());
  }, []);

  const confirmPendingPaste = useCallback(() => {
    setPendingPaste((cur) => {
      if (!cur) return null;
      const text = cur.text;
      if (silenceFuturePaste) {
        confirmMultilinePasteRef.current = false;
        onSilenceMultilinePasteRef.current?.();
      }
      requestAnimationFrame(() => {
        termRef.current?.focus();
        termRef.current?.paste(text);
      });
      return null;
    });
    setSilenceFuturePaste(false);
  }, [silenceFuturePaste]);

  const copyTerminalTextRef = useRef(copyTerminalText);
  copyTerminalTextRef.current = copyTerminalText;
  const pasteFromClipboardRef = useRef(pasteFromClipboard);
  pasteFromClipboardRef.current = pasteFromClipboard;
  const requestPasteRef = useRef(requestPaste);
  requestPasteRef.current = requestPaste;

  useEffect(() => {
    let disposed = false;
    let unlistenOut: (() => void) | undefined;
    let oscPrompt: { dispose(): void } | undefined;
    let selDisp: { dispose(): void } | undefined;
    let unbindNativePaste: (() => void) | undefined;
    let snapshotFallbackTimer: ReturnType<typeof setTimeout> | undefined;

    // 每个会话（sid）一套全新检测器；effect 仅在 sid 变化时重跑，
    // 因此这里同时清空 UI 层去重集合，避免换会话后沿用旧提示状态。
    const zmodem = new ZmodemDetector();
    zmodemNotifiedRef.current.clear();

    void (async () => {
      if (disposed || !containerRef.current) return;

      const latest = settingsRef.current;
      const theme = resolveTermTheme(latest.themeId, latest.themeLight);
      const term = new Terminal({
        // 中文由字体栈里的 CJK fallback 逐字符接管；空串表示用户没覆盖默认栈。
        fontFamily: latest.fontFamily.trim() || DEFAULT_TERM_FONT,
        fontSize: latest.fontSize,
        lineHeight: Math.min(2, Math.max(1, Number(latest.lineHeight) || 1.25)),
        scrollback: Math.max(100, latest.scrollback),
        theme: toXtermTheme(theme),
        cursorBlink: true,
        cursorWidth: 2,
        cursorInactiveStyle: "outline",
        cursorStyle:
          latest.cursorStyle === "bar" || latest.cursorStyle === "underline"
            ? latest.cursorStyle
            : "block",
      });
      const fit = new FitAddon();
      const search = new SearchAddon();
      term.loadAddon(fit);
      term.loadAddon(search);
      term.open(containerRef.current);
      // xterm.js 5.x 在未收到原生 textarea focus/keypress 前 isCursorInitialized 为 false
      // （打开瞬间未获焦、中文 IME 输入、分屏非焦点窗格都会导致完全无光标显示）；
      // 打开后立即标记光标已初始化并刷新，确保所有终端（Local/SSH/Telnet/Serial）始终可见光标。
      const core = (
        term as unknown as {
          _core?: { coreService?: { isCursorInitialized?: boolean } };
        }
      )._core;
      if (core?.coreService && !core.coreService.isCursorInitialized) {
        core.coreService.isCursorInitialized = true;
      }
      termRef.current = term;
      fitRef.current = fit;
      searchRef.current = search;
      selDisp = term.onSelectionChange(() => {
        const raw = term.getSelection();
        if (!raw || !raw.trim()) {
          setSelectionInfo(null);
          return;
        }
        const nonEmptyLines = raw
          .replace(/\r\n/g, "\n")
          .split("\n")
          .filter((l) => l.length > 0).length;
        setSelectionInfo({
          text: raw,
          lines: Math.max(1, nonEmptyLines),
          chars: raw.length,
        });
      });
      // shell 集成（OSC 133）提示符标记：只有明确收到 133;B 才显示「等待输入」，
      // 133;C（命令开始执行）/ 133;D（命令结束）熄灭；没有标记的 shell 不显示。
      oscPrompt = term.parser.registerOscHandler(133, (data: string) => {
        const code = data.split(";")[0];
        const waiting = code === "B";
        if (waiting !== waitingInputRef.current) {
          waitingInputRef.current = waiting;
          setWaitingInput(waiting);
          onPromptStateRef.current?.(sid, waiting);
        }
        return false;
      });
      // 拆分窗口移动标签：从后端网格恢复历史画面；普通新连接不预填，避免与实时输出重复。
      if (prefill) {
        const snapshot = (await api.terminalText(sid).catch(() => "")).replace(/(?:\r?\n)+$/, "");
        if (disposed) return;
        if (snapshot) term.write(colorizePlainTerminalChunk(snapshot.replace(/\r?\n/g, "\r\n")));
      } else {
        // 撤销关闭：卸载前的画面快照写回（后端会话一直存活）。
        const snapshot = terminalSnapshots.get(sid);
        if (snapshot) term.write(`${snapshot}\r\n`);
      }
      // 首次创建即聚焦（连接后可直接键入命令）；visible/active effect 负责后续切换标签/分屏时聚焦。
      if (visibleRef.current && activeRef.current) term.focus();

      // 拦截 xterm 隐藏 textarea 的原生 paste 事件（例如 macOS 菜单粘贴或中键粘贴），
      // 统一走 requestPaste，避免绕过多行粘贴确认或与快捷键重复粘贴。
      if (term.textarea) {
        const onNativePaste = (ev: ClipboardEvent) => {
          const text = ev.clipboardData?.getData("text") ?? "";
          if (!text) return;
          ev.preventDefault();
          ev.stopPropagation();
          requestPasteRef.current(text);
        };
        term.textarea.addEventListener("paste", onNativePaste, true);
        unbindNativePaste = () =>
          term.textarea?.removeEventListener("paste", onNativePaste, true);
      }

      // 复制 / 粘贴 / 搜索 / 字号缩放
      term.attachCustomKeyEventHandler((e: KeyboardEvent) => {
        // xterm 的 keydown 和 keyup 都会调用本处理器；不区分 e.type 会让
        // Ctrl+Shift+V 粘贴两次、Ctrl+± 跳两格、Ctrl+F 打开两次搜索。
        if (e.type !== "keydown") return true;
        const lowerKey = e.key.toLowerCase();
        // 复制：Ctrl+Shift+C、Ctrl+Insert（有选区时）、macOS Cmd+C（有选区时）。
        if (
          (e.ctrlKey && e.shiftKey && !e.altKey && !e.metaKey && lowerKey === "c") ||
          (e.ctrlKey && !e.shiftKey && !e.altKey && !e.metaKey && e.key === "Insert" && term.hasSelection()) ||
          (e.metaKey && !e.ctrlKey && !e.shiftKey && !e.altKey && lowerKey === "c" && term.hasSelection())
        ) {
          e.preventDefault();
          copyTerminalTextRef.current(term.getSelection());
          return false;
        }
        // 粘贴：Ctrl+Shift+V、Ctrl+V（非 macOS）、Cmd+V（macOS）、Shift+Insert。
        if (
          (e.ctrlKey && e.shiftKey && !e.altKey && !e.metaKey && lowerKey === "v") ||
          (e.ctrlKey && !e.shiftKey && !e.altKey && !e.metaKey && lowerKey === "v") ||
          (e.metaKey && !e.ctrlKey && !e.shiftKey && !e.altKey && lowerKey === "v") ||
          (e.shiftKey && !e.ctrlKey && !e.altKey && !e.metaKey && e.key === "Insert")
        ) {
          e.preventDefault();
          void pasteFromClipboardRef.current();
          return false;
        }
        if (e.ctrlKey && !e.shiftKey && !e.altKey && (e.key === "f" || e.key === "F")) {
          e.preventDefault();
          setShowSearch(true);
          // 搜索框即将挂载并 autoFocus；此处主动聚焦终端，保证键盘流不在
          // 渲染切换的间隙丢失（关闭搜索后也会把焦点交还终端）。
          termRef.current?.focus();
          return false;
        }
        if (e.ctrlKey && (e.key === "=" || e.key === "+")) {
          e.preventDefault();
          setFont((f) => Math.min(28, f + 1));
          return false;
        }
        if (e.ctrlKey && e.key === "-") {
          e.preventDefault();
          setFont((f) => Math.max(8, f - 1));
          return false;
        }
        if (e.ctrlKey && e.key === "0") {
          e.preventDefault();
          setFont(fontSizeRef.current);
          return false;
        }
        return true;
      });

      term.onData((data) => void api.terminalInput(sid, data));

      let receivedLiveOut = false;
      let fallbackFirstLine = "";
      const outDecoder = new TextDecoder("utf-8", { fatal: false });
      // 跳过 StrictMode 立即销毁的第一次挂载，避免它提前消费首包。
      await Promise.resolve();
      if (disposed) return;
      unlistenOut = terminalOutput.subscribe(sid, (data) => {
          if (disposed) return;
          receivedLiveOut = true;
          const bytes = b64ToBytes(data);

          // Zmodem / trzsz 检测：只观察输出字节并提示，绝不改写或拦截字节流。
          // 后端 ZmodemDetector 在 crate 里前端拿不到，这里用等价的前端检测层。
          for (const signal of zmodem.feed(bytes)) {
            const notified = zmodemNotifiedRef.current;
            if (notified.has(signal)) continue;
            notified.add(signal);
            onToastRef.current("info", zmodemToastText(signal));
          }

          // 无 ANSI 色彩的纯文本目录输出（如 Windows cmd `dir`、无 --color 的 `ls -l`）做智能文件类型着色；
          // 未命中时原样透传原始字节，绝不干扰 vim / htop / 自带 ANSI 色彩的会话。
          const decoded = outDecoder.decode(bytes, { stream: true });

          // 若此前兜底逻辑写入过 TerminalGrid 静态快照，而随后 ConPTY 因 resize 重绘
          // 推送了完整首屏（含归位/清屏或与首行重复的版本头），先清空静态快照避免出现两遍版本头。
          if (fallbackFirstLine) {
            const normFirst = fallbackFirstLine.replace(/\s+/g, "");
            const normIn = decoded.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "").replace(/\s+/g, "");
            if (
              /\x1b\[(?:1;1)?H|\x1b\[2J/.test(decoded) ||
              (normFirst.length >= 6 && normIn.includes(normFirst.slice(0, 12)))
            ) {
              term.reset();
            }
            fallbackFirstLine = "";
          }

          const colorized = colorizePlainTerminalChunk(decoded);
          if (colorized !== decoded) {
            term.write(colorized);
          } else {
            term.write(bytes);
          }
      });
      if (visibleRef.current) doFit();
      // 兜底首屏竞态：等待 260ms 给 bridge 与 ConPTY resize 正常刷新首包 term:out
      // （避免与实时输出重复写出两份提示符/版本头）；若仍未收到实时输出，再补拉后端网格。
      if (!prefill && !terminalSnapshots.has(sid) && !receivedLiveOut) {
        const writeFallback = (raw: string) => {
          const cleaned = raw.replace(/(?:\r?\n)+$/, "");
          if (disposed || receivedLiveOut || cleaned.trim().length === 0) return false;
          fallbackFirstLine =
            cleaned
              .split(/\r?\n/)
              .map((l) => l.trim())
              .find((l) => l.length > 0) ?? "";
          term.write(colorizePlainTerminalChunk(cleaned.replace(/\r?\n/g, "\r\n")));
          term.refresh(0, Math.max(0, term.rows - 1));
          return true;
        };
        snapshotFallbackTimer = setTimeout(() => {
          if (disposed || receivedLiveOut) return;
          void api
            .terminalText(sid)
            .then((raw) => {
              if (!writeFallback(raw) && !disposed && !receivedLiveOut) {
                // ConPTY DSR 兜底后再给一次 350ms 延迟补拉。
                snapshotFallbackTimer = setTimeout(() => {
                  if (disposed || receivedLiveOut) return;
                  void api
                    .terminalText(sid)
                    .then((late) => {
                      writeFallback(late);
                    })
                    .catch(() => {});
                }, 350);
              }
            })
            .catch(() => {});
        }, 260);
      }
      term.refresh(0, Math.max(0, term.rows - 1));
      if (visibleRef.current && activeRef.current) {
        requestAnimationFrame(() => {
          if (!disposed && visibleRef.current && activeRef.current) {
            termRef.current?.focus();
          }
        });
      }
    })();

    return () => {
      disposed = true;
      if (snapshotFallbackTimer) clearTimeout(snapshotFallbackTimer);
      unlistenOut?.();
      unbindNativePaste?.();
      oscPrompt?.dispose();
      selDisp?.dispose();
      setSelectionInfo(null);
      // 终端销毁后没有 prompt 信号来源：清掉「等待输入」，不保留过期状态。
      if (waitingInputRef.current) {
        waitingInputRef.current = false;
        onPromptStateRef.current?.(sid, false);
      }
      // 先留画面快照再销毁（撤销关闭会用到）。
      const term = termRef.current;
      if (term) {
        try {
          const buf = term.buffer.active;
          const lines: string[] = [];
          for (let i = 0; i < buf.length; i++) {
            lines.push(buf.getLine(i)?.translateToString(true) ?? "");
          }
          while (lines.length > 0 && !lines[lines.length - 1]) lines.pop();
          rememberTerminalSnapshot(sid, lines.join("\r\n"));
        } catch {
          // 快照只是撤销体验的增强，失败不影响终端本身。
        }
      }
      term?.dispose();
      termRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sid]);

  // 再次显示时其它分屏可能已改变同一 PTY 的尺寸。原地重连也要重新同步。
  useEffect(() => {
    sentSize.current = null;
    if (visible && !reconnecting) doFit();
  }, [visible, reconnecting, doFit]);

  // 隐藏 -> 显示 或 字号/字体/行高/光标/回滚行/主题变化：应用到已存在的终端实例
  useEffect(() => {
    const t = termRef.current;
    if (t) {
      t.options.theme = toXtermTheme(resolveTermTheme(themeId, themeLight));
      if (t.options.fontSize !== font) t.options.fontSize = font;
      if (t.options.fontFamily !== termFontFamily) {
        t.options.fontFamily = termFontFamily;
      }
      if (t.options.lineHeight !== termLineHeight) {
        t.options.lineHeight = termLineHeight;
      }
      if (t.options.cursorStyle !== termCursorStyle) {
        t.options.cursorStyle = termCursorStyle;
      }
      const sb = Math.max(100, scrollback);
      if (t.options.scrollback !== sb) t.options.scrollback = sb;
      t.refresh(0, Math.max(0, t.rows - 1));
    }
    if (!visible) return;
    const id = setTimeout(doFit, 30);
    return () => clearTimeout(id);
  }, [
    visible,
    font,
    themeId,
    themeLight,
    scrollback,
    termFontFamily,
    termLineHeight,
    termCursorStyle,
    doFit,
  ]);

  // 分屏拖拽、面板开关、窗口缩放都会改变终端容器尺寸；仅靠 import 后的一次 fit
  // 会让行列数与容器不匹配。用 ResizeObserver 自动重排，卸载时断开观察。
  useEffect(() => {
    const el = containerRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    let frame = 0;
    const ro = new ResizeObserver(() => {
      // 隐藏态（display:none）容器尺寸为 0，fit 会抛错；变可见时由上面的
      // visible effect 重新 fit，这里直接跳过。
      if (!visibleRef.current || frame) return;
      frame = requestAnimationFrame(() => {
        frame = 0;
        doFit();
      });
    });
    ro.observe(el);
    return () => {
      ro.disconnect();
      cancelAnimationFrame(frame);
    };
  }, [doFit]);

  // 终端成为焦点窗格时自动聚焦：连接/切换标签/切换分屏后用户可直接键入命令。
  // 不能按 visible 聚焦：分屏时同一标签内所有窗格都可见，会互相抢焦点。
  // 图形会话有独立的 canvas.focus()；终端必须在这里聚焦 xterm 的隐藏 textarea。
  useEffect(() => {
    if (!active || !visible) return;
    const id = setTimeout(() => termRef.current?.focus(), 40);
    const onWinFocus = () => {
      if (activeRef.current && visibleRef.current) {
        termRef.current?.focus();
      }
    };
    window.addEventListener("focus", onWinFocus);
    const onOpenSearch = (ev: Event) => {
      const detail = (ev as CustomEvent<{ sid?: number }>).detail;
      if (detail?.sid === sid && activeRef.current && visibleRef.current) {
        setShowSearch(true);
      }
    };
    window.addEventListener("jsh:term-search", onOpenSearch);
    return () => {
      clearTimeout(id);
      window.removeEventListener("focus", onWinFocus);
      window.removeEventListener("jsh:term-search", onOpenSearch);
    };
  }, [active, visible, sid]);

  // Ctrl+滚轮缩放：React 的 wheel 监听是 passive 的，preventDefault 会被忽略，
  // 页面仍会缩放/滚动。必须显式注册非 passive 的原生监听。
  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const onWheelNative = (e: WheelEvent) => {
      if (!e.ctrlKey) return;
      e.preventDefault();
      setFont((f) => (e.deltaY < 0 ? Math.min(28, f + 1) : Math.max(8, f - 1)));
    };
    el.addEventListener("wheel", onWheelNative, { passive: false });
    return () => el.removeEventListener("wheel", onWheelNative);
  }, []);

  const currentTheme = resolveTermTheme(themeId, themeLight);

  return (
    <div
      className="jsh-term-host relative min-h-0 flex-1 overflow-hidden"
      data-term-dark={currentTheme.dark ? "true" : "false"}
      data-term-active={active ? "true" : "false"}
      style={{ background: currentTheme.colors.bg }}
    >
      {showSearch && (
        <div className="animate-jsh-pop jsh-glass-card absolute right-6 top-2 z-20 flex items-center gap-1 rounded-xl border border-linehi/80 bg-panel/95 px-2.5 py-1.5 backdrop-blur-md">
          <BrandIcon name="search" className="size-3.5 text-accent" />
          <input
            autoFocus
            className="w-44 bg-transparent text-xs text-txt1 placeholder:text-txt3 outline-none"
            value={searchText}
            placeholder="搜索终端内容…"
            onChange={(e) => setSearchText(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !isImeComposing(e) && searchText) {
                e.shiftKey
                  ? searchRef.current?.findPrevious(searchText)
                  : searchRef.current?.findNext(searchText);
              }
              if (e.key === "Escape") closeSearch();
            }}
          />
          <button
            type="button"
            title="上一个 (Shift+Enter)"
            className="grid size-6 place-items-center rounded-md text-txt2 hover:bg-raised hover:text-txt1"
            onClick={() =>
              searchText && searchRef.current?.findPrevious(searchText)
            }
          >
            <ArrowUp className="size-3.5" />
          </button>
          <button
            type="button"
            title="下一个 (Enter)"
            className="grid size-6 place-items-center rounded-md text-txt2 hover:bg-raised hover:text-txt1"
            onClick={() => searchText && searchRef.current?.findNext(searchText)}
          >
            <ArrowDown className="size-3.5" />
          </button>
          <span className="mx-0.5 h-3.5 w-px bg-line" />
          <button
            type="button"
            title="关闭搜索 (Esc)"
            className="grid size-6 place-items-center rounded-md text-txt3 hover:bg-raised hover:text-txt1"
            onClick={closeSearch}
          >
            <X className="size-3.5" />
          </button>
        </div>
      )}
      <div
        ref={containerRef}
        className="h-full w-full py-2.5 pl-3 pr-0"
        style={{ display: visible ? "block" : "none" }}
        onMouseDown={() => termRef.current?.focus()}
        onContextMenuCapture={(e) => {
          e.preventDefault();
          e.stopPropagation();
          setTermCtx({ x: e.clientX, y: e.clientY });
        }}
      />
      {(selectionInfo || waitingInput) && (
        <div
          className={`pointer-events-none absolute right-6 z-10 flex items-center gap-2 ${
            showSearch ? "top-12" : "top-2"
          }`}
        >
          {selectionInfo && (
            <div className="animate-jsh-pop jsh-glass-card pointer-events-auto flex items-center gap-1.5 rounded-full border border-linehi/80 bg-panel/92 py-1 pl-2.5 pr-1.5 text-2xs backdrop-blur-md">
              <span className="size-1.5 rounded-full bg-accent" />
              <span className="tabular-nums text-txt2">
                已选{" "}
                {selectionInfo.lines > 1 ? `${selectionInfo.lines} 行 · ` : ""}
                {selectionInfo.chars} 字符
              </span>
              <button
                type="button"
                title="复制选中文本 (Ctrl+Shift+C)"
                className="ml-0.5 flex h-5 items-center gap-1 rounded-full bg-accent/18 px-2 font-medium text-accent transition-colors hover:bg-accent hover:text-onaccent"
                onClick={() => {
                  copyTerminalText(selectionInfo.text);
                  onToast("info", "已复制选中内容");
                  termRef.current?.clearSelection();
                  termRef.current?.focus();
                }}
              >
                <Copy className="size-3" />
                复制
              </button>
              <button
                type="button"
                title="取消选中"
                className="grid size-5 place-items-center rounded-full text-txt3 transition-colors hover:bg-raised hover:text-txt1"
                onClick={() => {
                  termRef.current?.clearSelection();
                  termRef.current?.focus();
                }}
              >
                <X className="size-3" />
              </button>
            </div>
          )}
          {waitingInput && (
            <span
              className="flex items-center gap-1 rounded-full border border-warn/40 bg-panel/90 px-2.5 py-1 text-2xs text-warn shadow-md backdrop-blur-md"
              title="shell 通过 OSC 133 提示符标记报告正在等待输入"
            >
              <span className="size-1.5 rounded-full bg-warn" />
              等待输入
            </span>
          )}
        </div>
      )}
      {termCtx && (
        <ContextMenu
          x={termCtx.x}
          y={termCtx.y}
          onClose={() => setTermCtx(null)}
          items={[
            {
              label: "复制选中",
              icon: <Copy className="size-3.5" />,
              hint: "Ctrl+Shift+C",
              disabled: !termRef.current?.hasSelection(),
              onClick: () => {
                copyTerminalText(termRef.current?.getSelection() || "");
                onToast("info", "已复制选中内容");
              },
            },
            {
              label: "粘贴",
              icon: <ClipboardPaste className="size-3.5" />,
              hint: "Ctrl+V",
              onClick: () => {
                void pasteFromClipboard();
              },
            },
            "separator",
            { label: "全选", onClick: () => termRef.current?.selectAll() },
            { label: "清屏", icon: <Trash2 className="size-3.5" />, onClick: () => termRef.current?.clear() },
            "separator",
            {
              label: "搜索终端内容",
              icon: <Search className="size-3.5" />,
              hint: "Ctrl+F",
              onClick: () => setShowSearch(true),
            },
            {
              label: "重置字号",
              hint: "Ctrl+0",
              onClick: () => setFont(fontSize),
            },
            ...(proto === "SSH"
              ? [
                  "separator" as const,
                  {
                    label: "服务端修改（登录审计面）…",
                    icon: <ShieldCheck className="size-3.5" />,
                    onClick: () => setServerModOpen(true),
                  },
                ]
              : []),
          ]}
        />
      )}
      {pendingPaste && (
        <div
          className="jsh-overlay fixed inset-0 z-50 grid place-items-center p-4"
          onClick={cancelPendingPaste}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.preventDefault();
              cancelPendingPaste();
            } else if (e.key === "Enter" && !e.shiftKey) {
              e.preventDefault();
              confirmPendingPaste();
            }
          }}
        >
          <div
            className="animate-jsh-pop jsh-shadow-panel w-full max-w-lg rounded-2xl border border-linehi/80 bg-panel p-4"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="mb-1 flex items-center justify-between gap-2">
              <div className="text-sm font-semibold text-txt1">
                确认粘贴多行内容
              </div>
              <span className="rounded-full border border-warn/40 bg-warn/10 px-2 py-0.5 text-2xs text-warn">
                共 {pendingPaste.lines} 行
              </span>
            </div>
            <div className="mb-2.5 text-xs text-txt3">
              剪贴板包含换行符，粘贴后可能导致多条命令立即执行。请确认内容：
            </div>
            <pre className="mb-3 max-h-48 overflow-auto whitespace-pre-wrap break-all rounded-lg border border-line bg-termbg p-2.5 font-mono text-xs text-onterm select-text">
              {pendingPaste.text}
            </pre>
            <label className="mb-3 flex cursor-pointer items-center gap-2 text-xs text-txt2">
              <input
                type="checkbox"
                checked={silenceFuturePaste}
                onChange={(e) => setSilenceFuturePaste(e.target.checked)}
              />
              以后不再提示（静默粘贴多行内容，可在 设置 → 终端 中重新开启）
            </label>
            <div className="flex justify-end gap-2">
              <button
                type="button"
                className="h-8 rounded-lg border border-line bg-raised px-3 text-xs text-txt2 hover:text-txt1"
                onClick={cancelPendingPaste}
              >
                取消 (Esc)
              </button>
              <button
                type="button"
                autoFocus
                className="h-8 rounded-lg bg-accent px-3.5 text-xs font-semibold text-onaccent hover:brightness-110"
                onClick={confirmPendingPaste}
              >
                确认粘贴 (Enter)
              </button>
            </div>
          </div>
        </div>
      )}
      {serverModOpen && (
        <SshServerModDialog sid={sid} onToast={onToast} onClose={() => setServerModOpen(false)} />
      )}
    </div>
  );
}

// ─── 图形会话（RDP/VNC canvas）──────────────────────────────────────────

// 浏览器 KeyboardEvent.code → 远端键码。
// RDP 用 XT Set-1 扫描码，VNC 用 X11 keysym（见 app/src/commands.rs 的说明）。
const RDP_SCAN: Record<string, number> = {
  KeyA: 0x1e, KeyB: 0x30, KeyC: 0x2e, KeyD: 0x20, KeyE: 0x12, KeyF: 0x21,
  KeyG: 0x22, KeyH: 0x23, KeyI: 0x17, KeyJ: 0x24, KeyK: 0x25, KeyL: 0x26,
  KeyM: 0x32, KeyN: 0x31, KeyO: 0x18, KeyP: 0x19, KeyQ: 0x10, KeyR: 0x13,
  KeyS: 0x1f, KeyT: 0x14, KeyU: 0x16, KeyV: 0x2f, KeyW: 0x11, KeyX: 0x2d,
  KeyY: 0x15, KeyZ: 0x2c,
  Digit1: 0x02, Digit2: 0x03, Digit3: 0x04, Digit4: 0x05, Digit5: 0x06,
  Digit6: 0x07, Digit7: 0x08, Digit8: 0x09, Digit9: 0x0a, Digit0: 0x0b,
  Minus: 0x0c, Equal: 0x0d, BracketLeft: 0x1a, BracketRight: 0x1b,
  Backslash: 0x2b, Semicolon: 0x27, Quote: 0x28, Backquote: 0x29,
  Comma: 0x33, Period: 0x34, Slash: 0x35,
  Space: 0x39, Enter: 0x1c, NumpadEnter: 0x1c, Tab: 0x0f,
  Backspace: 0x0e, Escape: 0x01,
  ArrowUp: 0x48, ArrowDown: 0x50, ArrowLeft: 0x4b, ArrowRight: 0x4d,
  Home: 0x47, End: 0x4f, PageUp: 0x49, PageDown: 0x51,
  Insert: 0x52, Delete: 0x53,
  CapsLock: 0x3a, NumLock: 0x45, ScrollLock: 0x46,
  F1: 0x3b, F2: 0x3c, F3: 0x3d, F4: 0x3e, F5: 0x3f, F6: 0x40,
  F7: 0x41, F8: 0x42, F9: 0x43, F10: 0x44, F11: 0x57, F12: 0x58,
  Numpad0: 0x52, Numpad1: 0x4f, Numpad2: 0x50, Numpad3: 0x51,
  Numpad4: 0x4b, Numpad5: 0x4c, Numpad6: 0x4d, Numpad7: 0x47,
  Numpad8: 0x48, Numpad9: 0x49, NumpadDecimal: 0x53,
  NumpadAdd: 0x4e, NumpadSubtract: 0x4a, NumpadMultiply: 0x37,
  NumpadDivide: 0x35, ContextMenu: 0x5d,
};

const VNC_SYM: Record<string, number> = {
  KeyA: 0x61, KeyB: 0x62, KeyC: 0x63, KeyD: 0x64, KeyE: 0x65, KeyF: 0x66,
  KeyG: 0x67, KeyH: 0x68, KeyI: 0x69, KeyJ: 0x6a, KeyK: 0x6b, KeyL: 0x6c,
  KeyM: 0x6d, KeyN: 0x6e, KeyO: 0x6f, KeyP: 0x70, KeyQ: 0x71, KeyR: 0x72,
  KeyS: 0x73, KeyT: 0x74, KeyU: 0x75, KeyV: 0x76, KeyW: 0x77, KeyX: 0x78,
  KeyY: 0x79, KeyZ: 0x7a,
  Digit0: 0x30, Digit1: 0x31, Digit2: 0x32, Digit3: 0x33, Digit4: 0x34,
  Digit5: 0x35, Digit6: 0x36, Digit7: 0x37, Digit8: 0x38, Digit9: 0x39,
  Minus: 0x2d, Equal: 0x3d, BracketLeft: 0x5b, BracketRight: 0x5d,
  Backslash: 0x5c, Semicolon: 0x3b, Quote: 0x27, Backquote: 0x60,
  Comma: 0x2c, Period: 0x2e, Slash: 0x2f,
  Space: 0x20, Enter: 0xff0d, NumpadEnter: 0xff8d, Tab: 0xff09,
  Backspace: 0xff08, Escape: 0xff1b,
  ArrowUp: 0xff52, ArrowDown: 0xff54, ArrowLeft: 0xff51, ArrowRight: 0xff53,
  Home: 0xff50, End: 0xff57, PageUp: 0xff55, PageDown: 0xff56,
  Insert: 0xff63, Delete: 0xffff,
  CapsLock: 0xffe5, NumLock: 0xff7f, ScrollLock: 0xff14,
  F1: 0xffbe, F2: 0xffbf, F3: 0xffc0, F4: 0xffc1, F5: 0xffc2, F6: 0xffc3,
  F7: 0xffc4, F8: 0xffc5, F9: 0xffc6, F10: 0xffc7, F11: 0xffc8, F12: 0xffc9,
  Numpad0: 0xffb0, Numpad1: 0xffb1, Numpad2: 0xffb2, Numpad3: 0xffb3,
  Numpad4: 0xffb4, Numpad5: 0xffb5, Numpad6: 0xffb6, Numpad7: 0xffb7,
  Numpad8: 0xffb8, Numpad9: 0xffb9,
  NumpadDecimal: 0xffae, NumpadAdd: 0xffab, NumpadSubtract: 0xffad,
  NumpadMultiply: 0xffaa, NumpadDivide: 0xffaf, ContextMenu: 0xff67,
};

// RDP 中这些键的 XT 扫描码与主区/小键盘同码（例如 ArrowUp 与 Numpad8 都是 0x48，
// Delete 与 NumpadDecimal 都是 0x53），需要 KeyboardFlags::EXTENDED (0x02) 才能区分。
const RDP_EXTENDED_CODES = new Set([
  "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight",
  "Home", "End", "PageUp", "PageDown", "Insert", "Delete",
  "NumpadEnter", "NumpadDivide", "ContextMenu",
]);
function isRdpExtendedKey(code: string): boolean {
  return RDP_EXTENDED_CODES.has(code);
}

// 修饰键：作为独立的 KeyDown/KeyUp 发给远端（后端目前忽略 modifiers 位域）。
// 按物理 code 区分左右：右 Ctrl/Alt/Shift/Meta 与左键同码，RDP 下必须带 EXTENDED。
const MOD_CODES: Record<string, { rdp: number; vnc: number; extended?: boolean }> = {
  ShiftLeft: { rdp: 0x2a, vnc: 0xffe1 },
  ShiftRight: { rdp: 0x36, vnc: 0xffe1, extended: true },
  ControlLeft: { rdp: 0x1d, vnc: 0xffe3 },
  ControlRight: { rdp: 0x1d, vnc: 0xffe3, extended: true },
  AltLeft: { rdp: 0x38, vnc: 0xffe9 },
  AltRight: { rdp: 0x38, vnc: 0xffe9, extended: true },
  MetaLeft: { rdp: 0x5b, vnc: 0xffeb },
  MetaRight: { rdp: 0x5c, vnc: 0xffeb, extended: true },
};
const MODIFIER_CODES = new Set(Object.keys(MOD_CODES));

function keyCodeFor(code: string, key: string, vnc: boolean): number | null {
  if (MODIFIER_CODES.has(code)) return null; // 修饰键由 syncModifiers 统一处理
  const table = vnc ? VNC_SYM : RDP_SCAN;
  const found = table[code];
  if (found !== undefined) return found;
  // 未列出的可打印字符：VNC 直接取 keysym；RDP 无法从字符可靠反推扫描码，忽略。
  return vnc && key.length === 1 ? key.toLowerCase().charCodeAt(0) : null;
}

type ModState = { shiftKey: boolean; ctrlKey: boolean; altKey: boolean; metaKey: boolean };
function modifierMask(e: ModState): number {
  return (e.shiftKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.altKey ? 4 : 0) | (e.metaKey ? 8 : 0);
}

function GraphicsView({
  sid,
  proto,
  active,
  onToast,
  detached,
}: {
  sid: number;
  proto: string;
  active: boolean;
  onToast: (kind: "error" | "info", text: string) => void;
  /** 拆分窗口：重新挂载时请求完整画面，避免看起来像“重新连接”。 */
  detached?: boolean;
}) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const [connected, setConnected] = useState(false);
  // 帧事件每秒可能到达数十次；避免每帧都触发一次 setConnected 状态更新。
  const connectedRef = useRef(false);
  const target = proto.toLowerCase() === "vnc" ? "vnc" : "rdp";
  const isVnc = target === "vnc";
  // 已告知远端的修饰键集合，避免重复 KeyDown；失焦时统一释放，防止卡键。
  const downMods = useRef<Set<string>>(new Set());
  const pressedButton = useRef<number | null>(null);
  // MouseMove 节流：高频移动会灌满后端 RDP 输入 channel（容量 64），
  // 导致随后的 MouseButton 点击被 try_send 静默丢弃。
  const lastMouseMoveRef = useRef(0);
  // 帧上屏面：WebGL1 优先、Canvas2D 兜底；同尺寸复用纹理/ImageData。
  const surfaceRef = useRef<GfxSurface | null>(null);
  // 诊断（JSH_RDP_LATENCY=1 时帧事件带时间戳）：按 2 秒窗口统计解析、上屏与端到端耗时。
  // bin = 走二进制 Channel 的帧数，用于确认迁移是否生效。
  const frameStatsRef = useRef({
    window: 0,
    frames: 0,
    bin: 0,
    process: 0,
    presents: 0,
    present: 0,
    latency: 0,
    latencyFrames: 0,
    maxLatency: 0,
  });

  const send = useCallback(
    (event: Record<string, unknown>) => {
      void api.sendInput(sid, event, target);
    },
    [sid, target],
  );

  // extended 会作为 serde JSON 字段发给后端 InputEvent::KeyDown/KeyUp（#[serde(default)]）。
  const sendKey = useCallback(
    (code: number, down: boolean, modifiers: number, extended = false) => {
      const payload = { code, modifiers, extended };
      send(down ? { KeyDown: payload } : { KeyUp: payload });
    },
    [send],
  );

  /** 读本机剪贴板文本：Tauri 下走 Rust（不受 WebView 焦点/权限限制），浏览器预览用 Web API。 */
  const readLocalClipboardText = useCallback(async (): Promise<string> => {
    if (isTauri) {
      return (await api.clipboardReadText().catch(() => null)) ?? "";
    }
    return navigator.clipboard.readText().catch(() => "");
  }, []);

  // ── 本地文件拖入画布 + 远端文件拖出 ──────────────────────────────────────
  // Tauri 默认接管系统拖放（DOM drop 不触发），统一从 webview 的 drag-drop
  // 事件取真实路径；按物理坐标换算成 CSS 像素判断是否落在本终端窗格内。
  const [dragActive, setDragActive] = useState(false);
  const dragActiveRef = useRef(false);

  // 已同步到远端的本机剪贴板状态（在轮询、窗口聚焦、Ctrl+V 与拖入之间共享，避免重复宣告或回声）。
  const lastSyncedFilesRef = useRef("");
  const lastSyncedTextRef = useRef("");

  // Ctrl+V 异步同步期间的按键状态：防止用户松手过快导致 KeyUp 先于 KeyDown 到达远端。
  const pendingPasteRef = useRef<{ vReleased: boolean; ctrlReleased: boolean } | null>(null);
  // VNC Ctrl+V 同样需要异步等待本机剪贴板，使用独立状态机协调 Ctrl/V 配对。
  const pendingVncPasteRef = useRef<VncPastePending | null>(null);
  const suppressVKeyUpRef = useRef(false);

  // 远端 → 本机最近收到的文件/目录（用于右上角原生拖出按钮与窗口外拖自动接续）。
  const [remoteReceivedFiles, setRemoteReceivedFiles] = useState<{
    dir: string;
    files: string[];
  } | null>(null);
  const dragOutPendingRef = useRef(false);
  const dragOutTimerRef = useRef<number | null>(null);
  const dragStartPosRef = useRef<{ x: number; y: number } | null>(null);

  /// 最新回调放进 ref：onDragDropEvent 只订阅一次，避免每次渲染都异步重订阅
  /// （重订阅期间的事件会丢，旧 unlisten 也可能在新订阅之后才执行）。
  const droppedPathsRef = useRef<(paths: string[], cssPos: { x: number; y: number }) => void>(
    () => {},
  );

  /** 同步本机剪贴板到远端（文件优先、文本兜底）；返回本次是否真正发送了新 FormatList。 */
  const syncLocalClipboardIfChanged = useCallback(
    async (force = false): Promise<"files" | "text" | "unchanged"> => {
      if (isVnc) return "unchanged";
      const files = await api.clipboardReadFiles().catch(() => []);
      if (files.length > 0) {
        const key = files.join("\n");
        lastSyncedTextRef.current = "";
        if (!force && (key === lastSyncedFilesRef.current || isRemoteFileClipboard(files))) {
          return "unchanged";
        }
        lastSyncedFilesRef.current = key;
        await api.sendInput(sid, { ClipboardFiles: files }, "rdp");
        return "files";
      }
      lastSyncedFilesRef.current = "";
      const text = await readLocalClipboardText();
      if (!text) return "unchanged";
      if (!force && (text === lastSyncedTextRef.current || isRemoteTextClipboard(text))) {
        return "unchanged";
      }
      lastSyncedTextRef.current = text;
      await api.sendRdpClipboard(sid, text);
      return "text";
    },
    [isVnc, sid, readLocalClipboardText],
  );

  /** 拖入的文件/目录走 ClipboardFiles 通道（保留目录树），等待 FormatList 生效后在落点粘贴。 */
  const handleDroppedPaths = useCallback(
    async (paths: string[], cssPos: { x: number; y: number }) => {
      if (paths.length === 0) return;
      try {
        const items = await api.rdpValidateDropPaths(paths);
        if (items.length === 0) {
          onToast("error", "拖入的路径中没有可用文件或目录（不存在、不可读或只有链接）");
          return;
        }
        lastSyncedFilesRef.current = items.join("\n");
        lastSyncedTextRef.current = "";
        await api.sendInput(sid, { ClipboardFiles: items }, "rdp");
        const canvas = canvasRef.current;
        canvas?.focus();
        // 等待远端 rdpclip.exe 接收并处理 FormatList，避免 Ctrl+V 抢跑导致粘贴失败或贴出旧内容。
        await new Promise((r) => window.setTimeout(r, 250));
        if (canvas) {
          const rect = canvas.getBoundingClientRect();
          const insideCanvas =
            rect.width > 0 &&
            rect.height > 0 &&
            cssPos.x >= rect.left &&
            cssPos.x <= rect.right &&
            cssPos.y >= rect.top &&
            cssPos.y <= rect.bottom;
          if (insideCanvas) {
            // 在落点单击以聚焦远端目标窗口/桌面，再触发粘贴。
            const x = Math.max(
              0,
              Math.min(Math.max(0, canvas.width - 1), Math.round(((cssPos.x - rect.left) / rect.width) * canvas.width)),
            );
            const y = Math.max(
              0,
              Math.min(Math.max(0, canvas.height - 1), Math.round(((cssPos.y - rect.top) / rect.height) * canvas.height)),
            );
            send({ MouseButton: { button: 0, pressed: true, x, y } });
            send({ MouseButton: { button: 0, pressed: false, x, y } });
            await new Promise((r) => window.setTimeout(r, 80));
          }
        }
        // Ctrl 按下 → V 按下/抬起 → Ctrl 抬起（XT 扫描码）。
        sendKey(0x1d, true, 2);
        sendKey(0x2f, true, 2);
        sendKey(0x2f, false, 2);
        sendKey(0x1d, false, 0);
        onToast("info", `已发送 ${items.length} 个项目并在远端粘贴`);
      } catch (e) {
        onToast("error", `拖入文件失败：${String(e)}`);
      }
    },
    [sid, send, sendKey, onToast],
  );

  useEffect(() => {
    droppedPathsRef.current = (paths, cssPos) => {
      void handleDroppedPaths(paths, cssPos);
    };
  }, [handleDroppedPaths]);

  useEffect(() => {
    if (isVnc || !isTauri) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void (async () => {
      const { getCurrentWebview } = await import("@tauri-apps/api/webview");
      const un = await getCurrentWebview().onDragDropEvent((event) => {
        if (disposed) return;
        const payload = event.payload;
        // 用整个终端窗格做命中判定：画布按比例居中，四周留黑边，
        // 只认 canvas 矩形会让拖到黑边上的文件被静默忽略。
        const pane = wrapRef.current ?? canvasRef.current;
        if (!pane) return;
        const rect = pane.getBoundingClientRect();
        if (rect.width <= 0 || rect.height <= 0) return;
        const dpr = window.devicePixelRatio || 1;
        const cssPos = (pos: { x: number; y: number }) => ({
          x: pos.x / dpr,
          y: pos.y / dpr,
        });
        const inside = (pos: { x: number; y: number }) => {
          const p = cssPos(pos);
          return p.x >= rect.left && p.x <= rect.right && p.y >= rect.top && p.y <= rect.bottom;
        };
        if (payload.type === "enter" || payload.type === "over") {
          const over = inside(payload.position);
          if (over !== dragActiveRef.current) {
            dragActiveRef.current = over;
            setDragActive(over);
          }
        } else if (payload.type === "leave") {
          dragActiveRef.current = false;
          setDragActive(false);
        } else if (payload.type === "drop") {
          dragActiveRef.current = false;
          setDragActive(false);
          if (inside(payload.position)) {
            droppedPathsRef.current(payload.paths, cssPos(payload.position));
          }
        }
      });
      if (disposed) {
        un();
        return;
      }
      unlisten = un;
    })();
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [isVnc]);

  /** 兜底按钮：强制把本机剪贴板送入远端（文件优先、文本兜底，与画布 Ctrl+V 一致）。 */
  const syncClipboardToRemote = useCallback(() => {
    if (isVnc) return;
    void (async () => {
      try {
        const res = await syncLocalClipboardIfChanged(true);
        if (res === "files") {
          onToast("info", "已同步本机剪贴板文件/目录，可在远端 Ctrl+V 粘贴");
        } else if (res === "text") {
          onToast("info", "已同步本机剪贴板文本，可在远端 Ctrl+V 粘贴");
        } else {
          onToast("info", "本机剪贴板为空，无可同步内容");
        }
      } catch (e) {
        onToast("error", `同步剪贴板失败：${String(e)}`);
      }
    })();
  }, [isVnc, syncLocalClipboardIfChanged, onToast]);

  // 剪贴板默认同步：RDP 画布激活时每秒检查本机剪贴板，并在窗口重新获得焦点时立即同步。
  // 文件优先（CF_HDROP 文件/目录列表），没有文件才同步文本；远端刚写回的内容自动抑制回声。
  useEffect(() => {
    if (isVnc || !active) return;
    const tick = () => {
      void syncLocalClipboardIfChanged(false).catch(() => {});
    };
    const timer = window.setInterval(tick, 1000);
    window.addEventListener("focus", tick);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("focus", tick);
    };
  }, [isVnc, active, syncLocalClipboardIfChanged]);

  const sendMouseButton = useCallback(
    (clientX: number, clientY: number, button: number, pressed: boolean) => {
      const canvas = canvasRef.current;
      if (!canvas) return;
      const rect = canvas.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return;
      const x = Math.max(0, Math.min(Math.max(0, canvas.width - 1), Math.round(((clientX - rect.left) / rect.width) * canvas.width)));
      const y = Math.max(0, Math.min(Math.max(0, canvas.height - 1), Math.round(((clientY - rect.top) / rect.height) * canvas.height)));
      send({ MouseButton: { button, pressed, x, y } });
    },
    [send],
  );

  const releaseModifiers = useCallback(() => {
    // 失焦/切换焦点时取消未完成的 VNC 粘贴：远端未收到 V，Ctrl 由下方统一释放。
    pendingVncPasteRef.current = null;
    suppressVKeyUpRef.current = false;
    for (const physical of Array.from(downMods.current)) {
      const c = MOD_CODES[physical];
      if (c) sendKey(isVnc ? c.vnc : c.rdp, false, 0, !isVnc && !!c.extended);
    }
    downMods.current.clear();
  }, [isVnc, sendKey]);

  /** 只释放 VNC Ctrl 修饰键（异步粘贴完成时补发配对 Ctrl KeyUp）。 */
  const releaseControlModifiers = useCallback(() => {
    for (const physical of Array.from(downMods.current)) {
      const c = MOD_CODES[physical];
      if (c && c.vnc === 0xffe3) {
        sendKey(c.vnc, false, 0, false);
        downMods.current.delete(physical);
      }
    }
  }, [sendKey]);

  /** 统一的帧落屏：旧 JSON 与二进制 Channel 两条路径共用一套上屏与诊断。 */
  const drawFrame = useCallback(
    (f: {
      header: GfxFrameHeader;
      bytes: Uint8Array;
      /** 帧产出 → 现在的延迟（ms）；null = 未启用诊断。 */
      latencyMs: number | null;
      transport: "bin" | "json";
    }) => {
      const surface = surfaceRef.current;
      if (!surface) return;
      const started = performance.now();
      surface.draw(f.header, f.bytes);
      if (!connectedRef.current) {
        connectedRef.current = true;
        setConnected(true);
      }
      // 解析/入队耗时（上屏耗时在 GfxSurface 的 rAF flush 里单独统计）。
      const st = frameStatsRef.current;
      st.frames += 1;
      if (f.transport === "bin") st.bin += 1;
      st.process += performance.now() - started;
      if (f.latencyMs != null) {
        st.latency += f.latencyMs;
        st.latencyFrames += 1;
        st.maxLatency = Math.max(st.maxLatency, f.latencyMs);
      }
    },
    [],
  );

  // 上屏面生命周期：画布挂载时创建；rAF 合批绘制并把 present 耗时并入诊断窗口。
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const surface = new GfxSurface(canvas, {
      onResize: () => fitRef.current?.(),
      onNeedsFullFrame: () => void api.requestFullFrame(sid).catch(() => {}),
      onFlush: (_items, ms) => {
        const st = frameStatsRef.current;
        st.presents += 1;
        st.present += ms;
        const now = performance.now();
        if (!st.window) st.window = now;
        if (now - st.window < 2000) return;
        const frames = Math.max(1, st.frames);
        const latFrames = Math.max(1, st.latencyFrames);
        console.info(
          `[RDP latency] frames=${st.frames} bin=${st.bin} avgProcess=${(st.process / frames).toFixed(1)}ms ` +
            `avgPresent=${(st.present / Math.max(1, st.presents)).toFixed(1)}ms ` +
            `avgE2E=${(st.latency / latFrames).toFixed(1)}ms maxE2E=${st.maxLatency.toFixed(0)}ms`,
        );
        st.window = now;
        st.frames = 0;
        st.bin = 0;
        st.process = 0;
        st.presents = 0;
        st.present = 0;
        st.latency = 0;
        st.latencyFrames = 0;
        st.maxLatency = 0;
      },
    });
    surfaceRef.current = surface;
    // 帧率上限来自本会话的有效规格（连接级 rdp_fps 覆盖优先，否则全局设置）：
    // 连接已建立，后端可据 profile 解析；失败时保持默认 30。
    void api
      .gfxSessionSpec(sid)
      .then((s) => surface.setFps(s.fps))
      .catch(() => {});
    return () => {
      surface.dispose();
      surfaceRef.current = null;
    };
  }, [sid]);

  // 设置页保存图形规格（可能来自另一窗口）：重新读取本会话有效规格并应用帧率。
  // 分辨率仍按文档在下次连接/重连时协商；帧率上限即时生效。
  useEffect(() => {
    const onGraphicsChanged = () => {
      void api
        .gfxSessionSpec(sid)
        .then((s) => surfaceRef.current?.setFps(s.fps))
        .catch(() => {});
    };
    window.addEventListener("jokershell:graphics-changed", onGraphicsChanged);
    return () =>
      window.removeEventListener("jokershell:graphics-changed", onGraphicsChanged);
  }, [sid]);

  useEffect(() => {
    let disposed = false;
    let un: (() => void) | undefined;
    void (async () => {
      const u = await onEvent("gfx:frame", (p: {
        sid: number;
        left: number;
        top: number;
        width: number;
        height: number;
        stride: number;
        fbWidth: number;
        fbHeight: number;
        data: string;
        /** 帧产生时间（Unix ms）；0/缺省 = 未启用 JSH_RDP_LATENCY 诊断。 */
        atMs?: number;
      }) => {
        if (p.sid !== sid || disposed) return;
        drawFrame({
          header: {
            sid: p.sid,
            seq: 0,
            left: p.left,
            top: p.top,
            width: p.width,
            height: p.height,
            fbWidth: p.fbWidth,
            fbHeight: p.fbHeight,
            stride: p.stride,
            format: GFX_FORMAT_RGBA8,
            // 旧路径没有 flags：覆盖整个帧缓冲时按全量刷新处理。
            flags:
              p.left === 0 &&
              p.top === 0 &&
              p.width >= p.fbWidth &&
              p.height >= p.fbHeight
                ? GFX_FLAG_FULL_REFRESH
                : 0,
            atMsLo: 0,
          },
          bytes: b64ToBytes(p.data),
          latencyMs: p.atMs ? Math.max(0, Date.now() - p.atMs) : null,
          transport: "json",
        });
      });
      // 卸载竞态：await 期间 cleanup 可能已经执行，此时必须立即自注销。
      if (disposed) {
        u();
        return;
      }
      un = u;
      // 拆分窗口重新挂载：监听器就绪后再请求完整画面，避免帧先到没人收。
      if (detached) void api.requestFullFrame(sid).catch(() => {});
    })();
    return () => {
      disposed = true;
      un?.();
    };
  }, [sid, detached, drawFrame]);

  // 二进制帧通道（P0.1）：订阅成功后后端不再发 gfx:frame；失败/卸载时旧监听仍在，
  // 由后端回退旧事件，画面不会中断（不是半迁移）。
  useEffect(() => {
    let disposed = false;
    let unsub: (() => void) | null = null;
    void (async () => {
      const un = await subscribeGfxFrames(sid, (frame) => {
        if (disposed) return;
        const h = frame.header;
        drawFrame({
          header: h,
          bytes: frame.pixels,
          // 头里只放 Unix 毫秒的低 32 位：模 2^32 还原（49.7 天内精确）。
          latencyMs: h.atMsLo ? (Date.now() - h.atMsLo) >>> 0 : null,
          transport: "bin",
        });
      });
      if (disposed) {
        un?.();
        return;
      }
      unsub = un;
    })();
    return () => {
      disposed = true;
      unsub?.();
    };
  }, [sid, drawFrame]);

  // 远端 → 本地：RDP 复制的文本写入本机剪贴板（按 sid 过滤多会话串扰）。
  useEffect(() => {
    if (isVnc) return;
    let disposed = false;
    let un: (() => void) | undefined;
    void (async () => {
      const u = await onEvent(
        "rdp:clipboard",
        (p: { sid: number; text: string }) => {
          if (disposed || p.sid !== sid) return;
          // 写回本机剪贴板前先打标记，避免 1 秒轮询把远端刚复制的文本又宣告回远端。
          markRemoteTextClipboard(p.text);
          lastSyncedTextRef.current = p.text;
          // 优先走 Rust 侧写剪贴板：WebView 失焦时 navigator.clipboard 会被拒绝，
          // 远端复制的文本会静默丢失。浏览器预览模式仍用 Web API。
          if (isTauri) {
            void api.clipboardWriteText(p.text).catch(() => {});
          } else {
            void navigator.clipboard.writeText(p.text).catch(() => {});
          }
        },
      );
      // 卸载竞态：await 期间 cleanup 可能已经执行，此时必须立即自注销。
      if (disposed) {
        u();
        return;
      }
      un = u;
    })();
    return () => {
      disposed = true;
      un?.();
    };
  }, [sid, isVnc]);

  // 远端 → 本地：RDP 收到文件/目录后记录到当前画布（支持右上角拖出到本机，以及拖出窗口时自动接续原生 OLE 拖放）。
  useEffect(() => {
    if (isVnc) return;
    let disposed = false;
    let un: (() => void) | undefined;
    void (async () => {
      const u = await onEvent(
        "rdp:files",
        (p: { sid?: number; dir: string; files?: string[]; copied: number; error?: string | null }) => {
          if (disposed || p.sid !== sid || !p.dir) return;
          const files = p.files ?? [];
          markRemoteFileClipboard(files);
          if (files.length > 0) {
            lastSyncedFilesRef.current = files.join("\n");
            setRemoteReceivedFiles({ dir: p.dir, files });
            if (dragOutPendingRef.current) {
              dragOutPendingRef.current = false;
              if (dragOutTimerRef.current != null) {
                window.clearTimeout(dragOutTimerRef.current);
                dragOutTimerRef.current = null;
              }
              // 若用户仍按住鼠标左键，立即接续 Windows 原生文件拖出（DoDragDrop）。
              void api.clipboardStartFileDrag(files, true).catch(() => {});
            }
          }
        },
      );
      if (disposed) {
        u();
        return;
      }
      un = u;
    })();
    return () => {
      disposed = true;
      if (dragOutTimerRef.current != null) {
        window.clearTimeout(dragOutTimerRef.current);
        dragOutTimerRef.current = null;
      }
      un?.();
    };
  }, [sid, isVnc]);

  // 当前窗格激活时把焦点交给画布（键盘才有接收者）；失焦释放远程修饰键。
  useEffect(() => {
    if (active) canvasRef.current?.focus();
    else releaseModifiers();
  }, [active, releaseModifiers]);

  // 指针在画布外释放 / 窗口失焦时补发 mouseup，避免“按下不松开”。
  useEffect(() => {
    const up = (ev: MouseEvent) => {
      const b = pressedButton.current;
      if (b == null) return;
      sendMouseButton(ev.clientX, ev.clientY, b, false);
      pressedButton.current = null;
    };
    const blur = () => {
      releaseModifiers();
      const b = pressedButton.current;
      if (b != null) {
        const canvas = canvasRef.current;
        if (canvas) {
          const rect = canvas.getBoundingClientRect();
          sendMouseButton(rect.left + rect.width / 2, rect.top + rect.height / 2, b, false);
        }
        pressedButton.current = null;
      }
    };
    window.addEventListener("mouseup", up);
    window.addEventListener("blur", blur);
    return () => {
      window.removeEventListener("mouseup", up);
      window.removeEventListener("blur", blur);
    };
  }, [sendMouseButton, releaseModifiers]);

  /** 修饰键按下/松开时同步给远端；按物理 code 区分左右，右修饰键带 EXTENDED。 */
  const syncModifiers = (e: React.KeyboardEvent<HTMLCanvasElement>) => {
    const mask = modifierMask(e.nativeEvent);
    // 1) 本事件就是修饰键：按物理 code 精确同步，左右键互不干扰。
    const c = MOD_CODES[e.code];
    if (c) {
      const downNow = e.type === "keydown";
      if (downNow !== downMods.current.has(e.code)) {
        sendKey(isVnc ? c.vnc : c.rdp, downNow, mask, !isVnc && !!c.extended);
        if (downNow) downMods.current.add(e.code);
        else downMods.current.delete(e.code);
      }
      return;
    }
    // 2) 普通按键：补齐逻辑修饰键状态（兼容焦点切换时已按住的修饰键）。
    //    左键作为缺省代表；若对应右键已按下则不重复补发。
    const logical: [string, boolean, string][] = [
      ["ShiftLeft", e.shiftKey, "ShiftRight"],
      ["ControlLeft", e.ctrlKey, "ControlRight"],
      ["AltLeft", e.altKey, "AltRight"],
      ["MetaLeft", e.metaKey, "MetaRight"],
    ];
    for (const [left, downNow, right] of logical) {
      const anyDown = downMods.current.has(left) || downMods.current.has(right);
      if (downNow === anyDown) continue;
      if (downNow) {
        const lc = MOD_CODES[left];
        sendKey(isVnc ? lc.vnc : lc.rdp, true, mask);
        downMods.current.add(left);
      } else {
        for (const physical of [left, right]) {
          if (!downMods.current.has(physical)) continue;
          const cc = MOD_CODES[physical];
          sendKey(isVnc ? cc.vnc : cc.rdp, false, mask, !isVnc && !!cc.extended);
          downMods.current.delete(physical);
        }
      }
    }
  };

  // 画布聚焦时一律吞掉浏览器默认行为（Tab 切焦点、方向键滚动、Ctrl+F 查找、
  // F5 刷新等），全部交给远端。终端的 Ctrl+F 搜索由 xterm 在自身焦点下处理，互不干扰。
  const onKeyDown = (e: React.KeyboardEvent<HTMLCanvasElement>) => {
    // Alt+F4 是系统窗口关闭键：必须放行，否则 RDP/VNC 画布聚焦时无法退出应用。
    if (e.altKey && e.key === "F4") return;
    e.preventDefault();
    // 修饰键先同步；Ctrl+V 时把 V 键延后到本机剪贴板文本送出之后再发，
    // 避免远端先发 FormatDataRequest 而本地后端尚未拿到文本（会回 error）。
    syncModifiers(e);
    const mask = modifierMask(e.nativeEvent);
    const code = keyCodeFor(e.code, e.key, isVnc);
    const extended = !isVnc && isRdpExtendedKey(e.code);
    const isRdpPaste =
      !isVnc && e.ctrlKey && !e.altKey && (e.key === "v" || e.key === "V");
    if (isRdpPaste) {
      // 先检查本机剪贴板是否有尚未同步的新文件/文本：
      // - 未变化时不再重复发 FormatList（避免打断远端已有剪贴板）；
      // - 有新内容时等待 FormatList 生效后再发按键，并处理期间提前松开 V/Ctrl 的竞态，防止卡键或打出字母 v。
      const pasteState = { vReleased: false, ctrlReleased: false };
      pendingPasteRef.current = pasteState;
      void (async () => {
        try {
          const synced = await syncLocalClipboardIfChanged(false).catch(() => "unchanged" as const);
          if (synced !== "unchanged") {
            await new Promise((r) => window.setTimeout(r, 150));
          }
        } finally {
          if (pendingPasteRef.current === pasteState) {
            pendingPasteRef.current = null;
          }
          if (code != null) {
            if (pasteState.ctrlReleased) {
              // 用户已在异步等待期间松开 Ctrl+V：补发完整 Ctrl+V 按下与抬起。
              sendKey(0x1d, true, 2);
              sendKey(code, true, 2, extended);
              sendKey(code, false, 2, extended);
              sendKey(0x1d, false, 0);
            } else if (pasteState.vReleased) {
              // Ctrl 仍按住、V 已松开：成对补发 V 按下与抬起。
              sendKey(code, true, mask, extended);
              sendKey(code, false, mask, extended);
            } else {
              sendKey(code, true, mask, extended);
            }
          }
        }
      })();
      return;
    }
    const isVncPaste =
      isVnc && (e.ctrlKey || e.metaKey) && !e.altKey && (e.key === "v" || e.key === "V");
    if (isVncPaste) {
      // 重复按键在等待期间忽略；Ctrl 已由 syncModifiers 发送 KeyDown。
      const started = startVncPaste(pendingVncPasteRef.current);
      if (!started.started) return;
      const pasteState = started.pending;
      pendingVncPasteRef.current = pasteState;
      void readLocalClipboardText()
        .then((text) => {
          if (pendingVncPasteRef.current !== pasteState) return;
          if (text) send({ Clipboard: text });
        })
        .catch(() => {})
        .finally(() => {
          if (pendingVncPasteRef.current !== pasteState) return;
          pendingVncPasteRef.current = null;
          if (code == null) {
            if (pasteState.ctrlReleased) releaseControlModifiers();
            return;
          }
          const done = completeVncPaste(pasteState, code, mask);
          for (const ev of done.events) {
            sendKey(ev.code, ev.down, ev.modifiers, false);
          }
          if (done.releaseCtrl) releaseControlModifiers();
          if (done.suppressVKeyUp) suppressVKeyUpRef.current = true;
        });
      return;
    }
    if (code != null) {
      sendKey(code, true, mask, extended);
    }
  };

  const onKeyUp = (e: React.KeyboardEvent<HTMLCanvasElement>) => {
    e.preventDefault();
    if (suppressVKeyUpRef.current && (e.key === "v" || e.key === "V")) {
      suppressVKeyUpRef.current = false;
      return;
    }
    const pendingVnc = pendingVncPasteRef.current;
    if (pendingVnc) {
      const decision = handleVncPasteKeyUp(pendingVnc, e.key, e.code);
      if (decision.swallow) {
        pendingVncPasteRef.current = decision.pending;
        return;
      }
    }
    const pending = pendingPasteRef.current;
    if (pending) {
      if (e.key === "v" || e.key === "V") {
        pending.vReleased = true;
        return;
      }
      if (e.code === "ControlLeft" || e.code === "ControlRight") {
        pending.ctrlReleased = true;
      }
    }
    const code = keyCodeFor(e.code, e.key, isVnc);
    if (code != null) {
      sendKey(code, false, modifierMask(e.nativeEvent), !isVnc && isRdpExtendedKey(e.code));
    }
    syncModifiers(e);
  };

  const onMouseMove = (e: React.MouseEvent<HTMLCanvasElement>) => {
    const now = performance.now();
    // VNC 已走无锁后台批量写，60Hz(16ms) 跟手度更好；RDP 保持 25ms 防输入队列拥塞。
    const minInterval = isVnc ? 16 : 25;
    if (now - lastMouseMoveRef.current < minInterval) return;
    lastMouseMoveRef.current = now;
    const canvas = canvasRef.current;
    if (!canvas) return;
    const rect = canvas.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const x = Math.max(0, Math.min(Math.max(0, canvas.width - 1), Math.round(((e.clientX - rect.left) / rect.width) * canvas.width)));
    const y = Math.max(0, Math.min(Math.max(0, canvas.height - 1), Math.round(((e.clientY - rect.top) / rect.height) * canvas.height)));
    send({ MouseMove: { x, y } });
  };

  const onMouseDown = (e: React.MouseEvent<HTMLCanvasElement>) => {
    e.preventDefault();
    canvasRef.current?.focus();
    const b = [0, 1, 2].indexOf(e.button);
    if (b < 0) return;
    pressedButton.current = b;
    dragStartPosRef.current = b === 0 ? { x: e.clientX, y: e.clientY } : null;
    sendMouseButton(e.clientX, e.clientY, b, true);
  };

  const onWheel = (e: React.WheelEvent<HTMLCanvasElement>) => {
    if (!isVnc || e.deltaY === 0) return;
    e.preventDefault();
    const btn = e.deltaY < 0 ? 3 : 4; // RFB 滚轮上(3) / 下(4)
    sendMouseButton(e.clientX, e.clientY, btn, true);
    sendMouseButton(e.clientX, e.clientY, btn, false);
  };

  const onMouseUp = (e: React.MouseEvent<HTMLCanvasElement>) => {
    const b = pressedButton.current;
    dragStartPosRef.current = null;
    if (b == null) return;
    sendMouseButton(e.clientX, e.clientY, b, false);
    pressedButton.current = null;
  };

  /**
   * 远端文件拖出窗口：用户在 RDP 画布内按住左键拖动选中文件并移出窗口边界时，
   * 先发 Esc 取消远端桌面拖拽（防止误移动远端文件），松开远端左键，等待远端资源管理器
   * 退出拖拽循环后再发送 Ctrl+C 触发 CLIPRDR 下载；下载完成后自动写回本机剪贴板，
   * 若左键仍按住则直接接续 Windows 原生 OLE 拖放。
   */
  const onWrapMouseLeave = useCallback(
    (e: React.MouseEvent<HTMLDivElement>) => {
      if (isVnc || !isTauri || pressedButton.current !== 0) return;
      const start = dragStartPosRef.current;
      if (!start) return;
      // 仅在光标真正移出应用窗口边缘时触发（移到顶部标签栏/侧栏不误触发）。
      const exitedWindow =
        e.clientX <= 4 ||
        e.clientY <= 4 ||
        e.clientX >= window.innerWidth - 4 ||
        e.clientY >= window.innerHeight - 4;
      if (!exitedWindow) return;
      const dist = Math.hypot(e.clientX - start.x, e.clientY - start.y);
      if (dist < 8) return;
      // 取消远端进行中的拖拽并释放远端左键，避免文件被误拖进远端其它文件夹。
      sendKey(0x01, true, 0); // Esc down
      sendKey(0x01, false, 0); // Esc up
      sendMouseButton(start.x, start.y, 0, false);
      pressedButton.current = null;
      dragStartPosRef.current = null;

      dragOutPendingRef.current = true;
      if (dragOutTimerRef.current != null) window.clearTimeout(dragOutTimerRef.current);
      dragOutTimerRef.current = window.setTimeout(() => {
        dragOutPendingRef.current = false;
        dragOutTimerRef.current = null;
      }, 15_000);

      // 等待远端 Explorer 退出 DoDragDrop 模态循环后再发 Ctrl+C，避免按键被吞。
      window.setTimeout(() => {
        sendKey(0x1d, true, 2);
        sendKey(0x2e, true, 2);
        sendKey(0x2e, false, 2);
        sendKey(0x1d, false, 0);
      }, 120);
      onToast("info", "正在从远端提取文件，完成后可直接拖出或在本机粘贴…");
    },
    [isVnc, sendKey, sendMouseButton, onToast],
  );

  /** 从右上角芯片主动发起原生文件拖出（Windows OLE DoDragDrop；macOS/Linux 回退打开落地目录）。 */
  const onDragOutChipMouseDown = useCallback(
    (e: React.MouseEvent<HTMLButtonElement>) => {
      if (e.button !== 0 || !remoteReceivedFiles?.files.length) return;
      e.preventDefault();
      e.stopPropagation();
      const { files, dir } = remoteReceivedFiles;
      void api
        .clipboardStartFileDrag(files, false)
        .then((dropped) => {
          if (dropped) {
            onToast("info", `已拖出复制 ${files.length} 个项目`);
          }
        })
        .catch(() => {
          // macOS / Linux 暂不支持跨窗 OLE 拖出：已写入系统剪贴板，同时打开目录方便直接从 Finder/文件管理器拖拽。
          void api.openLocalPath(dir).catch(() => {});
          onToast("info", "已复制到系统剪贴板并打开落地目录，可直接粘贴或从目录拖出");
        });
    },
    [remoteReceivedFiles, onToast],
  );

  // 画布按容器等比缩放（可放大也可缩小）：RDP/VNC 桌面始终铺满可用区域。
  const wrapRef = useRef<HTMLDivElement>(null);
  const fitRef = useRef<() => void>(() => {});
  const [display, setDisplay] = useState<{ w: number; h: number } | null>(null);
  useEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    let reportTimer: number | undefined;
    // 上报画布区域尺寸：仅「跟随窗口」分辨率会让后端规格变化，此时再下发
    // DisplayControl resize（服务器不支持时后端静默保持原尺寸）。
    const reportViewport = () => {
      const cw = el.clientWidth;
      const ch = el.clientHeight;
      if (!cw || !ch) return;
      void api
        .setGfxViewport(cw, ch, sid)
        .then((spec) => {
          if (!spec || isVnc) return;
          return api.resizeSessionDisplay(sid, spec.width, spec.height);
        })
        .catch(() => {});
    };
    const fit = () => {
      const c = canvasRef.current;
      const cw = el.clientWidth;
      const ch = el.clientHeight;
      if (!c || !cw || !ch || !c.width || !c.height) return;
      const scale = Math.min(cw / c.width, ch / c.height);
      setDisplay({
        w: Math.max(1, Math.floor(c.width * scale)),
        h: Math.max(1, Math.floor(c.height * scale)),
      });
    };
    const onResize = () => {
      fit();
      // 拖拽分隔条会连续触发：300ms 静默后再上报/下发，避免刷爆输入队列。
      if (reportTimer) window.clearTimeout(reportTimer);
      reportTimer = window.setTimeout(reportViewport, 300);
    };
    fitRef.current = fit;
    const ro =
      typeof ResizeObserver !== "undefined" ? new ResizeObserver(onResize) : null;
    ro?.observe(el);
    fit();
    reportTimer = window.setTimeout(reportViewport, 300);
    return () => {
      if (reportTimer) window.clearTimeout(reportTimer);
      ro?.disconnect();
    };
  }, [sid, isVnc]);

  return (
    <div
      ref={wrapRef}
      onMouseLeave={onWrapMouseLeave}
      className="relative grid min-h-0 flex-1 place-items-center overflow-hidden bg-termbg"
    >
      {!connected && (
        <div className="absolute z-10 flex flex-col items-center gap-3 text-txt3">
          <Loader2 className="size-6 animate-spin" />
          <div className="text-xs">
            正在建立 {proto} 会话（TLS / NLA 认证中）…
          </div>
        </div>
      )}
      {dragActive && (
        <div className="pointer-events-none absolute inset-2 z-20 grid place-items-center rounded-lg border-2 border-dashed border-accent bg-accentdim/60 text-xs font-semibold text-accent">
          松开以发送到远端并粘贴（支持文件与目录树）
        </div>
      )}
      {!isVnc && connected && (
        <div className="absolute right-2 top-2 z-10 flex items-center gap-1.5">
          {isTauri && remoteReceivedFiles && remoteReceivedFiles.files.length > 0 && (
            <button
              type="button"
              title="按住拖动到本机桌面或资源管理器窗口，即可将远端文件拖出复制"
              onMouseDown={onDragOutChipMouseDown}
              className="flex cursor-grab items-center gap-1 rounded-md border border-accent/50 bg-panel px-2 py-1 text-2xs text-accent shadow-lg hover:bg-accent/10 active:cursor-grabbing"
            >
              <FolderUp className="size-3.5" />
              拖出文件 ({remoteReceivedFiles.files.length})
            </button>
          )}
          <button
            type="button"
            title="同步剪贴板：把本机剪贴板的文件或文本送入远端（Ctrl+V 会自动执行）"
            onClick={syncClipboardToRemote}
            className="flex items-center gap-1 rounded-md border border-line bg-panel px-2 py-1 text-2xs text-txt2 shadow-lg hover:text-accent"
          >
            <ClipboardPaste className="size-3.5" />
            同步剪贴板
          </button>
        </div>
      )}
      {/* data-jsh-graphics：快捷键层据此识别图形画布焦点，
          否则 Ctrl+W/T/K 会被应用截走、永远送不到远端桌面。 */}
      <canvas
        ref={canvasRef}
        tabIndex={0}
        data-jsh-graphics
        style={display ? { width: display.w, height: display.h } : undefined}
        className="outline-none focus:ring-1 focus:ring-accent"
        onMouseMove={onMouseMove}
        onMouseDown={onMouseDown}
        onMouseUp={onMouseUp}
        onWheel={onWheel}
        onKeyDown={onKeyDown}
        onKeyUp={onKeyUp}
        onBlur={releaseModifiers}
        onContextMenu={(e) => e.preventDefault()}
      />
    </div>
  );
}

// ─── 文件面板（浏览 + 上传/下载）────────────────────────────────────────

/** 本地文件面板的“此电脑”伪路径：后端会返回所有盘符。 */
const DRIVES_PATH = "@drives";

// ─── 文件面板拖拽：远端拖出=下载 / 拖入=上传 ──────────────────────────────
/** 自定义 MIME：远端文件行 → 拖出到终端/本地面板触发下载。 */
const REMOTE_DRAG_MIME = "application/x-jokershell-remote";
/** 自定义 MIME：本地文件行 → 拖入远端面板时携带真实本地路径。 */
const LOCAL_DRAG_MIME = "application/x-jokershell-local";

type RemoteDragPayload = {
  sid: number;
  name: string;
  path: string;
  mode: "sftp" | "ftp" | "smb";
  isDir: boolean;
};
type LocalDragPayload = {
  sid: number;
  name: string;
  path: string;
  isDir: boolean;
};

function parseDragPayload<T>(raw: string): T | null {
  if (!raw) return null;
  try {
    return JSON.parse(raw) as T;
  } catch {
    return null;
  }
}

/** 字节数 → 简短可读文本（下载完成提示用）。 */
function formatBytes(n: number): string {
  if (n >= 1048576) return `${(n / 1048576).toFixed(1)} MB`;
  if (n >= 1024) return `${(n / 1024).toFixed(0)} KB`;
  return `${n} B`;
}

function dtTypes(dt: DataTransfer): string[] {
  return Array.from(dt.types || []);
}

/**
 * 从系统文件管理器拖入时，尝试识别是否包含目录。
 * WebView(Chromium) 提供 webkitGetAsEntry；拿不到时返回 false（退化为弹框确认）。
 */
function dragHasDirectory(dt: DataTransfer): boolean {
  for (const item of Array.from(dt.items || [])) {
    try {
      const entry = (
        item as DataTransferItem & {
          webkitGetAsEntry?: () => { isDirectory: boolean; isFile: boolean } | null;
        }
      ).webkitGetAsEntry?.();
      if (entry?.isDirectory) return true;
    } catch {
      // 部分 WebView 不支持该 API，静默退化为弹框确认流程。
    }
  }
  return false;
}

function FilePanel({
  sid,
  cwd,
  sftpKind,
  entries,
  status,
  mode,
  path,
  onPathChange,
  fileView,
  onFileViewChange,
  onToast,
  onRemoteDownload,
  transferTasks,
  centered = false,
  width = 272,
}: {
  sid: number;
  cwd: string;
  sftpKind: number;
  entries: FileItem[];
  status: string;
  mode: "sftp" | "local" | "ftp" | "smb";
  /** 当前路径：由 Workspace 按会话保存，切换标签恢复各自目录。 */
  path: string;
  onPathChange: (path: string) => void;
  /** 平铺 / 目录树视图：同样按会话保存。 */
  fileView: "flat" | "tree";
  onFileViewChange: (view: "flat" | "tree") => void;
  onToast: (kind: "error" | "info", text: string) => void;
  /** WorkspacePage 顶层的“拖出下载”入口（终端主区域 / 本地面板放置共用）。 */
  onRemoteDownload: (payload: RemoteDragPayload) => void;
  /** 统一传输中心任务：文件行内显示同名任务的进度。 */
  transferTasks: TransferTaskView[];
  /** 主区居中展示（常规 SMB 无终端时铺满居中容器，不用侧栏宽度）。 */
  centered?: boolean;
  /** 侧栏模式下的面板宽度（px，由 Workspace 分隔条拖拽调整）。 */
  width?: number;
}) {
  const isLocal = mode === "local";
  const isFtp = mode === "ftp";
  const isSmb = mode === "smb";
  // SUDO 提权只对 SSH+SFTP 会话有意义；LOCAL / FTP / SMB 不显示 sudo 入口。
  const isSftp = mode === "sftp";
  // 异步回调/确认操作校验当前 sid：切换会话后旧弹框不能拿新 sid 作用旧路径。
  const sidRef = useRef(sid);
  sidRef.current = sid;
  const onPathChangeRef = useRef(onPathChange);
  onPathChangeRef.current = onPathChange;
  const dirLoadSeqRef = useRef(0);
  const dirLoadRef = useRef<ReturnType<typeof beginDirLoad> | null>(null);
  // 行内进度：按文件名匹配当前任务（仅提示，完整信息在右侧传输面板）。
  const activeTaskFor = (name: string) =>
    transferTasks.find(
      (t) =>
        t.name === name &&
        (t.state === "running" || t.state === "queued" || t.state === "paused"),
    );
  const [localEntries, setLocalEntries] = useState<FileItem[]>([]);
  const [ftpEntries, setFtpEntries] = useState<FileItem[]>([]);
  // SMB 平铺视图：命令直接返回条目（与 FTP 一致），不依赖全局 file:entries 事件。
  const [smbEntries, setSmbEntries] = useState<FileItem[]>([]);
  const [busy, setBusy] = useState(false);
  const [editor, setEditor] = useState<EditorTarget | null>(null);
  const [notice, setNotice] = useState("");
  const [ctx, setCtx] = useState<{
    sid: number;
    x: number;
    y: number;
    entry?: FileItem;
    /** 右键目标自身的完整路径（空白区域 = 当前目录）。 */
    targetPath: string;
    targetIsDir: boolean;
    /** 目标所在的父目录（文件的新建/上传落在父目录，目录则落在自身）。 */
    parentDir: string;
  } | null>(null);
  const [mkdirOpen, setMkdirOpen] = useState(false);
  const [mkdirName, setMkdirName] = useState("");
  // 打开弹框时立即捕获目标目录：右键菜单关闭后 ctx 会被清空。
  const [mkdirDir, setMkdirDir] = useState("");
  const [mkdirSid, setMkdirSid] = useState(sid);
  const [newFileOpen, setNewFileOpen] = useState(false);
  const [newFileName, setNewFileName] = useState("");
  const [newFileDir, setNewFileDir] = useState("");
  const [newFileSid, setNewFileSid] = useState(sid);
  const [newFileError, setNewFileError] = useState("");
  const [deleteTarget, setDeleteTarget] = useState<{
    sid: number;
    path: string;
    name: string;
    isDir: boolean;
  } | null>(null);
  const [deleteError, setDeleteError] = useState("");
  // 目录树当前选中目录：工具栏上传/压缩上传/新建目录都以它为目标。
  const [treeTargetDir, setTreeTargetDir] = useState(path);
  // SMB 服务端修改：RDP 受限管理员开关（先查询，未启用时弹框确认写入）。
  const [ramConfirm, setRamConfirm] = useState(false);
  // ramConfirm 弹框的 Esc 关闭（window 级监听，不依赖焦点）。
  useEffect(() => {
    if (!ramConfirm) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setRamConfirm(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [ramConfirm]);
  // SFTP sudo 提权密码弹框（结果由 sftp:state 事件更新胶囊 / 状态栏）。
  const [sudoOpen, setSudoOpen] = useState(false);
  // 文件重命名弹框（替代原生 window.prompt）。
  const [renameEntry, setRenameEntry] = useState<{
    sid: number;
    from: string;
    oldName: string;
  } | null>(null);
  // 拖拽视觉反馈：容器高亮 + 正在拖出的行。
  const [dropActive, setDropActive] = useState(false);
  const [dragName, setDragName] = useState<string | null>(null);
  const [treeRefreshToken, setTreeRefreshToken] = useState(0);
  const [treeCollapseToken, setTreeCollapseToken] = useState(0);
  const [treeNodeCount, setTreeNodeCount] = useState(0);
  const [filterQuery, setFilterQuery] = useState("");
  const [showHidden, setShowHidden] = useState(true);
  const [sortKey, setSortKey] = useState<"name" | "size">("name");
  const [sortDir, setSortDir] = useState<"asc" | "desc">("asc");
  const [selectedFlatName, setSelectedFlatName] = useState<string | null>(null);
  const [selectedTreeItem, setSelectedTreeItem] = useState<{
    name: string;
    path: string;
    isDir: boolean;
    size: number;
    isRoot: boolean;
  } | null>(null);
  const [pathEditing, setPathEditing] = useState(false);
  const [pathDraft, setPathDraft] = useState("");
  const [propsTarget, setPropsTarget] = useState<{
    name: string;
    path: string;
    isDir: boolean;
    size: number;
  } | null>(null);

  const rawDisplayed = isLocal
    ? localEntries
    : isFtp
      ? ftpEntries
      : isSmb
        ? smbEntries
        : entries;

  const displayed = useMemo(() => {
    const q = filterQuery.trim().toLowerCase();
    const filtered = rawDisplayed.filter((e) => {
      if (!showHidden && e.name.startsWith(".")) return false;
      if (q && !e.name.toLowerCase().includes(q)) return false;
      return true;
    });
    const factor = sortDir === "asc" ? 1 : -1;
    return [...filtered].sort((a, b) => {
      if (a.isDir !== b.isDir) return a.isDir ? -1 : 1;
      if (sortKey === "size" && !a.isDir && !b.isDir && a.size !== b.size) {
        return (a.size - b.size) * factor;
      }
      return (
        a.name.localeCompare(b.name, undefined, {
          numeric: true,
          sensitivity: "base",
        }) * factor
      );
    });
  }, [rawDisplayed, filterQuery, showHidden, sortKey, sortDir]);

  const copyText = useCallback(
    async (text: string, label: string) => {
      if (!text) return;
      try {
        if (isTauri) {
          await api.clipboardWriteText(text);
        } else {
          await navigator.clipboard.writeText(text);
        }
        onToast("info", `已复制${label}：${text}`);
      } catch (e) {
        try {
          await navigator.clipboard.writeText(text);
          onToast("info", `已复制${label}：${text}`);
        } catch {
          onToast("error", `复制失败：${String(e)}`);
        }
      }
    },
    [onToast],
  );

  const quoteShellPath = (p: string) =>
    isLocal
      ? `"${p.replace(/"/g, '""')}"`
      : `'${p.replace(/'/g, "'\\''")}'`;

  const fmtFileSize = (size: number) => {
    if (size >= 1073741824) return `${(size / 1073741824).toFixed(1)}G`;
    if (size >= 1048576) return `${(size / 1048576).toFixed(1)}M`;
    if (size >= 1024) return `${(size / 1024).toFixed(0)}K`;
    return `${size}B`;
  };

  const displayPath = (p: string) => {
    if (isLocal) {
      if (!p) return "主目录";
      if (p === DRIVES_PATH) return "此电脑";
      return p;
    }
    return p || "/";
  };

  const isWindowsDriveRoot = (p: string) => isLocal && /^[A-Za-z]:\\?$/.test(p.trim());

  const refresh = () => {
    // 目录树模式：树组件收到 token 后自行重载已展开节点。
    // 此时不能再对平铺 path 发一次列目录，否则会产生一条与树请求无关的
    // file:entries 事件，可能被 SFTP 串行队列误归属到当前节点。
    setTreeRefreshToken((n) => n + 1);
    if (fileView === "tree") return;
    if (isLocal) void loadLocal(path);
    else if (isFtp) void loadFtp(path);
    else if (isSmb) void loadSmb(path);
    else void api.listDir(sid, path);
  };

  const doMkdir = (p: string) =>
    isLocal
      ? api.localMkdir(p)
      : isSmb
        ? api.smbMkdir(sid, p)
        : isFtp
          ? api.ftpMkdir(sid, p)
          : api.fileMkdir(sid, p);
  const doRename = (from: string, to: string) =>
    isLocal
      ? api.localRename(from, to)
      : isSmb
        ? api.smbRename(sid, from, to)
        : isFtp
          ? api.ftpRename(sid, from, to)
          : api.fileRename(sid, from, to);
  const doRemove = (p: string, isDir = false) =>
    isLocal
      ? api.localRemove(p)
      : isSmb
        ? api.smbRemove(sid, p)
        : isFtp
          ? isDir
            ? api.ftpRemoveTree(sid, p)
            : api.ftpRemove(sid, p)
          : api.fileRemove(sid, p);

  // 本机主目录：Home 按钮用空路径表示主目录（后端列目录同样处理），
  // 但拼接操作目标时必须还原成真实路径，否则会落到进程工作目录。
  const [homeDir, setHomeDir] = useState("");
  useEffect(() => {
    if (!isLocal) return;
    void api
      .localHomeDir()
      .then((h) => {
        if (h) setHomeDir(h);
      })
      .catch(() => {});
  }, [isLocal]);

  /** 拼接完整路径（兼容 POSIX / Windows 分隔符，兼容目录树的根路径）。 */
  const joinPath = (parent: string, name: string) => {
    // SMB 路径相对共享根：根目录下必须是 `name`，不能是 `/name`。
    if (isSmb && !parent) return name;
    if (isLocal && !parent && homeDir) return joinEntryPath(homeDir, name, "\\");
    return joinEntryPath(parent, name, isLocal ? "\\" : "/");
  };
  const currentPath = (name: string) => joinPath(path, name);

  /** 工具栏操作目录：目录树模式必须用选中节点，而不是平铺视图的 path。 */
  const toolbarDir = () => (fileView === "tree" ? treeTargetDir || path : path);
  /** 替换完整路径的最后一段（重命名用）。 */
  const withName = (full: string, name: string) => replaceEntryName(full, name);

  const loadLocal = useCallback(async (dir: string) => {
    const req = beginDirLoad(dirLoadSeqRef.current, sid, mode, dir);
    dirLoadSeqRef.current = req.seq;
    dirLoadRef.current = req;
    try {
      const items = dir === DRIVES_PATH
        ? await api.listLocalDrives()
        : await api.readLocalDir(dir);
      if (!isCurrentDirLoad(req, dirLoadRef.current)) return;
      setLocalEntries(items);
    } catch {
      if (!isCurrentDirLoad(req, dirLoadRef.current)) return;
      setLocalEntries([]);
    }
  }, [sid, mode]);

  // 单次提示共用一个 timer：连续提示不能让旧的 timeout 提前清空新提示；
  // 卸载时也要清除，避免对已卸载组件 setState。
  const noticeTimerRef = useRef<number | null>(null);
  useEffect(
    () => () => {
      if (noticeTimerRef.current !== null) window.clearTimeout(noticeTimerRef.current);
    },
    [],
  );
  const showNotice = useCallback((text: string) => {
    setNotice(text);
    if (noticeTimerRef.current !== null) window.clearTimeout(noticeTimerRef.current);
    noticeTimerRef.current = window.setTimeout(() => {
      setNotice("");
      noticeTimerRef.current = null;
    }, 3000);
  }, []);
  // 暂停/取消不是失败：原样提示；其它错误带操作前缀。
  const noticeTransferError = (prefix: string, e: unknown) => {
    const msg = String(e);
    if (msg.includes("已暂停") || msg.includes("已取消")) showNotice(msg);
    else showNotice(`${prefix}：${msg}`);
  };

  // 所有会改变远端状态的异步操作统一走这里：防止重复提交、捕获 Promise 异常，
  // 并在卸载/切换会话后不会出现未处理的 rejection。
  const busyRef = useRef(false);
  const runBusy = useCallback(
    async (label: string, fn: () => Promise<void>) => {
      if (busyRef.current) return;
      busyRef.current = true;
      setBusy(true);
      try {
        await fn();
      } catch (e) {
        const msg = `${label}失败：${String(e)}`;
        showNotice(msg);
        onToast("error", msg);
      } finally {
        busyRef.current = false;
        setBusy(false);
      }
    },
    [onToast, showNotice],
  );

  const submitMkdir = () => {
    if (!isFilePanelTargetCurrent(mkdirSid, sid)) {
      setMkdirOpen(false);
      return;
    }
    const name = mkdirName.trim();
    const invalid = validateEntryName(name);
    if (invalid) {
      showNotice(invalid);
      return;
    }
    const opSid = sid;
    void runBusy("新建目录", async () => {
      await doMkdir(joinPath(mkdirDir, name));
      if (sidRef.current !== opSid) return;
      setMkdirOpen(false);
      refresh();
    });
  };

  /** 新建空文件：SFTP/SMB 走 write_remote_file，FTP 走 ftp_write_file，本地走 write_local_file。 */
  const submitNewFile = async () => {
    if (busyRef.current) return;
    if (!isFilePanelTargetCurrent(newFileSid, sid)) {
      setNewFileOpen(false);
      return;
    }
    const name = newFileName.trim();
    const invalid = validateEntryName(name);
    if (invalid) {
      setNewFileError(invalid);
      return;
    }
    const opSid = sid;
    const target = joinPath(newFileDir, name);
    busyRef.current = true;
    setBusy(true);
    setNewFileError("");
    try {
      if (isLocal) await api.writeLocalFile(target, "");
      else if (isFtp) await api.ftpWriteFile(sid, target, "");
      else await api.writeRemoteFile(sid, target, "");
      if (sidRef.current !== opSid) return;
      setNewFileOpen(false);
      refresh();
      onToast("info", `已新建文件：${name}`);
    } catch (e) {
      if (sidRef.current !== opSid) return;
      setNewFileError(String(e));
      onToast("error", `新建文件失败：${String(e)}`);
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  /** 删除确认后的真实动作；目录在 SFTP/FTP 后端递归删除。 */
  const submitDelete = async () => {
    const target = deleteTarget;
    if (!target || !isFilePanelTargetCurrent(target.sid, sid) || busyRef.current) {
      if (target && !isFilePanelTargetCurrent(target.sid, sid)) setDeleteTarget(null);
      return;
    }
    const opSid = sid;
    busyRef.current = true;
    setBusy(true);
    setDeleteError("");
    try {
      const result = await doRemove(target.path, target.isDir);
      if (sidRef.current !== opSid) return;
      setDeleteTarget(null);
      refresh();
      const detail =
        result && typeof result === "object" && "files" in result
          ? `（${result.files} 个文件 / ${result.directories} 个目录）`
          : "";
      onToast("info", `已删除：${target.name}${detail}`);
    } catch (e) {
      if (sidRef.current !== opSid) return;
      setDeleteError(String(e));
      onToast("error", `删除失败：${String(e)}`);
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  // FTP：命令直接返回列目录结果，并回写真实当前目录。
  const loadFtp = useCallback(async (dir: string) => {
    const req = beginDirLoad(dirLoadSeqRef.current, sid, mode, dir);
    dirLoadSeqRef.current = req.seq;
    dirLoadRef.current = req;
    try {
      const listing = await api.ftpListDir(sid, dir);
      if (!isCurrentDirLoad(req, dirLoadRef.current)) return;
      setFtpEntries(
        listing.entries.map((e) => ({ name: e.name, isDir: e.isDir, size: e.size })),
      );
      onPathChangeRef.current(listing.cwd);
    } catch (e) {
      if (!isCurrentDirLoad(req, dirLoadRef.current)) return;
      setFtpEntries([]);
      showNotice(`FTP 列目录失败：${String(e)}`);
    }
  }, [sid, mode, showNotice]);

  // SMB：与 FTP 相同，命令直接返回共享内条目；路径始终是共享根相对路径。
  const loadSmb = useCallback(async (dir: string) => {
    const req = beginDirLoad(dirLoadSeqRef.current, sid, mode, dir);
    dirLoadSeqRef.current = req.seq;
    dirLoadRef.current = req;
    try {
      const listing = await api.smbListDir(sid, dir);
      if (!isCurrentDirLoad(req, dirLoadRef.current)) return;
      setSmbEntries(
        listing.entries.map((e) => ({ name: e.name, isDir: e.isDir, size: e.size })),
      );
      onPathChangeRef.current(listing.path);
    } catch (e) {
      if (!isCurrentDirLoad(req, dirLoadRef.current)) return;
      setSmbEntries([]);
      showNotice(`SMB 列目录失败：${String(e)}`);
    }
  }, [sid, mode, showNotice]);

  // 切换会话 / 文件协议 / 视图时：先递增请求序号使在途响应失效，并清空旧会话
  // 残留的弹框/菜单/编辑器状态（避免确认操作拿新 sid 作用旧路径）。
  useEffect(() => {
    dirLoadSeqRef.current += 1;
    dirLoadRef.current = null;
    const reset = clearedFilePanelTransientState();
    setCtx(reset.ctx);
    setEditor(reset.editor);
    setMkdirOpen(reset.mkdirOpen);
    setMkdirDir(reset.mkdirDir);
    setMkdirSid(sid);
    setNewFileOpen(reset.newFileOpen);
    setNewFileDir(reset.newFileDir);
    setNewFileError(reset.newFileError);
    setNewFileSid(sid);
    setDeleteTarget(reset.deleteTarget);
    setDeleteError(reset.deleteError);
    setRenameEntry(reset.renameEntry);
    setPropsTarget(reset.propsTarget);
    setSudoOpen(reset.sudoOpen);
    setRamConfirm(reset.ramConfirm);
    setDropActive(reset.dropActive);
    setDragName(reset.dragName);
    setLocalEntries([]);
    setFtpEntries([]);
    setSmbEntries([]);
    setFilterQuery("");
    setSelectedFlatName(null);
    setSelectedTreeItem(null);
    setPathEditing(false);
    // 会话 / 模式 / 视图切换时先以面板路径兜底；目录树加载根节点后会立即上报真实 cwd。
    setTreeTargetDir(path);
    // path 有意不作为依赖：只在切换上下文时同步，避免平铺导航覆盖树的选中目标。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sid, mode, fileView]);

  // 本地：路径变化即加载（含“此电脑”）。sid 也作为依赖：两个本地会话之间
  // 切换时 path 可能同为 DRIVES_PATH，仍需重新列目录填充刚才重置的列表。
  useEffect(() => {
    if (isLocal) void loadLocal(path);
  }, [isLocal, loadLocal, path, sid]);

  // 远程：仅在平铺视图下于会话/模式切换时按该会话保存的路径列一次；
  // 目录树视图由 FileTree 自行加载，避免 FTP/SMB 挂载时重复并发列目录拖慢刷新。
  useEffect(() => {
    if (fileView === "tree") return;
    if (isFtp) void loadFtp(path);
    else if (isSmb) void loadSmb(path);
    else if (!isLocal) void api.listDir(sid, path || "/");
    // path 有意不作为依赖：导航处理器已经显式发起加载，这里只负责切会话时恢复。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sid, isLocal, isFtp, isSmb, fileView, loadFtp, loadSmb]);

  // 从目录树切回平铺：远程协议已由上面的 fileView effect 加载，这里仅补充本地视图。
  const prevFileViewRef = useRef(fileView);
  useEffect(() => {
    const prev = prevFileViewRef.current;
    prevFileViewRef.current = fileView;
    if (prev === fileView || fileView !== "flat") return;
    if (isLocal) void loadLocal(path);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [fileView]);

  const goUp = () => {
    if (isFtp) {
      const cur = path.replace(/\/+$/, "");
      const idx = cur.lastIndexOf("/");
      void loadFtp(idx > 0 ? cur.slice(0, idx) : "/");
      return;
    }
    if (isSmb) {
      // SMB 根目录是空串；父目录为空即回到共享根。
      const cur = path.replace(/\/+$/, "");
      const idx = cur.lastIndexOf("/");
      const parent = idx > 0 ? cur.slice(0, idx) : "";
      onPathChange(parent);
      void loadSmb(parent);
      return;
    }
    if (!isLocal) {
      // SFTP：按 POSIX 路径回到父目录，并主动刷新远端列表
      // （path 状态本身不会触发列目录）。
      const cur = path.replace(/\/+$/, "");
      const idx = cur.lastIndexOf("/");
      const parent = idx > 0 ? cur.slice(0, idx) : "/";
      onPathChange(parent);
      void api.listDir(sid, parent);
      return;
    }
    if (path === DRIVES_PATH) return;
    // 盘符根 (C:\) 或文件系统根 (/) 返回“此电脑”
    if (/^[A-Za-z]:[\\/]?$/.test(path) || /^[\\/]$/.test(path)) {
      onPathChange(DRIVES_PATH);
      return;
    }
    const parent = path.replace(/[\\/][^\\/]+$/, "");
    onPathChange(parent || (path.startsWith("/") ? "/" : DRIVES_PATH));
  };

  /**
   * picked 由拖拽本地面板条目时提供（已拿到真实本地路径）；
   * 未提供（按钮点击 / 系统文件管理器拖入）时仍用 dialog.open 弹框确认位置。
   */
  const upload = async (
    picked?: { path: string; isDir?: boolean },
    targetDir?: string,
  ) => {
    if (!isTauri || busy) return;
    const dir = targetDir ?? toolbarDir();
    setBusy(true);
    try {
      let file: string | null = picked?.path ?? null;
      if (!file) {
        const { open } = await import("@tauri-apps/plugin-dialog");
        file = (await open({ multiple: false })) as string | null;
      }
      if (!file) return;
      if (isSmb) {
        const name = file.split(/[\\/]/).pop() || "";
        if (picked?.isDir) {
          const r = await api.smbUploadDir(sid, file, dir);
          showNotice(
            `目录上传完成：${name}（${r.files} 个文件，${formatBytes(r.bytes)}${r.skipped ? `，跳过 ${r.skipped} 个链接` : ""}）`,
          );
        } else {
          const r = await api.smbUploadFile(sid, file, joinPath(dir, name));
          showNotice(`上传完成：${name}（${formatBytes(r.bytes)}）`);
        }
        refresh();
      } else if (isFtp) {
        // FTP 传输不走 SFTP TransferQueue：目录递归，单文件带续传（成功后刷新）。
        const name = file.split(/[\\/]/).pop() || "";
        if (picked?.isDir) {
          const r = await api.ftpUploadTree(sid, file, dir);
          showNotice(
            `目录上传完成：${name}（${r.files} 个文件${r.skippedLinks ? `，跳过 ${r.skippedLinks} 个链接` : ""}）`,
          );
        } else {
          const out = await api.ftpUploadResume(sid, file, joinPath(dir, name), true);
          if (out.mode === "append") showNotice(`已续传上传：${name}（追加 ${formatBytes(out.bytes)}）`);
          else if (out.mode === "rest") showNotice(`已从断点上传：${name}（${formatBytes(out.bytes)}）`);
          else if (out.mode === "complete") showNotice(`远端文件已完整，无需上传：${name}`);
          else showNotice(`上传完成：${name}`);
        }
        refresh();
      } else if (isLocal) {
        // 本地会话的“上传”= 从系统选择文件复制进当前目录（统一传输中心记录进度）。
        const name = file.split(/[\\/]/).pop() || "";
        await api.localCopy(file, joinPath(dir, name));
        refresh();
      } else {
        await api.startUpload(sid, dir, file);
        // SFTP 上传走异步 TransferQueue：启动后刷新当前目录，
        // 让新上传的文件尽快出现在列表中（无需重开标签页）。
        refresh();
      }
    } catch (e) {
      noticeTransferError("上传失败", e);
    } finally {
      setBusy(false);
    }
  };

  /** 目录递归上传：FTP/SMB 选择本地目录后逐项建远端目录并上传。 */
  const uploadDir = async (targetDir?: string) => {
    if (!isTauri || busy) return;
    if (!isFtp && !isSmb) {
      showNotice("目录递归上传仅支持 FTP / SMB 会话");
      return;
    }
    setBusy(true);
    try {
      const { open } = await import("@tauri-apps/plugin-dialog");
      const dirPath = (await open({ directory: true })) as string | null;
      if (!dirPath) return;
      if (isSmb) {
        const r = await api.smbUploadDir(sid, dirPath, targetDir ?? toolbarDir());
        showNotice(
          `目录上传完成：${r.files} 个文件（${formatBytes(r.bytes)}${r.skipped ? `，跳过 ${r.skipped} 个链接` : ""}）`,
        );
      } else {
        const r = await api.ftpUploadTree(sid, dirPath, targetDir ?? toolbarDir());
        showNotice(
          `目录上传完成：${r.files} 个文件${r.skippedLinks ? `，跳过 ${r.skippedLinks} 个链接` : ""}${r.skippedOther ? `，跳过 ${r.skippedOther} 个其它条目` : ""}`,
        );
      }
      refresh();
    } catch (e) {
      noticeTransferError("目录上传失败", e);
    } finally {
      setBusy(false);
    }
  };

  /** remotePath 由“拖出下载”提供，避免依赖面板当前目录（拖拽期间可能已切换）。 */
  const download = async (name: string, remotePath?: string) => {
    if (busy) return;
    setBusy(true);
    try {
      const remote = remotePath ?? currentPath(name);
      const { save } = await import("@tauri-apps/plugin-dialog");
      const local = (await save({ defaultPath: name })) as string | null;
      if (!local) return;
      if (isSmb) {
        // SMB 下载是命令内分块流式写盘：返回时文件已完整落盘。
        const r = await api.smbDownloadFile(sid, remote, local);
        showNotice(`下载完成：${formatBytes(r.bytes)}`);
        return;
      }
      if (isFtp) {
        // 本地已有同名文件：明确询问是否断点续传，避免默认覆盖或误追加。
        const info = await api.localPathInfo(local);
        if (info.exists && info.isDir) {
          showNotice("下载目标是一个目录，请选择文件路径");
          return;
        }
        let resume = true;
        if (info.exists && info.size > 0) {
          const { ask } = await import("@tauri-apps/plugin-dialog");
          resume = await ask(
            `本地已存在同名文件（${formatBytes(info.size)}），是否从断点续传？\n选择「否」将覆盖原文件。`,
            { title: "FTP 断点续传", kind: "warning" },
          );
        }
        const out = await api.ftpDownloadResume(sid, remote, local, resume);
        if (out.restFallback) {
          showNotice("服务器不支持 REST，已回退全量下载");
        } else if (out.resumedFrom > 0) {
          showNotice(`已从 ${formatBytes(out.resumedFrom)} 处续传：${formatBytes(out.bytes)}`);
        } else {
          showNotice("下载完成");
        }
        refresh();
        return;
      }
      await api.startDownload(sid, remote, local);
      // 下载会启动异步传输；刷新一次以确保远端列表状态一致。
      refresh();
      showNotice("下载完成");
    } catch (e) {
      noticeTransferError("下载失败", e);
    } finally {
      setBusy(false);
    }
  };

  /** 目录递归下载：FTP/SMB 选本地目录后逐文件流式写入（FTP 同名文件自动续传）。 */
  const downloadDir = async (remote: string, name: string) => {
    if (!isTauri || busy) return;
    setBusy(true);
    try {
      const { open } = await import("@tauri-apps/plugin-dialog");
      const localDir = (await open({ directory: true })) as string | null;
      if (!localDir) return;
      if (isFtp) {
        const r = await api.ftpDownloadTree(sid, remote, localDir);
        showNotice(
          `目录下载完成：${name}（${r.files} 个文件${r.skippedLinks ? `，跳过 ${r.skippedLinks} 个链接` : ""}${r.restFallbacks ? `，${r.restFallbacks} 个文件回退全量` : ""}）`,
        );
      } else {
        const r = await api.smbDownloadDir(sid, remote, localDir);
        showNotice(
          `目录下载完成：${name}（${r.files} 个文件${r.skipped ? `，跳过 ${r.skipped} 个链接` : ""}）`,
        );
      }
    } catch (e) {
      noticeTransferError("目录下载失败", e);
    } finally {
      setBusy(false);
    }
  };

  /** 压缩上传：本地目录 → tar.gz → 远端目标目录解压（仅 SFTP）。 */
  const compressUpload = async (targetDir: string) => {
    if (!isSftp) {
      showNotice("压缩上传仅支持 SFTP（FTP 远端无法保证解包能力）");
      return;
    }
    if (!isTauri) {
      showNotice("浏览器预览模式不支持压缩上传");
      return;
    }
    await runBusy("压缩上传", async () => {
      const { open } = await import("@tauri-apps/plugin-dialog");
      const local = (await open({ directory: true })) as string | null;
      if (!local) return;
      const msg = await api.uploadCompressed(sid, local, targetDir);
      refresh();
      onToast("info", msg || `压缩上传完成：${local}`);
    });
  };

  /** 压缩下载：文件或目录都打成 tar.gz 后下载并本地解压（仅 SFTP）。 */
  const compressDownload = async (remotePath: string) => {
    if (!isSftp) {
      showNotice("压缩下载仅支持 SFTP（FTP 不支持压缩传输：远端无法解压）");
      return;
    }
    if (!isTauri) {
      showNotice("浏览器预览模式不支持压缩下载");
      return;
    }
    await runBusy("压缩下载", async () => {
      const { open } = await import("@tauri-apps/plugin-dialog");
      const dir = (await open({ directory: true })) as string | null;
      if (!dir) return;
      const msg = await api.downloadCompressed(sid, remotePath, dir);
      refresh();
      onToast("info", msg || "压缩下载完成");
    });
  };

  // ── 拖拽：面板作为放置目标的判定与处理 ────────────────────────────────
  // 远端面板：接受“本地文件/本地面板条目”拖入 → 上传。
  // 本地面板：接受“远端 payload”拖入 → 下载。
  const acceptsDrop = (dt: DataTransfer) => {
    return isLocal
      ? dtTypes(dt).includes(REMOTE_DRAG_MIME) || dtTypes(dt).includes(LOCAL_DRAG_MIME)
      : dtTypes(dt).includes(LOCAL_DRAG_MIME) || dtTypes(dt).includes("Files");
  };

  const [dropHoverDir, setDropHoverDir] = useState<string | null>(null);
  const dropHoverDirRef = useRef<string | null>(null);
  const hoverExpandTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const lastHoverKeyRef = useRef<string | null>(null);

  const clearHoverExpand = useCallback(() => {
    if (hoverExpandTimerRef.current) {
      clearTimeout(hoverExpandTimerRef.current);
      hoverExpandTimerRef.current = null;
    }
    lastHoverKeyRef.current = null;
    dropHoverDirRef.current = null;
    setDropHoverDir(null);
  }, []);

  /** 根据屏幕 CSS 坐标命中当前悬停的文件夹行，并启动 550ms 自动展开定时器。 */
  const updateHoverDropTarget = useCallback(
    (clientX: number, clientY: number) => {
      const hit = document
        .elementFromPoint(clientX, clientY)
        ?.closest<HTMLElement>("[data-drop-dir]");
      const dir = hit?.getAttribute("data-drop-dir") ?? null;
      const key = hit?.getAttribute("data-drop-key") ?? dir;
      dropHoverDirRef.current = dir;
      setDropHoverDir(dir);
      if (key === lastHoverKeyRef.current) return;
      if (hoverExpandTimerRef.current) {
        clearTimeout(hoverExpandTimerRef.current);
        hoverExpandTimerRef.current = null;
      }
      lastHoverKeyRef.current = key;
      if (!dir || !key) return;
      hoverExpandTimerRef.current = setTimeout(() => {
        hoverExpandTimerRef.current = null;
        if (fileView === "tree") {
          window.dispatchEvent(
            new CustomEvent("jsh:tree-expand", { detail: { sid, key } }),
          );
        } else {
          enterDir(dir);
        }
      }, 550);
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [sid, fileView],
  );

  const onPanelDragOver = (ev: DragEvent<HTMLDivElement>) => {
    if (!acceptsDrop(ev.dataTransfer)) return;
    ev.preventDefault();
    ev.dataTransfer.dropEffect = "copy";
    setDropActive(true);
    updateHoverDropTarget(ev.clientX, ev.clientY);
  };

  const onPanelDragLeave = (ev: DragEvent<HTMLDivElement>) => {
    if (!ev.currentTarget.contains(ev.relatedTarget as Node | null)) {
      setDropActive(false);
      clearHoverExpand();
    }
  };

  const onPanelDrop = (ev: DragEvent<HTMLDivElement>) => {
    const targetDir = dropHoverDirRef.current || toolbarDir();
    setDropActive(false);
    clearHoverExpand();
    if (isLocal) {
      // 本地面板：远端条目拖入 → 下载（sid 必须匹配，避免串台）；
      // 本地面板条目拖入 → 本地复制（纳入统一传输中心）。
      const raw = ev.dataTransfer.getData(REMOTE_DRAG_MIME);
      if (raw) {
        ev.preventDefault();
        const payload = parseDragPayload<RemoteDragPayload>(raw);
        // 本地文件面板不按 sid 过滤：payload 自带来源会话，下载用那个会话。
        if (!payload) return;
        onRemoteDownload(payload);
        return;
      }
      const localRaw = ev.dataTransfer.getData(LOCAL_DRAG_MIME);
      if (localRaw) {
        ev.preventDefault();
        const lp = parseDragPayload<LocalDragPayload>(localRaw);
        if (!lp) return;
        if (lp.isDir) {
          showNotice("本地目录复制暂不支持（请选择文件）");
          return;
        }
        void api
          .localCopy(lp.path, joinPath(targetDir, lp.name))
          .then(refresh)
          .catch((e) => showNotice(`本地复制失败：${String(e)}`));
      }
      return;
    }
    // 远端面板：只处理上传，忽略从远端拖回来的条目。
    if (dtTypes(ev.dataTransfer).includes(REMOTE_DRAG_MIME)) {
      ev.preventDefault();
      showNotice("远程条目请拖到终端、本地面板或窗口外下载");
      return;
    }
    const localRaw = ev.dataTransfer.getData(LOCAL_DRAG_MIME);
    if (localRaw) {
      ev.preventDefault();
      const lp = parseDragPayload<LocalDragPayload>(localRaw);
      if (lp) {
        if (lp.isDir && isSftp) {
          void runBusy("目录上传", async () => {
            const msg = await api.uploadCompressed(sid, lp.path, targetDir);
            refresh();
            onToast("info", msg || `目录上传完成：${lp.name}`);
          });
          return;
        }
        void upload({ path: lp.path, isDir: lp.isDir }, targetDir);
        return;
      }
    }
    if (dtTypes(ev.dataTransfer).includes("Files")) {
      ev.preventDefault();
      // WebView 里拿不到系统拖拽文件的真实路径，弹框确认；
      // FTP/SMB 目录改为目录选择框，选完后递归上传。
      if ((isFtp || isSmb) && dragHasDirectory(ev.dataTransfer)) {
        void uploadDir(targetDir);
        return;
      }
      void upload(undefined, targetDir);
    }
  };

  // 双击文件：在应用内嵌编辑器打开（本地/远程皆可编辑）。
  // fullPath 由目录树节点提供；平铺模式不传，沿用当前目录推导。
  const openEntry = (e: FileItem, fullPath?: string) => {
    if (e.isDir) return; // 目录由单击负责导航
    const p = fullPath ?? (isLocal
      ? (e as FileItem & { path?: string }).path || currentPath(e.name)
      : currentPath(e.name));
    setEditor({
      kind: isLocal ? "local" : isFtp ? "ftp" : isSmb ? "smb" : "remote",
      sid,
      path: p,
      name: e.name,
    });
  };

  /** 进入目录：平铺视图会切到该目录；目录树保留展开状态，仅同步当前路径。 */
  const enterDir = (target: string) => {
    onPathChange(target);
    if (isLocal) void loadLocal(target);
    else if (isFtp) void loadFtp(target);
    else if (isSmb) void loadSmb(target);
    else void api.listDir(sid, target || "/");
  };

  // sftp:state 的 kind 来自后端 SudoStateChanged：1=Enabled 2=Disabled 3=其它。
  // 启用后 rt.sftp 已被 sudo sftp-server 替换，所有文件操作均以 root 权限执行。
  const pill =
    sftpKind === 1
      ? {
          text: "SUDO ✓",
          cls: "text-ok",
          title:
            "SUDO 已启用 · 文件操作以 root 权限执行（点击重新探测；重新连接会话可恢复普通权限）",
        }
      : sftpKind === 2
        ? { text: "SUDO ✕", cls: "text-txt3", title: "SUDO 未启用 · 点击探测" }
        : sftpKind === 3
          ? { text: "SUDO …", cls: "text-warn", title: "正在探测 SUDO 状态…" }
          : { text: "SUDO", cls: "text-txt2", title: "点击探测 SUDO 状态" };

  // 右键菜单头部与分组项：按目标（空白 / 文件 / 目录）和协议能力生成，图标 + 分组线更易扫视。
  const menuHeader: ContextMenuHeader | undefined = ctx
    ? ctx.entry
      ? {
          title: ctx.entry.name,
          subtitle: ctx.entry.isDir
            ? "文件夹"
            : `${fileTypeLabel(ctx.entry.name, false)}${ctx.entry.size > 0 ? ` · ${fmtFileSize(ctx.entry.size)}` : ""}`,
          icon: (
            <FileTypeIcon
              name={ctx.entry.name}
              isDir={ctx.entry.isDir}
              className="size-3.5"
            />
          ),
        }
      : {
          title: displayPath(ctx.targetIsDir ? ctx.targetPath : ctx.parentDir),
          subtitle: "目标目录",
          icon: <FolderOpen className="size-3.5 text-warn" />,
        }
    : undefined;

  const menuItems: ContextMenuEntry[] = (() => {
    const items: ContextMenuEntry[] = [];
    if (!ctx || ctx.sid !== sid) return items;
    const targetPath = ctx.targetPath;
    const targetDir = ctx.targetIsDir ? ctx.targetPath : ctx.parentDir;
    const entry = ctx.entry;
    const isDrive = Boolean(entry && isWindowsDriveRoot(targetPath));
    const hasTerminal = isSftp || isLocal;
    const localAtDrives = isLocal && targetDir === DRIVES_PATH;
    const effectiveCopyPath =
      targetPath === DRIVES_PATH ? "" : targetPath || displayPath(targetDir);

    // 1) 主操作：打开 / 进入 / 系统文件管理器
    if (entry) {
      if (entry.isDir && fileView === "flat") {
        items.push({
          label: "进入目录",
          icon: <FolderOpen className="size-3.5" />,
          onClick: () => enterDir(targetPath),
        });
      } else if (!entry.isDir) {
        items.push({
          label: "在内置编辑器打开",
          icon: <FileEdit className="size-3.5" />,
          onClick: () => openEntry(entry, targetPath),
        });
      }
      if (isLocal && targetPath && targetPath !== DRIVES_PATH) {
        if (!entry.isDir) {
          items.push({
            label: "用系统程序打开",
            icon: <ExternalLink className="size-3.5" />,
            onClick: () => {
              void api
                .openLocalPath(targetPath)
                .catch((err) => showNotice(`打开失败：${String(err)}`));
            },
          });
        }
        items.push({
          label: entry.isDir ? "在文件管理器中打开" : "打开所在目录",
          icon: <FolderOpen className="size-3.5" />,
          onClick: () => {
            const dirToOpen = entry.isDir ? targetPath : ctx.parentDir;
            if (!dirToOpen || dirToOpen === DRIVES_PATH) return;
            void api
              .openLocalPath(dirToOpen)
              .catch((err) => showNotice(`打开目录失败：${String(err)}`));
          },
        });
      }
      if (items.length > 0) items.push("separator");
    }

    // 2) 终端联动（SSH/SFTP 与 Local Shell）
    if (hasTerminal && !localAtDrives) {
      const cdDir = targetDir || (isLocal ? "" : "/");
      if (cdDir) {
        items.push({
          label: "在终端进入此目录",
          icon: <TerminalSquare className="size-3.5" />,
          onClick: () => {
            const cmd = isLocal
              ? `cd /d ${quoteShellPath(cdDir)}\r`
              : `cd ${quoteShellPath(cdDir)}\n`;
            void api
              .terminalInput(sid, cmd)
              .then(() => onToast("info", `已在终端切换至：${cdDir}`))
              .catch((err) => showNotice(`发送终端命令失败：${String(err)}`));
          },
        });
      }
      if (effectiveCopyPath) {
        items.push({
          label: "发送路径到终端",
          icon: <Send className="size-3.5" />,
          onClick: () => {
            void api
              .terminalInput(sid, `${quoteShellPath(effectiveCopyPath)} `)
              .catch((err) => showNotice(`发送路径失败：${String(err)}`));
          },
        });
      }
      items.push("separator");
    }

    // 3) 新建与上传
    items.push({
      label: "新建目录",
      icon: <FolderPlus className="size-3.5" />,
      disabled: busy || localAtDrives,
      reason: localAtDrives ? "请先进入磁盘" : undefined,
      onClick: () => {
        setMkdirName("");
        setMkdirDir(targetDir);
        setMkdirSid(sid);
        setMkdirOpen(true);
      },
    });
    items.push({
      label: "新建文件",
      icon: <FilePlus className="size-3.5" />,
      disabled: busy || localAtDrives,
      reason: localAtDrives ? "请先进入磁盘" : undefined,
      onClick: () => {
        setNewFileName("");
        setNewFileDir(targetDir);
        setNewFileSid(sid);
        setNewFileError("");
        setNewFileOpen(true);
      },
    });

    if (isSftp || isFtp || isSmb) {
      items.push({
        label: "上传文件到此处",
        icon: <Upload className="size-3.5" />,
        disabled: busy,
        onClick: () => void upload(undefined, targetDir),
      });
    }
    if (isFtp || isSmb) {
      items.push({
        label: "上传目录到此处",
        icon: <FolderUp className="size-3.5" />,
        hint: "递归",
        disabled: busy || !isTauri,
        onClick: () => void uploadDir(targetDir),
      });
    }
    if (isSftp) {
      items.push({
        label: "压缩上传到此处",
        icon: <Archive className="size-3.5" />,
        hint: "tar.gz",
        disabled: busy || !isTauri,
        onClick: () => void compressUpload(targetDir),
      });
    }

    // 4) 下载（仅远端条目）
    if (entry && (isSftp || isFtp || isSmb)) {
      const downloadItems: ContextMenuEntry[] = [];
      if (!entry.isDir) {
        downloadItems.push({
          label: "下载到本地",
          icon: <Download className="size-3.5" />,
          disabled: busy,
          onClick: () => void download(entry.name, targetPath),
        });
      }
      if ((isFtp || isSmb) && entry.isDir) {
        downloadItems.push({
          label: "下载目录到本地…",
          icon: <FolderDown className="size-3.5" />,
          hint: "递归",
          disabled: busy || !isTauri,
          onClick: () => void downloadDir(targetPath, entry.name),
        });
      }
      if (isSftp) {
        downloadItems.push({
          label: "压缩下载",
          icon: <Archive className="size-3.5" />,
          hint: "tar.gz",
          disabled: busy,
          onClick: () => void compressDownload(targetPath),
        });
      }
      if (downloadItems.length > 0) {
        items.push("separator", ...downloadItems);
      }
    }

    // 5) 复制名称 / 复制路径 / 查看属性
    items.push("separator");
    if (entry) {
      items.push({
        label: "复制文件名",
        icon: <FileText className="size-3.5" />,
        onClick: () => void copyText(entry.name, "文件名"),
      });
    }
    items.push({
      label: "复制路径",
      icon: <Copy className="size-3.5" />,
      disabled: !effectiveCopyPath,
      reason: !effectiveCopyPath ? "无可用路径" : undefined,
      onClick: () => void copyText(effectiveCopyPath, "路径"),
    });
    if (entry) {
      items.push({
        label: "查看属性",
        icon: <Info className="size-3.5" />,
        onClick: () =>
          setPropsTarget({
            name: entry.name,
            path: targetPath,
            isDir: entry.isDir,
            size: entry.size,
          }),
      });
    }

    // 6) 重命名与删除（保护虚拟根与 Windows 磁盘根）
    if (entry && !isDrive) {
      items.push("separator");
      items.push({
        label: "重命名",
        icon: <Pencil className="size-3.5" />,
        hint: "F2",
        disabled: busy,
        onClick: () => setRenameEntry({ sid, from: targetPath, oldName: entry.name }),
      });
      const ftpDir = isFtp && entry.isDir;
      items.push({
        label: ftpDir ? "删除目录（递归）" : "删除",
        icon: <Trash2 className="size-3.5" />,
        hint: "Del",
        danger: true,
        disabled: busy,
        onClick: () => {
          setDeleteError("");
          setDeleteTarget({
            sid,
            path: targetPath,
            name: entry.name,
            isDir: entry.isDir,
          });
        },
      });
    }

    // 7) 刷新
    items.push("separator");
    items.push({
      label: "刷新",
      icon: <RefreshCw className="size-3.5" />,
      hint: "F5",
      onClick: refresh,
    });
    return items;
  })();

  // ── 系统文件拖入（Tauri 原生 drag-drop）──────────────────────────────
  // dragDropEnabled=true 时 WebView 不派发带 Files 的 DOM drop，必须订阅
  // webview 原生事件（与 GraphicsView 相同）。回调放 ref，只订阅一次。
  const panelRef = useRef<HTMLDivElement | null>(null);
  const filterInputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    const onFileSearch = () => {
      const el = filterInputRef.current;
      if (!el) return;
      el.focus();
      el.select();
    };
    window.addEventListener("jsh:file-search", onFileSearch);
    return () => window.removeEventListener("jsh:file-search", onFileSearch);
  }, []);
  const osDropRef = useRef<(paths: string[], targetDir?: string) => void>(() => {});
  osDropRef.current = (paths, targetDir) => {
    const destDir = targetDir || toolbarDir();
    void (async () => {
      for (const localPath of paths) {
        const info = await api.localPathInfo(localPath).catch(() => null);
        if (!info?.exists) continue;
        if (isLocal) {
          if (info.isDir) {
            showNotice("本地面板暂不支持拖入目录复制（请选择文件）");
            continue;
          }
          await upload({ path: localPath, isDir: false }, destDir);
          continue;
        }
        if (info.isDir && isSftp) {
          await runBusy("目录上传", async () => {
            const msg = await api.uploadCompressed(sid, localPath, destDir);
            refresh();
            onToast("info", msg || `目录上传完成：${localPath.split(/[\\/]/).pop() ?? localPath}`);
          });
          continue;
        }
        await upload({ path: localPath, isDir: info.isDir }, destDir);
      }
    })();
  };
  const updateHoverDropTargetRef = useRef(updateHoverDropTarget);
  updateHoverDropTargetRef.current = updateHoverDropTarget;
  const clearHoverExpandRef = useRef(clearHoverExpand);
  clearHoverExpandRef.current = clearHoverExpand;

  useEffect(() => {
    if (!isTauri) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void (async () => {
      const { getCurrentWebview } = await import("@tauri-apps/api/webview");
      const un = await getCurrentWebview().onDragDropEvent((event) => {
        if (disposed) return;
        const el = panelRef.current;
        if (!el) return;
        const rect = el.getBoundingClientRect();
        if (rect.width <= 0 || rect.height <= 0) return;
        const payload = event.payload;
        const dpr = window.devicePixelRatio || 1;
        // Tauri 2 PhysicalPosition 在不同 DPI/Webview 缩放下：优先按 dpr 折算 CSS 坐标，
        // 若未命中且原始坐标恰好落在面板内则回退原始坐标，避免高分屏缩放导致拖入失效。
        let pos: { x: number; y: number } | null = null;
        if ("position" in payload && payload.position) {
          const scaled = { x: payload.position.x / dpr, y: payload.position.y / dpr };
          const rawPos = { x: payload.position.x, y: payload.position.y };
          const inRect = (p: { x: number; y: number }) =>
            p.x >= rect.left && p.x <= rect.right && p.y >= rect.top && p.y <= rect.bottom;
          pos = inRect(scaled) ? scaled : inRect(rawPos) ? rawPos : scaled;
        }
        const inside =
          pos != null &&
          pos.x >= rect.left &&
          pos.x <= rect.right &&
          pos.y >= rect.top &&
          pos.y <= rect.bottom;
        if (payload.type === "enter" || payload.type === "over") {
          setDropActive(inside);
          if (inside && pos) {
            updateHoverDropTargetRef.current(pos.x, pos.y);
          } else {
            clearHoverExpandRef.current();
          }
        } else if (payload.type === "leave") {
          setDropActive(false);
          clearHoverExpandRef.current();
        } else if (payload.type === "drop") {
          const hoveredDir = dropHoverDirRef.current ?? undefined;
          setDropActive(false);
          clearHoverExpandRef.current();
          if (inside) osDropRef.current(payload.paths ?? [], hoveredDir);
        }
      });
      if (disposed) {
        un();
        return;
      }
      unlisten = un;
    })();
    return () => {
      disposed = true;
      unlisten?.();
      clearHoverExpandRef.current();
    };
  }, []);

  const handlePanelKeyDown = (ev: React.KeyboardEvent<HTMLDivElement>) => {
    if ((ev.ctrlKey || ev.metaKey) && !ev.shiftKey && !ev.altKey && ev.key.toLowerCase() === "f") {
      ev.preventDefault();
      ev.stopPropagation();
      filterInputRef.current?.focus();
      filterInputRef.current?.select();
      return;
    }
    const tag = (ev.target as HTMLElement | null)?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA") return;
    if (ev.key === "F5") {
      ev.preventDefault();
      refresh();
      return;
    }
    const activeItem =
      fileView === "flat"
        ? (() => {
            if (!selectedFlatName) return null;
            const found = displayed.find((e) => e.name === selectedFlatName);
            if (!found) return null;
            const p =
              (found as FileItem & { path?: string }).path ||
              currentPath(found.name);
            return {
              name: found.name,
              path: p,
              isDir: found.isDir,
              size: found.size,
              isRoot: false,
            };
          })()
        : selectedTreeItem;
    if (!activeItem || activeItem.isRoot || isWindowsDriveRoot(activeItem.path)) {
      return;
    }
    if (ev.key === "F2" && !busy) {
      ev.preventDefault();
      setRenameEntry({ sid, from: activeItem.path, oldName: activeItem.name });
    } else if (ev.key === "Delete" && !busy) {
      ev.preventDefault();
      setDeleteError("");
      setDeleteTarget({
        sid,
        path: activeItem.path,
        name: activeItem.name,
        isDir: activeItem.isDir,
      });
    }
  };

  return (
    <div
      ref={panelRef}
      data-file-panel="true"
      tabIndex={-1}
      title="拖出下载 · 拖入上传"
      style={centered ? undefined : { width }}
      className={`${
        centered
          ? "flex min-h-0 flex-1 flex-col overflow-hidden bg-panel/20"
          : "flex shrink-0 flex-col overflow-hidden border-r border-line/70 bg-panel/20"
      } outline-none transition-shadow ${
        dropActive ? "ring-2 ring-inset ring-accent bg-accent/5" : ""
      }`}
      onKeyDown={handlePanelKeyDown}
      onDragOver={onPanelDragOver}
      onDragLeave={onPanelDragLeave}
      onDrop={onPanelDrop}
      onContextMenu={(ev) => {
        if ((ev.target as HTMLElement).closest("[data-file-row], [data-file-tree]")) return;
        ev.preventDefault();
        setCtx({
          sid,
          x: ev.clientX,
          y: ev.clientY,
          targetPath: path,
          targetIsDir: true,
          parentDir: path,
        });
      }}
    >
      <div className="flex h-[var(--dens-toolbar-h)] shrink-0 items-center gap-1.5 border-b border-line/70 bg-panel/45 px-2.5">
        <span className="grid size-6 shrink-0 place-items-center rounded-md bg-accentdim text-accent">
          <BrandIcon name="folder" className="size-3.5" />
        </span>
        <span className="shrink-0 text-xs font-semibold text-txt1">文件</span>
        <span
          className={`shrink-0 rounded-md px-1.5 py-0.5 font-mono text-2xs font-medium ${
            isFtp
              ? "bg-ok/12 text-ok"
              : isSmb
                ? "bg-warn/12 text-warn"
                : isSftp
                  ? "bg-accentdim text-accent"
                  : "bg-raised text-txt3"
          }`}
        >
          {isLocal ? "本地" : isFtp ? "FTP" : isSmb ? "SMB" : "SFTP"}
        </span>
        <div className="flex-1" />
        {/* SFTP：SUDO 状态胶囊 */}
        {isSftp && (
          <button
            type="button"
            className={`shrink-0 rounded-md bg-raised px-1.5 py-0.5 font-mono text-2xs font-semibold transition hover:bg-line/70 ${pill.cls}`}
            title={pill.title}
            onClick={() => void api.probeSudo(sid).catch(() => undefined)}
          >
            {pill.text}
          </button>
        )}
        {/* 平铺 / 目录树分段切换 */}
        <div
          className="inline-flex shrink-0 items-center rounded-lg border border-line/60 bg-input/70 p-0.5"
          role="group"
          aria-label="文件视图切换"
        >
          <button
            type="button"
            className={`grid size-5.5 place-items-center rounded-md transition ${
              fileView === "flat"
                ? "bg-accentdim text-accent shadow-xs"
                : "text-txt3 hover:text-txt1"
            }`}
            title="平铺列表视图"
            onClick={() => onFileViewChange("flat")}
          >
            <LayoutList className="size-3" />
          </button>
          <button
            type="button"
            className={`grid size-5.5 place-items-center rounded-md transition ${
              fileView === "tree"
                ? "bg-accentdim text-accent shadow-xs"
                : "text-txt3 hover:text-txt1"
            }`}
            title="目录树视图"
            onClick={() => onFileViewChange("tree")}
          >
            <ListTree className="size-3" />
          </button>
        </div>
      </div>
      {/* 快捷操作条（独立一行，确保窄侧栏 272px 下绝不溢出） */}
      <div className="flex h-7 shrink-0 items-center gap-0.5 border-b border-line/40 bg-panel/30 px-2">
        <button
          type="button"
          className="grid size-6 shrink-0 place-items-center rounded-md text-txt2 transition hover:bg-raised hover:text-txt1 disabled:opacity-40"
          title={`新建目录（目标：${displayPath(toolbarDir())}）`}
          disabled={busy || (isLocal && toolbarDir() === DRIVES_PATH)}
          onClick={() => {
            setMkdirName("");
            setMkdirDir(toolbarDir());
            setMkdirSid(sid);
            setMkdirOpen(true);
          }}
        >
          <FolderPlus className="size-3.5" />
        </button>
        <button
          type="button"
          className="grid size-6 shrink-0 place-items-center rounded-md text-txt2 transition hover:bg-raised hover:text-txt1 disabled:opacity-40"
          title={`新建文件（目标：${displayPath(toolbarDir())}）`}
          disabled={busy || (isLocal && toolbarDir() === DRIVES_PATH)}
          onClick={() => {
            setNewFileName("");
            setNewFileDir(toolbarDir());
            setNewFileSid(sid);
            setNewFileError("");
            setNewFileOpen(true);
          }}
        >
          <FilePlus className="size-3.5" />
        </button>
        <button
          type="button"
          className="grid size-6 shrink-0 place-items-center rounded-md text-txt2 transition hover:bg-raised hover:text-txt1 disabled:opacity-40"
          title={
            isLocal
              ? `复制文件到此处（目标：${displayPath(toolbarDir())}）`
              : isFtp
                ? `上传文件到此处（目标：${displayPath(toolbarDir())}；同名自动续传）`
                : `上传文件到此处（目标：${displayPath(toolbarDir())}）`
          }
          disabled={busy || (isLocal && toolbarDir() === DRIVES_PATH)}
          onClick={() => void upload(undefined, toolbarDir())}
        >
          {busy ? (
            <Loader2 className="size-3.5 animate-spin text-accent" />
          ) : (
            <Upload className="size-3.5" />
          )}
        </button>
        {(isFtp || isSmb) && (
          <button
            type="button"
            className="grid size-6 shrink-0 place-items-center rounded-md text-txt2 transition hover:bg-raised hover:text-txt1 disabled:opacity-40"
            title={`上传目录到此处（递归，目标：${displayPath(toolbarDir())}）`}
            disabled={busy || !isTauri}
            onClick={() => void uploadDir(toolbarDir())}
          >
            <FolderUp className="size-3.5" />
          </button>
        )}
        {isSftp && (
          <button
            type="button"
            className="grid size-6 shrink-0 place-items-center rounded-md text-txt2 transition hover:bg-raised hover:text-txt1 disabled:opacity-40"
            title={`压缩上传：选本地目录 → tar.gz 打包上传 → 解压到 ${displayPath(toolbarDir())}`}
            disabled={busy || !isTauri}
            onClick={() => void compressUpload(toolbarDir())}
          >
            <Archive className="size-3.5" />
          </button>
        )}
        {isSftp && (
          <button
            type="button"
            className="grid size-6 shrink-0 place-items-center rounded-md text-txt2 transition hover:bg-raised hover:text-accent"
            title="启用 sudo（文件操作以 root 权限执行）"
            onClick={() => {
              void api.probeSudo(sid).catch(() => undefined);
              setSudoOpen(true);
            }}
          >
            <ShieldCheck className="size-3.5" />
          </button>
        )}
        {isSmb && (
          <button
            type="button"
            className="grid size-6 shrink-0 place-items-center rounded-md text-txt2 transition hover:bg-raised hover:text-accent disabled:opacity-40"
            title="RDP 受限管理员开关：查询目标注册表状态；未启用时可一键写入启用（直接修改服务端）"
            disabled={busy}
            onClick={() =>
              void runBusy("查询受限管理员", async () => {
                try {
                  const st = await api.smbRestrictedAdminStatus(sid);
                  if (st.status === "Enabled") {
                    onToast("info", `受限管理员已启用：RDP NT hash 可直接登录`);
                  } else {
                    showNotice(`受限管理员：${st.label}，可一键写入启用`);
                    setRamConfirm(true);
                  }
                } catch (e) {
                  throw e;
                }
              })
            }
          >
            <ShieldCheck className="size-3.5" />
          </button>
        )}
        <div className="flex-1" />
        <button
          type="button"
          className="grid size-6 shrink-0 place-items-center rounded-md text-txt2 transition hover:bg-raised hover:text-txt1"
          title="刷新目录 (F5)"
          onClick={refresh}
        >
          <RefreshCw className="size-3.5" />
        </button>
      </div>
      {/* 路径面包屑 + 导航按钮 */}
      <div className="flex items-center gap-1 border-b border-line/40 bg-panel/25 px-2.5 py-1.5">
        {isLocal && (
          <>
            <button
              type="button"
              className={`grid size-7 shrink-0 place-items-center rounded-lg border border-line/50 bg-input/70 transition hover:bg-raised hover:text-txt1 ${
                path === DRIVES_PATH ? "border-accent/40 text-accent" : "text-txt2"
              }`}
              title="此电脑（列出所有磁盘）"
              onClick={() => onPathChange(DRIVES_PATH)}
            >
              <HardDrive className="size-3.5" />
            </button>
            <button
              type="button"
              className="grid size-7 shrink-0 place-items-center rounded-lg border border-line/50 bg-input/70 text-txt2 transition hover:bg-raised hover:text-txt1"
              title="主目录"
              onClick={() => onPathChange("")}
            >
              <Home className="size-3.5" />
            </button>
          </>
        )}
        <button
          type="button"
          className="grid size-7 shrink-0 place-items-center rounded-lg border border-line/50 bg-input/70 text-txt2 transition hover:bg-raised hover:text-txt1 disabled:opacity-40"
          title={fileView === "tree" ? "目录树模式下请点击节点展开/折叠" : "上级目录"}
          disabled={
            fileView === "tree" ||
            (isLocal
              ? path === DRIVES_PATH
              : isSmb
                ? path === ""
                : !isFtp && path === "/")
          }
          onClick={goUp}
        >
          <ArrowUp className="size-3.5" />
        </button>
        {(() => {
          const rawShown =
            fileView === "tree"
              ? treeTargetDir || (isLocal ? DRIVES_PATH : "/")
              : isLocal
                ? path
                : isFtp || isSmb
                  ? path || "/"
                  : cwd !== "~"
                    ? cwd
                    : path;
          const shownLabel = displayPath(rawShown);
          // 平铺视图下提供可点击路径面包屑，点击任意祖先目录直接跳转。
          const crumbs: { label: string; target: string }[] = [];
          if (fileView === "flat" && rawShown && rawShown !== DRIVES_PATH) {
            if (isLocal) {
              const norm = rawShown.replace(/\//g, "\\").replace(/\\+$/, "");
              const parts = norm.split("\\").filter(Boolean);
              parts.forEach((seg, idx) => {
                const target =
                  idx === 0 && /^[A-Za-z]:$/.test(seg)
                    ? `${seg}\\`
                    : parts.slice(0, idx + 1).join("\\");
                crumbs.push({ label: seg, target });
              });
            } else {
              crumbs.push({ label: "/", target: isSmb ? "" : "/" });
              const parts = rawShown.split("/").filter(Boolean);
              parts.forEach((seg, idx) => {
                const target = isSmb
                  ? parts.slice(0, idx + 1).join("/")
                  : `/${parts.slice(0, idx + 1).join("/")}`;
                crumbs.push({ label: seg, target });
              });
            }
          }
          const startEditPath = () => {
            setPathDraft(rawShown === DRIVES_PATH ? "" : rawShown || (isSmb ? "" : "/"));
            setPathEditing(true);
          };
          const commitEditPath = () => {
            setPathEditing(false);
            const plan = planPathJump(pathDraft, { view: fileView, isLocal, isSmb });
            if (!plan) return;
            if (plan.switchToFlat) {
              onFileViewChange("flat");
              onPathChange(plan.target);
              return;
            }
            if (!plan.target) {
              if (isLocal) {
                onPathChange("");
                return;
              }
              if (isSmb) {
                enterDir("");
                return;
              }
              return;
            }
            enterDir(plan.target);
          };
          return pathEditing ? (
            <div className="flex h-7 min-w-0 flex-1 items-center gap-1 rounded-lg border border-accent/60 bg-input px-2 font-mono text-2xs">
              <input
                autoFocus
                type="text"
                value={pathDraft}
                placeholder={
                  fileView === "tree"
                    ? isLocal
                      ? "输入本地路径后回车跳转（切换到平铺视图）…"
                      : "输入远端路径后回车跳转（切换到平铺视图）…"
                    : isLocal
                      ? "输入本地路径后回车…"
                      : "输入远端路径后回车…"
                }
                onChange={(ev) => setPathDraft(ev.target.value)}
                onBlur={() => setPathEditing(false)}
                onKeyDown={(ev) => {
                  if (ev.key === "Enter" && !isImeComposing(ev)) {
                    ev.preventDefault();
                    commitEditPath();
                  } else if (ev.key === "Escape") {
                    ev.preventDefault();
                    setPathEditing(false);
                  }
                }}
                className="min-w-0 flex-1 bg-transparent text-txt1 placeholder:text-txt3/70 focus:outline-none"
              />
            </div>
          ) : (
            <div
              className="group/path flex h-7 min-w-0 flex-1 items-center gap-0.5 overflow-hidden rounded-lg border border-line/60 bg-input/75 px-2 font-mono text-2xs text-txt2"
              title={`${shownLabel}（双击可手动输入路径跳转）`}
              onDoubleClick={startEditPath}
            >
              <div className="flex min-w-0 flex-1 items-center gap-0.5 overflow-x-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden">
                {crumbs.length > 0 ? (
                  crumbs.map((c, idx) => (
                    <span key={`${c.target}-${idx}`} className="inline-flex shrink-0 items-center">
                      {idx > 0 && c.label !== "/" && (
                        <span className="px-0.5 text-txt3/60">
                          {isLocal ? "\\" : "/"}
                        </span>
                      )}
                      <button
                        type="button"
                        className={`rounded px-1 py-0.5 transition hover:bg-raised hover:text-accent ${
                          idx === crumbs.length - 1 ? "font-medium text-txt1" : "text-txt2"
                        }`}
                        onClick={() => enterDir(c.target)}
                      >
                        {c.label}
                      </button>
                    </span>
                  ))
                ) : (
                  <span className="truncate">{shownLabel}</span>
                )}
              </div>
              <button
                type="button"
                className="grid size-5 shrink-0 place-items-center rounded text-txt3 opacity-0 transition hover:bg-raised hover:text-accent group-hover/path:opacity-100"
                title="手动输入路径跳转"
                onClick={startEditPath}
              >
                <Pencil className="size-3" />
              </button>
              <button
                type="button"
                className="grid size-5 shrink-0 place-items-center rounded text-txt3 opacity-0 transition hover:bg-raised hover:text-accent group-hover/path:opacity-100"
                title="复制当前路径"
                onClick={() => {
                  const text = rawShown === DRIVES_PATH ? "" : rawShown || "/";
                  if (!text) return;
                  void copyText(text, "路径");
                }}
              >
                <Copy className="size-3" />
              </button>
            </div>
          );
        })()}
      </div>
      {/* 过滤搜索 + 排序 + 目录树全部折叠 */}
      <div className="flex items-center gap-1 border-b border-line/35 px-2.5 py-1">
        <div className="flex h-6.5 min-w-0 flex-1 items-center gap-1.5 rounded-lg border border-line/50 bg-input/60 px-2 transition focus-within:border-accent/60 focus-within:bg-input">
          <Search className="size-3 shrink-0 text-txt3" />
          <input
            ref={filterInputRef}
            type="text"
            value={filterQuery}
            onChange={(ev) => setFilterQuery(ev.target.value)}
            onKeyDown={(ev) => {
              if (ev.key === "Escape") {
                ev.preventDefault();
                if (filterQuery) {
                  setFilterQuery("");
                } else {
                  panelRef.current?.focus();
                }
              }
            }}
            placeholder={fileView === "tree" ? "查找文件 (Ctrl+F)…" : "查找当前目录 (Ctrl+F)…"}
            className="min-w-0 flex-1 bg-transparent text-2xs text-txt1 placeholder:text-txt3/75 focus:outline-none"
          />
          {filterQuery.trim() && fileView === "flat" && (
            <span className="shrink-0 rounded bg-raised/90 px-1 py-px font-mono text-[10px] text-txt3">
              {displayed.length} 项
            </span>
          )}
          {filterQuery && (
            <button
              type="button"
              className="grid size-4 shrink-0 place-items-center rounded text-txt3 hover:text-txt1"
              title="清除查找 (Esc)"
              onClick={() => {
                setFilterQuery("");
                filterInputRef.current?.focus();
              }}
            >
              <X className="size-3" />
            </button>
          )}
        </div>
        <button
          type="button"
          className="inline-flex h-6.5 shrink-0 items-center gap-1 rounded-lg border border-line/50 bg-input/60 px-1.5 text-2xs text-txt2 transition hover:bg-raised hover:text-txt1"
          title={`当前排序：${sortKey === "name" ? "按名称" : "按大小"}（${sortDir === "asc" ? "升序" : "降序"}），点击切换`}
          onClick={() => {
            if (sortKey === "name" && sortDir === "asc") {
              setSortDir("desc");
            } else if (sortKey === "name" && sortDir === "desc") {
              setSortKey("size");
              setSortDir("desc");
            } else if (sortKey === "size" && sortDir === "desc") {
              setSortDir("asc");
            } else {
              setSortKey("name");
              setSortDir("asc");
            }
          }}
        >
          {sortKey === "name" ? (
            <ArrowDownAZ className="size-3 text-accent" />
          ) : (
            <ArrowUpDown className="size-3 text-accent" />
          )}
          <span>{sortKey === "name" ? "名" : "大"}</span>
        </button>
        <button
          type="button"
          className={`grid size-6.5 shrink-0 place-items-center rounded-lg border border-line/50 bg-input/60 transition hover:bg-raised hover:text-txt1 ${
            showHidden ? "text-txt2" : "border-accent/40 text-accent"
          }`}
          title={showHidden ? "当前显示隐藏文件（.开头），点击隐藏" : "已隐藏 . 开头文件，点击显示"}
          onClick={() => setShowHidden((v) => !v)}
        >
          {showHidden ? <Eye className="size-3.5" /> : <EyeOff className="size-3.5" />}
        </button>
        {fileView === "tree" && (
          <button
            type="button"
            className="grid size-6.5 shrink-0 place-items-center rounded-lg border border-line/50 bg-input/60 text-txt2 transition hover:bg-raised hover:text-txt1"
            title="折叠全部子目录"
            onClick={() => setTreeCollapseToken((n) => n + 1)}
          >
            <ChevronsDownUp className="size-3.5" />
          </button>
        )}
      </div>
      {fileView === "flat" ? (
      <div className="min-h-0 flex-1 overflow-y-auto py-1">
        {displayed.length === 0 ? (
          <div className="flex h-36 flex-col items-center justify-center gap-1.5 px-4 text-center text-2xs text-txt3">
            <FolderOpen className="size-6 text-txt3/40" />
            <span>
              {filterQuery.trim()
                ? `未找到包含 “${filterQuery.trim()}” 的文件`
                : isLocal
                  ? "目录为空或不可读"
                  : isSmb
                    ? "目录为空"
                    : status || "目录为空"}
            </span>
            {filterQuery.trim() && (
              <button
                type="button"
                className="mt-1 rounded-md border border-line/70 bg-raised/70 px-2 py-0.5 text-2xs text-txt2 transition hover:border-accent/50 hover:text-accent"
                onClick={() => {
                  setFilterQuery("");
                  filterInputRef.current?.focus();
                }}
              >
                清除查找
              </button>
            )}
          </div>
        ) : (
          displayed.map((e) => {
            const isSelected = selectedFlatName === e.name;
            const entryTargetPath =
              (e as FileItem & { path?: string }).path || currentPath(e.name);
            const openRowMenu = (ev: React.MouseEvent) => {
              ev.preventDefault();
              ev.stopPropagation();
              setSelectedFlatName(e.name);
              setCtx({
                sid,
                x: ev.clientX,
                y: ev.clientY,
                entry: e,
                targetPath: entryTargetPath,
                targetIsDir: e.isDir,
                parentDir: path,
              });
            };
            return (
              <div
                key={e.name}
                data-file-row="1"
                data-drop-dir={e.isDir ? entryTargetPath : undefined}
                data-drop-key={e.isDir ? entryTargetPath : undefined}
                draggable
                className={`group mx-1 flex h-[var(--dens-file-row)] items-center gap-2 rounded-md px-2 transition-colors select-none ${
                  e.isDir && dropHoverDir === entryTargetPath
                    ? "bg-accentdim/85 text-accent ring-1 ring-inset ring-accent"
                    : isSelected
                      ? "bg-accentdim/75 text-accent ring-1 ring-inset ring-accent/25"
                      : "hover:bg-raised/65"
                } ${dragName === e.name ? "opacity-40" : ""}`}
                title={`${fileTypeLabel(e.name, e.isDir)} · ${e.isDir ? "单击进入目录" : "双击在内置编辑器打开"}${isLocal ? "" : " · 拖出下载"}`}
                onClick={() => {
                  setSelectedFlatName(e.name);
                  if (!e.isDir) return;
                  if (isLocal) {
                    const child = (e as FileItem & { path?: string }).path || e.name;
                    onPathChange(child);
                  } else if (isFtp) {
                    const next =
                      path === "/" || path === "" ? `/${e.name}` : `${path}/${e.name}`;
                    void loadFtp(next);
                  } else if (isSmb) {
                    const next = joinPath(path, e.name);
                    onPathChange(next);
                    void loadSmb(next);
                  } else {
                    const next =
                      path === "/" ? `/${e.name}` : `${path}/${e.name}`;
                    onPathChange(next);
                    void api.listDir(sid, next);
                  }
                }}
                onDragStart={(ev) => {
                  setDragName(e.name);
                  ev.dataTransfer.effectAllowed = "copy";
                  if (isLocal) {
                    const localPath = entryTargetPath;
                    const payload: LocalDragPayload = {
                      sid,
                      name: e.name,
                      path: localPath,
                      isDir: e.isDir,
                    };
                    ev.dataTransfer.setData(LOCAL_DRAG_MIME, JSON.stringify(payload));
                  } else {
                    const payload: RemoteDragPayload = {
                      sid,
                      name: e.name,
                      path: currentPath(e.name),
                      mode: isSmb ? "smb" : isFtp ? "ftp" : "sftp",
                      isDir: e.isDir,
                    };
                    ev.dataTransfer.setData(REMOTE_DRAG_MIME, JSON.stringify(payload));
                  }
                }}
                onDragEnd={(ev) => {
                  setDragName(null);
                  if (isLocal) return;
                  const outside =
                    ev.clientX <= 0 ||
                    ev.clientY <= 0 ||
                    ev.clientX >= window.innerWidth ||
                    ev.clientY >= window.innerHeight;
                  if (outside && ev.dataTransfer.dropEffect === "none") {
                    onRemoteDownload({
                      sid,
                      name: e.name,
                      path: currentPath(e.name),
                      mode: isSmb ? "smb" : isFtp ? "ftp" : "sftp",
                      isDir: e.isDir,
                    });
                  }
                }}
                onDoubleClick={() => openEntry(e)}
                onContextMenu={openRowMenu}
              >
                <div className="flex min-w-0 flex-1 items-center gap-2 text-left">
                  <FileTypeIcon name={e.name} isDir={e.isDir} />
                  <span
                    className={`truncate text-xs ${
                      isSelected
                        ? "font-medium text-accent"
                        : e.isDir
                          ? "font-medium text-txt1"
                          : "text-txt2"
                    }`}
                  >
                    {e.name}
                  </span>
                </div>
                {!e.isDir && e.size > 0 && (
                  <span className="shrink-0 font-mono text-2xs tabular-nums text-txt3 group-hover:hidden">
                    {fmtFileSize(e.size)}
                  </span>
                )}
                {(() => {
                  const t = activeTaskFor(e.name);
                  if (!t) return null;
                  const pct = transferPercent(t.done, t.total);
                  return (
                    <span
                      className="flex shrink-0 items-center gap-1 font-mono text-2xs text-accent"
                      title={summarizeTransfer(t)}
                    >
                      <span className="h-1 w-10 overflow-hidden rounded-full bg-line/60">
                        <span
                          className="block h-full rounded-full bg-accent"
                          style={{ width: `${pct}%` }}
                        />
                      </span>
                      {pct}%
                    </span>
                  );
                })()}
                <div className="hidden shrink-0 items-center gap-0.5 group-hover:flex">
                  {!isLocal && !e.isDir && (
                    <button
                      type="button"
                      className="grid size-5 place-items-center rounded text-txt3 transition-colors hover:bg-panel/80 hover:text-accent disabled:opacity-40"
                      title={
                        isFtp
                          ? "下载到本地（流式写入；同名文件可断点续传）"
                          : isSmb
                            ? "下载到本地（分块流式写入，无大小上限）"
                            : "下载到本地"
                      }
                      disabled={busy}
                      onClick={(ev) => {
                        ev.stopPropagation();
                        void download(e.name);
                      }}
                    >
                      {busy ? (
                        <Loader2 className="size-3 animate-spin" />
                      ) : (
                        <Download className="size-3" />
                      )}
                    </button>
                  )}
                  <button
                    type="button"
                    className="grid size-5 place-items-center rounded text-txt3 transition-colors hover:bg-panel/80 hover:text-txt1"
                    title="更多操作（右键菜单）"
                    onClick={openRowMenu}
                  >
                    <MoreHorizontal className="size-3" />
                  </button>
                </div>
              </div>
            );
          })
        )}
      </div>
      ) : (
        <FileTree
          sid={sid}
          mode={mode}
          rootPath={isLocal ? DRIVES_PATH : isFtp ? "" : "/"}
          refreshToken={treeRefreshToken}
          collapseToken={treeCollapseToken}
          filterQuery={filterQuery}
          showHidden={showHidden}
          sortKey={sortKey}
          sortDir={sortDir}
          dropHoverDir={dropHoverDir}
          onDragOutWindow={
            isLocal
              ? undefined
              : (node) =>
                  onRemoteDownload({
                    sid,
                    name: node.name,
                    path: node.fullPath,
                    mode: isSmb ? "smb" : isFtp ? "ftp" : "sftp",
                    isDir: node.isDir,
                  })
          }
          onOpen={(node) => openEntry(node, node.fullPath)}
          onDownload={(node) => void download(node.name, node.fullPath)}
          onContextMenu={(ev, node, parentPath) => {
            ev.preventDefault();
            const targetPath = node ? node.fullPath || parentPath : parentPath;
            const targetIsDir = node?.isDir ?? true;
            const parentDir = node?.parentPath ?? parentPath;
            if (!node) setTreeTargetDir(parentPath);
            setCtx({
              sid,
              x: ev.clientX,
              y: ev.clientY,
              entry: node
                ? { name: node.name, isDir: node.isDir, size: node.size }
                : undefined,
              targetPath,
              targetIsDir,
              parentDir,
            });
          }}
          onSelectionChange={(node, targetDir) => {
            setTreeTargetDir(targetDir);
            setSelectedTreeItem({
              name: node.name,
              path: node.fullPath,
              isDir: node.isDir,
              size: node.size,
              isRoot: node.depth === 0,
            });
          }}
          onDragPayload={(node) => {
            if (isLocal) {
              const payload: LocalDragPayload = {
                sid,
                name: node.name,
                path: node.nativePath || node.fullPath,
                isDir: node.isDir,
              };
              return { mime: LOCAL_DRAG_MIME, data: JSON.stringify(payload) };
            }
            const payload: RemoteDragPayload = {
              sid,
              name: node.name,
              path: node.fullPath,
              mode: isSmb ? "smb" : isFtp ? "ftp" : "sftp",
              isDir: node.isDir,
            };
            return { mime: REMOTE_DRAG_MIME, data: JSON.stringify(payload) };
          }}
          onNodeCount={setTreeNodeCount}
          onNotice={showNotice}
        />
      )}
      <div
        className={`flex h-7 shrink-0 items-center justify-between gap-2 border-t border-line/60 bg-panel/30 px-3 font-mono text-2xs ${notice ? "text-danger" : isSftp && sftpKind === 1 ? "text-ok" : "text-txt3"}`}
        title={isSftp && status ? status : undefined}
      >
        <span className="min-w-0 flex-1 truncate">
          {notice || (isSftp && sftpKind === 1
            ? "SUDO ✓ · 文件操作以 root 权限执行"
            : fileView === "tree"
              ? `目录树 · ${treeNodeCount} 项`
              : filterQuery.trim()
                ? `匹配 ${displayed.length} / ${rawDisplayed.length} 项`
                : rawDisplayed.length > 0
                  ? `${rawDisplayed.length} 项`
                  : "")}
        </span>
        {!notice && (
          <span className="shrink-0 text-txt3/70">
            {isLocal ? "拖入复制" : "拖入上传 · 拖出下载"}
          </span>
        )}
      </div>
      {ctx && ctx.sid === sid && (
        <ContextMenu
          x={ctx.x}
          y={ctx.y}
          header={menuHeader}
          onClose={() => setCtx(null)}
          items={menuItems}
        />
      )}
      {propsTarget && (
        <div
          className="fixed inset-0 z-[70] grid place-items-center jsh-overlay"
          onMouseDown={() => setPropsTarget(null)}
        >
          <div
            className="animate-jsh-pop w-96 max-w-[92vw] rounded-2xl border border-linehi/70 bg-panel/95 p-4 shadow-2xl backdrop-blur"
            onMouseDown={(ev) => ev.stopPropagation()}
          >
            <div className="flex items-center gap-2.5 pb-3 border-b border-line/60">
              <span className="grid size-8 shrink-0 place-items-center rounded-xl bg-raised">
                <FileTypeIcon
                  name={propsTarget.name}
                  isDir={propsTarget.isDir}
                  className="size-4"
                />
              </span>
              <div className="min-w-0 flex-1">
                <div className="truncate text-sm font-semibold text-txt1" title={propsTarget.name}>
                  {propsTarget.name}
                </div>
                <div className="text-2xs text-txt3">
                  {propsTarget.isDir ? "文件夹" : fileTypeLabel(propsTarget.name, false)}
                </div>
              </div>
              <button
                type="button"
                className="grid size-7 place-items-center rounded-lg text-txt3 transition hover:bg-raised hover:text-txt1"
                onClick={() => setPropsTarget(null)}
              >
                <X className="size-3.5" />
              </button>
            </div>
            <div className="space-y-2.5 py-3 text-xs">
              <div className="flex items-start justify-between gap-3">
                <span className="shrink-0 text-txt3">文件名</span>
                <span className="min-w-0 break-all text-right font-mono text-txt1">
                  {propsTarget.name}
                </span>
              </div>
              <div className="flex items-start justify-between gap-3">
                <span className="shrink-0 text-txt3">完整路径</span>
                <span className="min-w-0 break-all text-right font-mono text-txt2">
                  {displayPath(propsTarget.path)}
                </span>
              </div>
              {!propsTarget.isDir && (
                <div className="flex items-center justify-between gap-3">
                  <span className="shrink-0 text-txt3">大小</span>
                  <span className="font-mono tabular-nums text-txt1">
                    {fmtFileSize(propsTarget.size)} ({propsTarget.size.toLocaleString()} 字节)
                  </span>
                </div>
              )}
              <div className="flex items-center justify-between gap-3">
                <span className="shrink-0 text-txt3">协议</span>
                <span className="rounded bg-raised px-1.5 py-0.5 font-mono text-2xs text-txt2">
                  {isLocal ? "本地文件系统" : isFtp ? "FTP" : isSmb ? "SMB" : "SFTP"}
                </span>
              </div>
            </div>
            <div className="flex items-center justify-end gap-2 pt-2 border-t border-line/60">
              <button
                type="button"
                className="inline-flex h-7 items-center gap-1 rounded-md border border-line bg-raised px-2.5 text-xs text-txt1 transition hover:border-linehi"
                onClick={() => void copyText(propsTarget.name, "文件名")}
              >
                <FileText className="size-3" />
                复制文件名
              </button>
              <button
                type="button"
                className="inline-flex h-7 items-center gap-1 rounded-md border border-line bg-raised px-2.5 text-xs text-txt1 transition hover:border-linehi"
                onClick={() => void copyText(propsTarget.path, "路径")}
              >
                <Copy className="size-3" />
                复制路径
              </button>
              <button
                type="button"
                className="h-7 rounded-md bg-accent px-3 text-xs font-semibold text-onaccent"
                onClick={() => setPropsTarget(null)}
              >
                关闭
              </button>
            </div>
          </div>
        </div>
      )}
      {ramConfirm && (
        <div className="fixed inset-0 z-[70] grid place-items-center jsh-overlay">
          <div className="animate-jsh-pop w-96 rounded-2xl border border-linehi/60 bg-panel/95 p-4 shadow-2xl backdrop-blur">
            <div className="pb-2 text-sm font-semibold">启用 RDP 受限管理员（直接修改服务端）</div>
            <div className="pb-3 text-xs leading-relaxed text-txt2">
              将经 SMB <span className="font-mono">{'\PIPE\winreg'}</span> 直接写目标注册表
              <span className="font-mono">HKLM\SYSTEM\CurrentControlSet\Control\Lsa</span>
              的 <span className="font-mono">DisableRestrictedAdmin=0</span>
              （MS-RRP BaseRegSetValue，写入后回读验证；需要目标 Remote Registry
              服务运行且当前身份为本地管理员）。修改动作记入本机
              <span className="font-mono">commands.log</span>（SERVER-CHANGE）。
              启用后 RDP NT hash（pass-the-hash）登录即可使用；Win7/2008 R2
              需已安装 KB2984972。
            </div>
            <div className="flex justify-end gap-2">
              <button
                className="h-7 rounded-md border border-line bg-raised px-3 text-xs"
                onClick={() => setRamConfirm(false)}
              >
                取消
              </button>
              <button
                className="h-7 rounded-md bg-accent px-3 text-xs font-semibold text-onaccent disabled:opacity-40"
                disabled={busy}
                onClick={() =>
                  void runBusy("启用受限管理员", async () => {
                    try {
                      const r = await api.smbEnableRestrictedAdmin(sid);
                      setRamConfirm(false);
                      onToast(
                        "info",
                        r.changed
                          ? `受限管理员已启用（${r.beforeLabel} → 已启用，回读验证通过）`
                          : "受限管理员已处于启用状态（零改动）",
                      );
                    } catch (e) {
                      // runBusy 已统一 toast，只 rethrow 避免双重提示。
                      throw e;
                    }
                  })
                }
              >
                写入并启用
              </button>
            </div>
          </div>
        </div>
      )}
      {mkdirOpen && isFilePanelTargetCurrent(mkdirSid, sid) && (
        <div className="fixed inset-0 z-[70] grid place-items-center jsh-overlay">
          <div className="animate-jsh-pop w-80 rounded-2xl border border-linehi/60 bg-panel/95 p-4 shadow-2xl backdrop-blur">
            <div className="pb-1 text-sm font-semibold">新建目录</div>
            <div className="truncate pb-2 font-mono text-2xs text-txt3" title={displayPath(mkdirDir)}>
              目标：{displayPath(mkdirDir)}
            </div>
            <input
              autoFocus
              className={`${inputCls} h-8`}
              placeholder="目录名"
              value={mkdirName}
              onChange={(e) => setMkdirName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !isImeComposing(e)) submitMkdir();
                if (e.key === "Escape") setMkdirOpen(false);
              }}
            />
            <div className="flex justify-end gap-2 pt-3">
              <button className="h-7 rounded-md border border-line bg-raised px-3 text-xs" onClick={() => setMkdirOpen(false)}>取消</button>
              <button
                className="h-7 rounded-md bg-accent px-3 text-xs font-semibold text-onaccent disabled:opacity-40"
                disabled={busy || !mkdirName.trim()}
                onClick={submitMkdir}
              >创建</button>
            </div>
          </div>
        </div>
      )}
      {newFileOpen && isFilePanelTargetCurrent(newFileSid, sid) && (
        <div className="fixed inset-0 z-[70] grid place-items-center jsh-overlay">
          <div className="animate-jsh-pop w-80 rounded-2xl border border-linehi/60 bg-panel/95 p-4 shadow-2xl backdrop-blur">
            <div className="pb-1 text-sm font-semibold">新建文件</div>
            <div className="truncate pb-2 font-mono text-2xs text-txt3" title={displayPath(newFileDir)}>
              目标：{displayPath(newFileDir)}
            </div>
            <input
              autoFocus
              className={`${inputCls} h-8`}
              placeholder="文件名（如 notes.md）"
              value={newFileName}
              onChange={(e) => {
                setNewFileName(e.target.value);
                setNewFileError("");
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !isImeComposing(e)) void submitNewFile();
                if (e.key === "Escape" && !busy) setNewFileOpen(false);
              }}
            />
            {newFileError && (
              <div className="pt-2 text-2xs leading-relaxed text-danger">{newFileError}</div>
            )}
            <div className="flex justify-end gap-2 pt-3">
              <button
                className="h-7 rounded-md border border-line bg-raised px-3 text-xs disabled:opacity-40"
                disabled={busy}
                onClick={() => setNewFileOpen(false)}
              >
                取消
              </button>
              <button
                className="flex h-7 items-center gap-1.5 rounded-md bg-accent px-3 text-xs font-semibold text-onaccent disabled:opacity-40"
                disabled={busy || !newFileName.trim()}
                onClick={() => void submitNewFile()}
              >
                {busy && <Loader2 className="size-3 animate-spin" />}
                创建
              </button>
            </div>
          </div>
        </div>
      )}
      {deleteTarget && isFilePanelTargetCurrent(deleteTarget.sid, sid) && (
        <div className="fixed inset-0 z-[70] grid place-items-center jsh-overlay">
          <div className="animate-jsh-pop w-[min(420px,calc(100vw-24px))] rounded-2xl border border-linehi/60 bg-panel/95 p-4 shadow-2xl backdrop-blur">
            <div className="pb-2 text-sm font-semibold text-danger">
              删除{deleteTarget.isDir ? "目录" : "文件"}
            </div>
            <div className="pb-2 text-xs leading-relaxed text-txt2">
              {deleteTarget.isDir
                ? `将递归删除目录「${deleteTarget.name}」及全部内容，不可恢复。`
                : `将删除文件「${deleteTarget.name}」，不可恢复。`}
              {isFtp && deleteTarget.isDir && (
                <span className="block pt-1 text-warn">
                  FTP 会话会逐项删除目录内全部文件与子目录（DELE + RMD），无法撤销。
                </span>
              )}
            </div>
            <div className="truncate rounded-md bg-input/70 px-2 py-1.5 font-mono text-2xs text-txt3" title={deleteTarget.path}>
              {deleteTarget.path}
            </div>
            {deleteError && (
              <div className="pt-2 text-2xs leading-relaxed text-danger">{deleteError}</div>
            )}
            <div className="flex justify-end gap-2 pt-3">
              <button
                className="h-7 rounded-md border border-line bg-raised px-3 text-xs disabled:opacity-40"
                disabled={busy}
                onClick={() => setDeleteTarget(null)}
              >
                取消
              </button>
              <button
                className="flex h-7 items-center gap-1.5 rounded-md bg-danger px-3 text-xs font-semibold text-onaccent disabled:opacity-40"
                disabled={busy}
                onClick={() => void submitDelete()}
              >
                {busy && <Loader2 className="size-3 animate-spin" />}
                确认删除
              </button>
            </div>
          </div>
        </div>
      )}
      {renameEntry && isFilePanelTargetCurrent(renameEntry.sid, sid) && (
        <PromptDialog
          open
          title="重命名"
          label="新名称"
          defaultValue={renameEntry.oldName}
          confirmText="重命名"
          onCancel={() => setRenameEntry(null)}
          onConfirm={async (raw) => {
            const target = renameEntry;
            if (!isFilePanelTargetCurrent(target.sid, sid)) {
              setRenameEntry(null);
              return;
            }
            const opSid = sid;
            const to = raw.trim();
            if (to && to !== target.oldName) {
              try {
                await doRename(target.from, withName(target.from, to));
                if (sidRef.current !== opSid) return;
                refresh();
              } catch (e) {
                if (sidRef.current !== opSid) return;
                onToast("error", `重命名失败：${String(e)}`);
                throw e; // PromptDialog 自身也会捕获并在弹窗内显示错误
              }
            }
          }}
        />
      )}
      {sudoOpen && (
        <PromptDialog
          open
          title="启用 SUDO 提权"
          message={
            "启用后，SFTP 后端将替换为 sudo sftp-server：\n列目录 / 读写 / 上传下载 / 右键菜单等所有文件操作均以 root 权限执行。\n\n如需恢复普通权限，重新连接该会话即可。"
          }
          label="sudo 密码"
          placeholder="留空使用会话密码 / NOPASSWD"
          inputType="password"
          allowEmpty
          emptyHint="留空表示使用会话凭证中的密码（支持 NOPASSWD）；密码不会写入日志。"
          confirmText="启用 sudo"
          onCancel={() => setSudoOpen(false)}
          onConfirm={async (password) => {
            try {
              await api.enableSudo(sid, password);
              // 结果由后端 sftp:state 事件推送，胶囊与状态栏会自动更新。
            } catch (e) {
              showNotice(`启用 sudo 失败：${String(e)}`);
            }
          }}
        />
      )}
      {editor && editor.sid === sid && (
        <FileEditor
          target={editor}
          onClose={() => setEditor(null)}
          onSaved={refresh}
        />
      )}
    </div>
  );
}


function ForwardCard({
  sid,
  onToast,
}: {
  sid: number;
  onToast: (kind: "error" | "info", text: string) => void;
}) {
  const [forwards, setForwards] = useState<
    { id: number; kind: string; desc: string }[]
  >([]);
  const [kind, setKind] = useState(2); // 0 本地 1 远程 2 动态（SOCKS5）：默认动态，开箱即用
  const [listen, setListen] = useState("0.0.0.0:1080"); // 预填默认监听地址，用户可直接点"启动"
  const [target, setTarget] = useState("");
  const [busy, setBusy] = useState(false);

  const refresh = useCallback(async () => {
    setForwards(await api.listForwards(sid).catch(() => []));
  }, [sid]);

  useEffect(() => {
    void refresh();
    const t = setInterval(refresh, 5000);
    return () => clearInterval(t);
  }, [refresh]);

  const add = async () => {
    if (!listen.trim() || busy) return;
    setBusy(true);
    try {
      await api.addForward(
        sid,
        kind,
        listen.trim(),
        kind === 2 ? "" : target.trim(),
      );
      setListen("");
      setTarget("");
      await refresh();
      onToast("info", "端口转发已启动");
    } catch (e) {
      onToast("error", `添加端口转发失败：${String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const remove = async (id: number) => {
    if (busy) return;
    setBusy(true);
    try {
      await api.removeForward(sid, id);
      await refresh();
      onToast("info", "端口转发已移除");
    } catch (e) {
      onToast("error", `移除端口转发失败：${String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const kindLabel = ["本地", "远程", "动态"];

  return (
    <div className="rounded-lg border border-line bg-panel p-3">
      <div className="flex items-center gap-2 pb-2">
        <Network className="size-4 text-accent" />
        <span className="text-xs font-semibold">端口转发</span>
        <div className="flex-1" />
        <span className="text-2xs text-txt3">
          {forwards.length > 0 ? `${forwards.length} 条活跃` : "未启用"}
        </span>
      </div>
      {forwards.length > 0 && (
        <div className="flex flex-col gap-1 pb-2">
          {forwards.map((f) => (
            <div
              key={f.id}
              className="flex items-center gap-1.5 rounded bg-input px-2 py-1 text-2xs"
            >
              <span className="rounded bg-accentdim px-1 font-mono text-accent">
                {f.kind}
              </span>
              <span className="truncate font-mono text-txt2">
                {f.desc || `#${f.id}`}
              </span>
              <div className="flex-1" />
              <button
                className="flex h-5 shrink-0 items-center gap-0.5 rounded border border-line px-1.5 text-2xs text-txt2 hover:border-danger hover:text-danger disabled:opacity-40"
                title="停止该转发（关闭本地监听端口）"
                disabled={busy}
                onClick={() => void remove(f.id)}
              >
                <X className="size-3" />
                停止
              </button>
            </div>
          ))}
        </div>
      )}
      <div className="flex items-center gap-1">
        <select
          className="h-7 rounded-md border border-line bg-input px-1 text-2xs outline-none"
          value={kind}
          onChange={(e) => setKind(Number(e.target.value))}
        >
          {kindLabel.map((l, i) => (
            <option key={l} value={i}>
              {l}
            </option>
          ))}
        </select>
        <input
          className="h-7 min-w-0 flex-1 rounded-md border border-line bg-input px-1.5 font-mono text-2xs outline-none placeholder:text-txt3 focus:border-accent"
          placeholder={kind === 2 ? "0.0.0.0:1080" : "127.0.0.1:8080"}
          value={listen}
          onChange={(e) => setListen(e.target.value)}
        />
        {kind !== 2 && (
          <input
            className="h-7 min-w-0 flex-1 rounded-md border border-line bg-input px-1.5 font-mono text-2xs outline-none placeholder:text-txt3 focus:border-accent"
            placeholder="目标 host:port"
            value={target}
            onChange={(e) => setTarget(e.target.value)}
          />
        )}
        <button
          className="flex h-7 shrink-0 items-center gap-1 rounded-md bg-accent px-2.5 text-2xs font-semibold text-onaccent hover:brightness-110 disabled:opacity-50"
          title={kind === 2 ? "启动 SOCKS5 动态转发" : "启动端口转发"}
          disabled={busy || !listen.trim()}
          onClick={() => void add()}
        >
          <Plus className="size-3.5" />
          启动
        </button>
      </div>
      {forwards.length === 0 && (
        <div className="pt-1.5 text-2xs leading-relaxed text-txt3">
          {kind === 2
            ? "动态模式：在本机开启 SOCKS5 代理（默认 0.0.0.0:1080），点击「启动」即可。"
            : kind === 0
              ? "本地模式：把本机端口映射到远端地址，填写监听与目标后点击「启动」。"
              : "远程模式：把远端端口映射回本机，填写监听与目标后点击「启动」。"}
        </div>
      )}
    </div>
  );
}

// ─── 监控 ───────────────────────────────────────────────────────────────

function MetricRow({
  label,
  value,
  ratio,
  color,
}: {
  label: string;
  value: string;
  ratio: number;
  color: string;
}) {
  return (
    <div>
      <div className="flex items-baseline gap-2 pb-1">
        <span className="text-2xs text-txt2">{label}</span>
        <div className="flex-1" />
        <span className="font-mono text-2xs">{value}</span>
      </div>
      <div className="h-1 overflow-hidden rounded-full bg-input">
        <div
          className="h-full rounded-full transition-all duration-500"
          style={{
            width: `${Math.max(2, Math.min(100, ratio * 100))}%`,
            background: color,
          }}
        />
      </div>
    </div>
  );
}

function MonitorPanel({
  metrics,
  addr,
  proto,
}: {
  metrics: Metrics | null;
  addr: string;
  proto: string;
}) {
  const memPct = Math.round((metrics?.memRatio ?? 0) * 100);
  const cores = metrics?.cpuCores ?? [];

  return (
    <div className="flex flex-col gap-2">
      {/* 数据来源卡片：指标来自会话实际运行的机器（SSH=远端，LOCAL=本机），
          而非连接目标地址。addr 只作次要信息展示。 */}
      <Card
        icon={<MonitorDot className="size-4 text-accent" />}
        title="系统 · 数据来源"
      >
        <div className="flex items-center gap-1.5 pb-1">
          <span className="min-w-0 truncate font-mono text-xs text-txt1">
            {proto === "SSH" ? "远端" : proto === "LOCAL" ? "本机" : "来源"} ·{" "}
            {metrics?.sysHost ?? "—"}
          </span>
          <button
            title="复制数据来源主机名"
            className="grid size-5 shrink-0 place-items-center rounded text-txt3 hover:bg-raised hover:text-accent"
            onClick={() => void navigator.clipboard.writeText(metrics?.sysHost ?? "")}
          >
            <Copy className="size-3" />
          </button>
          <span className="shrink-0 rounded bg-raised px-1.5 py-0.5 font-mono text-2xs text-txt3">
            {proto}
          </span>
        </div>
        <div className="pb-2 text-2xs leading-relaxed text-txt3">
          {addr && (
            <div className="truncate">
              连接目标 <span className="font-mono text-txt2">{addr}</span>
            </div>
          )}
          <div>以下系统信息来自上述数据来源主机</div>
        </div>
        <div className="flex flex-wrap gap-1.5 pb-2">
          <span className="rounded border border-line bg-input px-2 py-0.5 text-2xs text-txt2">
            {metrics?.sysOs ?? "—"}
          </span>
          {metrics?.sysKernel && (
            <span className="rounded border border-line bg-input px-2 py-0.5 font-mono text-2xs text-txt3">
              {metrics.sysKernel}
            </span>
          )}
        </div>
        <div className="flex items-center gap-3 text-2xs text-txt3">
          <span>
            时区 <span className="text-txt2">{metrics?.timezone ?? "—"}</span>
          </span>
          <span>
            运行时间{" "}
            <span className="text-txt2">{metrics?.sysUptime ?? "—"}</span>
          </span>
        </div>
      </Card>

      {/* CPU 卡片：总占用 + 每核心 */}
      <Card icon={<Cpu className="size-4 text-accent" />} title="CPU">
        <div className="flex items-baseline justify-between pb-1.5">
          <span className="text-2xs text-txt3">
            {metrics?.cpuCoreCount ?? cores.length} 核心
          </span>
          <span className="font-mono text-lg font-semibold text-txt1">
            {metrics?.cpuText ?? "—"}
          </span>
        </div>
        <div className="mb-2 h-1.5 overflow-hidden rounded-full bg-input">
          <div
            className="h-full rounded-full bg-accent transition-all duration-500"
            style={{ width: `${Math.max(2, (metrics?.cpuPct ?? 0) * 100)}%` }}
          />
        </div>
        {cores.length > 0 && (
          <div className="flex flex-col gap-1">
            {cores.map((v, i) => (
              <div key={i} className="flex items-center gap-2">
                <span className="w-5 text-right font-mono text-2xs text-txt3">
                  {i}
                </span>
                <div className="h-1 flex-1 overflow-hidden rounded-full bg-input">
                  <div
                    className="h-full rounded-full bg-accent/70"
                    style={{ width: `${Math.max(2, Number(v))}%` }}
                  />
                </div>
                <span className="w-9 text-right font-mono text-2xs text-txt2">
                  {v}%
                </span>
              </div>
            ))}
          </div>
        )}
      </Card>

      {/* 内存卡片：环形图 + 已用/缓存/空闲 */}
      <Card icon={<MemoryStick className="size-4 text-warn" />} title="内存">
        <div className="flex items-center gap-3">
          <div
            className="relative grid size-16 shrink-0 place-items-center rounded-full"
            style={{
              background: `conic-gradient(var(--color-warn) ${memPct}%, var(--color-line) 0)`,
            }}
          >
            <div className="grid size-12 place-items-center rounded-full bg-panel">
              <span className="font-mono text-2xs font-semibold text-txt1">
                {memPct}%
              </span>
            </div>
          </div>
          <div className="flex min-w-0 flex-1 flex-col gap-1">
            <Legend color="var(--color-warn)" label="已用" value={metrics?.memUsed ?? "—"} />
            <Legend color="var(--color-linehi)" label="缓存" value={metrics?.memCached ?? "—"} />
            <Legend color="var(--color-ok)" label="空闲" value={metrics?.memFree ?? "—"} />
            <div className="pt-0.5 font-mono text-2xs text-txt3">
              总 {metrics?.memText ?? "—"}
            </div>
          </div>
        </div>
      </Card>

      {/* 网络卡片 */}
      <Card icon={<ArrowUp className="size-4 text-ok" />} title="网络">
        <div className="flex flex-col gap-2">
          <TrafficRow
            color="var(--color-ok)"
            label="上传"
            rate={metrics?.netUp ?? "—"}
            total={metrics?.netUpTotal ?? "—"}
          />
          <TrafficRow
            color="var(--color-icon-blue)"
            label="下载"
            rate={metrics?.netDown ?? "—"}
            total={metrics?.netDownTotal ?? "—"}
          />
        </div>
      </Card>

      {/* 磁盘卡片 */}
      <Card
        icon={<HardDrive className="size-4 text-[var(--color-icon-blue)]" />}
        title="磁盘"
        badge={metrics?.diskFs || undefined}
      >
        <div className="flex items-baseline justify-between pb-1.5">
          <span className="font-mono text-2xs text-txt1">
            {metrics?.diskText ?? "—"}
          </span>
          <span className="font-mono text-2xs text-txt3">
            {Math.round((metrics?.diskRatio ?? 0) * 100)}%
          </span>
        </div>
        <div className="mb-2 h-1.5 overflow-hidden rounded-full bg-input">
          <div
            className="h-full rounded-full bg-[var(--color-icon-blue)] transition-all duration-500"
            style={{ width: `${Math.max(2, (metrics?.diskRatio ?? 0) * 100)}%` }}
          />
        </div>
        <div className="grid grid-cols-2 gap-2">
          <div className="rounded bg-input px-2 py-1">
            <div className="text-2xs text-txt3">读/s</div>
            <div className="font-mono text-2xs text-txt1">
              {metrics?.diskRead ?? "—"}
            </div>
          </div>
          <div className="rounded bg-input px-2 py-1">
            <div className="text-2xs text-txt3">写/s</div>
            <div className="font-mono text-2xs text-txt1">
              {metrics?.diskWrite ?? "—"}
            </div>
          </div>
        </div>
      </Card>
    </div>
  );
}

function Card({
  icon,
  title,
  badge,
  children,
}: {
  icon: React.ReactNode;
  title: string;
  badge?: string;
  children: React.ReactNode;
}) {
  return (
    <div className="rounded-xl border border-line/80 bg-panel/80 p-3">
      <div className="flex items-center gap-2 pb-2.5">
        {icon}
        <span className="text-xs font-semibold">{title}</span>
        <div className="flex-1" />
        {badge && (
          <span className="rounded-md bg-raised px-1.5 py-0.5 font-mono text-2xs text-txt3">
            {badge}
          </span>
        )}
      </div>
      {children}
    </div>
  );
}

function Legend({
  color,
  label,
  value,
}: {
  color: string;
  label: string;
  value: string;
}) {
  return (
    <div className="flex items-center gap-1.5 text-2xs">
      <span className="size-2 rounded-sm" style={{ background: color }} />
      <span className="text-txt3">{label}</span>
      <span className="ml-auto font-mono text-txt1">{value}</span>
    </div>
  );
}

function TrafficRow({
  color,
  label,
  rate,
  total,
}: {
  color: string;
  label: string;
  rate: string;
  total: string;
}) {
  return (
    <div className="flex items-center gap-2">
      <span className="size-2 shrink-0 rounded-full" style={{ background: color }} />
      <span className="w-8 text-2xs text-txt2">{label}</span>
      <span className="ml-auto font-mono text-2xs text-txt1">{rate}</span>
      <span className="w-16 text-right font-mono text-2xs text-txt3">
        {total}
      </span>
    </div>
  );
}

// ─── AI 助手（含 MCP 工具清单）──────────────────────────────────────────

function AiCard({
  aiItems,
  aiBusy,
  onAiStarted,
  onReset,
  sid,
  draft,
  updateDraft,
  onToast,
  tone,
}: {
  aiItems: AiTimelineItem[];
  aiBusy: boolean;
  onAiStarted?: (sid: number) => void;
  onReset: (sid: number) => void;
  sid: number;
  draft: AiDraftState;
  updateDraft: (sid: number, updater: (draft: AiDraftState) => AiDraftState) => void;
  onToast: (kind: "error" | "info", text: string) => void;
  /** 品牌吉祥物 tone：浅色背景用 light 版本。 */
  tone: "dark" | "light";
}) {
  const input = draft.input;
  const images = draft.images;
  const sending = draft.sending;
  const scrollRef = useRef<HTMLDivElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  // 等待用户确认的工具调用：输入框禁用，避免同一轮里再发新问题。
  const hasPending = aiItems.some(isPendingTool);

  useEffect(() => {
    scrollRef.current?.scrollTo({ top: scrollRef.current.scrollHeight });
  }, [aiItems]);

  const addImageFiles = (files: FileList | File[]) => {
    const originSid = sid;
    const list = Array.from(files).filter((f) => f.type.startsWith("image/"));
    if (list.length === 0) return;
    const MAX_BYTES = 4 * 1024 * 1024;
    for (const file of list) {
      if (file.size > MAX_BYTES) {
        onToast("error", `图片 ${file.name} 超过 4MB 限制，已跳过`);
        continue;
      }
      const reader = new FileReader();
      reader.onload = () => {
        const result = typeof reader.result === "string" ? reader.result : "";
        const comma = result.indexOf(",");
        if (comma < 0) return;
        const base64 = result.slice(comma + 1);
        const mimeType = file.type || "image/png";
        updateDraft(originSid, (cur) => {
          const res = appendAiImages(cur, [
            { mimeType, base64, name: file.name || "截图.png" },
          ]);
          if (res.rejected > 0) onToast("info", "单次最多附加 4 张图片");
          return res.draft;
        });
      };
      reader.readAsDataURL(file);
    }
  };

  const send = async (overrideText?: string) => {
    const originSid = sid;
    const text = (overrideText ?? input).trim();
    if ((!text && images.length === 0) || sending || hasPending || aiBusy) return;
    const promptText = text || "请分析附带的图片内容并给出建议。";
    const attached = images.map(({ mimeType, base64 }) => ({ mimeType, base64 }));
    updateDraft(originSid, (cur) => beginAiSend(cur));
    try {
      await api.aiPrompt(promptText, originSid, attached);
      // 入队成功后才清空：失败时保留草稿与图片，用户可直接重试。
      // 只清理发起会话的草稿/时间线/忙碌态，切换标签后不会误伤新会话。
      updateDraft(originSid, (cur) => finishAiSend(cur, true));
      onReset(originSid);
      // 请求已入队：先置忙碌，供应商响应慢时也能停止。
      onAiStarted?.(originSid);
    } catch (e) {
      updateDraft(originSid, (cur) => finishAiSend(cur, false));
      onToast("error", `AI 请求失败：${String(e)}`);
    }
  };

  /** 停止本轮 AI（含在途工具与待确认）；后端会取消并回填取消结果。 */
  const stop = async () => {
    try {
      await api.aiCancel(sid);
    } catch (e) {
      onToast("error", `取消失败：${String(e)}`);
    }
  };

  const QUICK_PROMPTS = [
    "读取当前终端输出并分析报错原因",
    "检查系统负载、内存和磁盘占用",
    "列出当前会话和已保存连接",
    "帮我生成安全清理日志的命令",
  ];

  return (
    <div className="flex min-h-0 flex-1 flex-col rounded-lg border border-line bg-panel p-3">
      <div className="flex items-center gap-2 pb-2">
        <BrandIcon name="ai" className="size-4 text-accent" />
        <span className="text-xs font-semibold">AI 助手</span>
        <div className="flex-1" />
        {aiItems.length > 0 && !aiBusy && (
          <button
            title="清空当前对话"
            onClick={() => onReset(sid)}
            className="rounded px-1.5 py-0.5 text-2xs text-txt3 hover:bg-raised hover:text-txt1"
          >
            清空
          </button>
        )}
        <span className="text-2xs text-txt3">会话 #{sid} · 上下文已脱敏</span>
      </div>
      <div
        ref={scrollRef}
        className="min-h-0 flex-1 overflow-y-auto whitespace-pre-wrap break-words rounded-md bg-termbg p-2.5 text-xs leading-relaxed text-onterm"
      >
        {aiItems.length > 0 ? (
          <div className="flex flex-col gap-1.5">
            {aiItems.map((item, i) =>
              item.kind === "thinking" ? (
                <AiThinkingView key={`th-${i}`} text={item.text} />
              ) : item.kind === "text" ? (
                <div key={`t-${i}`} className="whitespace-pre-wrap break-words">
                  {item.text}
                </div>
              ) : (
                <AiToolCardView
                  key={`${item.requestId}-${item.callId}`}
                  card={item}
                  onToast={onToast}
                />
              ),
            )}
          </div>
        ) : (
          <div className="flex h-full flex-col items-center justify-center gap-2 text-center">
            <Mascot state="thinking" tone={tone} size={72} />
            <div className="text-2xs leading-relaxed text-txt3">
              支持自动读取终端与文件、写操作审批确认、粘贴截图提问
            </div>
            <div className="mt-1 flex max-w-[280px] flex-wrap justify-center gap-1.5">
              {QUICK_PROMPTS.map((q) => (
                <button
                  key={q}
                  type="button"
                  disabled={sending || aiBusy}
                  onClick={() => void send(q)}
                  className="rounded-lg border border-line/70 bg-raised/60 px-2 py-1 text-2xs text-txt2 transition hover:border-accent hover:text-accent disabled:opacity-50"
                >
                  {q}
                </button>
              ))}
            </div>
          </div>
        )}
      </div>

      {/* 图片附件预览条（支持粘贴截图或点击图片按钮选择） */}
      {images.length > 0 && (
        <div className="mt-2 flex flex-wrap gap-1.5">
          {images.map((img, idx) => (
            <div
              key={`${img.name}-${idx}`}
              className="group relative flex items-center gap-1.5 rounded-lg border border-line bg-input p-1 pr-2"
            >
              <img
                src={`data:${img.mimeType};base64,${img.base64}`}
                alt={img.name}
                className="size-8 rounded object-cover"
              />
              <span className="max-w-[90px] truncate text-2xs text-txt2">{img.name}</span>
              <button
                type="button"
                title="移除图片"
                onClick={() =>
                  updateDraft(sid, (cur) => ({
                    ...cur,
                    images: cur.images.filter((_, i) => i !== idx),
                  }))
                }
                className="grid size-4 place-items-center rounded-full bg-raised text-txt3 hover:bg-danger/20 hover:text-danger"
              >
                <X className="size-2.5" />
              </button>
            </div>
          ))}
        </div>
      )}

      <input
        ref={fileInputRef}
        type="file"
        accept="image/png,image/jpeg,image/webp,image/gif"
        multiple
        className="hidden"
        onChange={(e) => {
          if (e.target.files) addImageFiles(e.target.files);
          e.target.value = "";
        }}
      />

      <div className="mt-2 flex h-9 items-center gap-1 rounded-xl border border-line/80 bg-input pl-1.5 pr-1 transition focus-within:border-accent/60">
        <button
          type="button"
          title="附加图片（也可直接 Ctrl+V / Cmd+V 粘贴截图）"
          disabled={sending || hasPending || aiBusy}
          onClick={() => fileInputRef.current?.click()}
          className="grid size-7 shrink-0 place-items-center rounded-lg text-txt3 transition hover:bg-raised hover:text-accent disabled:opacity-40"
        >
          <ImagePlus className="size-3.5" />
        </button>
        <input
          className="h-full flex-1 bg-transparent text-xs outline-none placeholder:text-txt3 disabled:opacity-60"
          placeholder={
            hasPending
              ? "等待工具调用确认…"
              : aiBusy
                ? "AI 正在处理…"
                : "向 AI 提问，或粘贴截图…"
          }
          value={input}
          disabled={sending || hasPending || aiBusy}
          onChange={(e) => {
            const value = e.target.value;
            updateDraft(sid, (cur) =>
              cur.input === value ? cur : { ...cur, input: value },
            );
          }}
          onPaste={(e) => {
            const items = e.clipboardData?.items;
            if (!items) return;
            const pastedFiles: File[] = [];
            for (let i = 0; i < items.length; i++) {
              if (items[i].type.startsWith("image/")) {
                const f = items[i].getAsFile();
                if (f) pastedFiles.push(f);
              }
            }
            if (pastedFiles.length > 0) {
              e.preventDefault();
              addImageFiles(pastedFiles);
            }
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !isImeComposing(e)) {
              e.preventDefault();
              void send();
            }
          }}
        />
        {(aiBusy || sending) && (
          <button
            className="grid size-7 place-items-center rounded-lg border border-line text-txt2 transition hover:border-danger/60 hover:text-danger"
            title="停止本轮 AI（含在途工具与待确认）"
            onClick={() => void stop()}
          >
            <Square className="size-3" />
          </button>
        )}
        <button
          className="grid size-7 place-items-center rounded-lg bg-accent text-onaccent transition hover:brightness-110 disabled:opacity-50"
          title={sending ? "发送中…" : "发送"}
          disabled={sending || hasPending || aiBusy || (!input.trim() && images.length === 0)}
          onClick={() => void send()}
        >
          {sending ? <Loader2 className="size-3.5 animate-spin" /> : <Send className="size-3.5" />}
        </button>
      </div>
    </div>
  );
}

/** 折叠展示模型思考/推理过程（OpenAI reasoning / Anthropic thinking / Ollama think）。 */
function AiThinkingView({ text }: { text: string }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="rounded-md border border-accent/30 bg-raised/40 px-2 py-1.5 text-2xs">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        className="flex w-full items-center gap-1.5 text-left font-medium text-accent/90 hover:text-accent"
      >
        <Brain className="size-3 shrink-0" />
        <span>思考过程</span>
        <span className="text-txt3">（{text.length} 字）</span>
        <ChevronDown className={`ml-auto size-3 transition ${open ? "rotate-180" : ""}`} />
      </button>
      {open && (
        <div className="mt-1.5 max-h-48 overflow-y-auto whitespace-pre-wrap break-words border-t border-line/50 pt-1.5 text-txt3">
          {text}
        </div>
      )}
    </div>
  );
}

/** AI 工具调用卡片：名称/server/风险/参数摘要/状态/结果摘要（可展开）。 */
function AiToolCardView({
  card,
  onToast,
}: {
  card: AiToolCard;
  onToast: (kind: "error" | "info", text: string) => void;
}) {
  const [answering, setAnswering] = useState(false);
  const pending = card.status === "pending-confirm";
  const statusLabel = AI_TOOL_STATUS_LABEL[card.status] ?? card.status;
  const tone =
    card.status === "success"
      ? "border-ok/40 text-ok"
      : card.status === "failed"
        ? "border-danger/40 text-danger"
        : card.status === "denied" || card.status === "cancelled"
          ? "border-warn/40 text-warn"
          : pending
            ? "border-accent/50 text-accent"
            : "border-line text-txt2";
  const answer = async (allow: boolean) => {
    setAnswering(true);
    try {
      await api.aiConfirmTool(card.requestId, card.callId, allow);
    } catch (e) {
      onToast("error", `工具确认失败：${String(e)}`);
    } finally {
      setAnswering(false);
    }
  };
  return (
    <div className={`rounded-md border bg-raised/50 px-2 py-1.5 text-2xs ${tone}`}>
      <div className="flex flex-wrap items-center gap-1.5">
        <Wrench className="size-3 shrink-0" />
        <span className="font-semibold text-txt1">{card.tool}</span>
        <span className="text-txt3">@ {card.server || "?"}</span>
        <span className="rounded bg-raised px-1 text-txt3">{card.risk}</span>
        <span className="ml-auto rounded bg-raised px-1 font-semibold">{statusLabel}</span>
      </div>
      {card.argsSummary && (
        <div className="mt-0.5 truncate font-mono text-txt3" title={card.argsSummary}>
          {card.argsSummary}
        </div>
      )}
      {pending && (
        <div className="mt-1.5 flex items-center gap-1.5">
          <button
            disabled={answering}
            onClick={() => void answer(true)}
            className="h-6 rounded-md bg-accent px-2 font-semibold text-onaccent hover:brightness-110 disabled:opacity-60"
          >
            允许
          </button>
          <button
            disabled={answering}
            onClick={() => void answer(false)}
            className="h-6 rounded-md border border-line px-2 text-txt2 hover:border-danger/60 hover:text-danger disabled:opacity-60"
          >
            拒绝
          </button>
          <span className="text-txt3">写/危险工具需确认后才会执行</span>
        </div>
      )}
      {card.resultSummary && (
        <details className="mt-1">
          <summary className="cursor-pointer select-none text-txt3 hover:text-txt1">
            结果摘要
          </summary>
          <pre className="mt-1 max-h-40 overflow-auto whitespace-pre-wrap rounded bg-termbg p-1.5 font-mono text-txt2">
            {card.resultSummary}
          </pre>
        </details>
      )}
    </div>
  );
}

// ─── SSH 服务端修改弹框（登录审计面直接修改）────────────────────────────────

/**
 * 目标侧登录审计面的直接修改（产品内置能力，见 app/src/server_mod.rs）：
 * - 只读展示：当前身份 / sudo / pam_lastlog 状态 / auditd 排除规则；
 * - 三个动作（全部经 exec 通道执行，无 PTY、不落 shell 历史）：
 *   disable_lastlog（注释 pam_lastlog，登录不再写 wtmp/lastlog，先备份）、
 *   audit_exclude_self（auditd 排除当前账号）、restore（回滚备份 + 删规则）；
 * - 每次动作后端回读验证并记入本机 commands.log（SERVER-CHANGE）。
 * 动作按钮两段式确认：第一次点击变为「确认执行」，再点才下发。
 */
function SshServerModDialog({
  sid,
  onToast,
  onClose,
}: {
  sid: number;
  onToast: (kind: "error" | "info", text: string) => void;
  onClose: () => void;
}) {
  const [status, setStatus] = useState<Awaited<ReturnType<typeof api.sshServerAuditStatus>> | null>(
    null,
  );
  const [loadErr, setLoadErr] = useState("");
  const [busy, setBusy] = useState(false);
  // 待二次确认的动作名（null = 无）。
  const [confirming, setConfirming] = useState<string | null>(null);
  useEffect(() => {
    if (confirming === null) return;
    const t = window.setTimeout(() => setConfirming(null), 3000);
    return () => window.clearTimeout(t);
  }, [confirming]);

  // Esc 关闭（window 级监听，不依赖焦点）。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  const refresh = useCallback(async () => {
    setLoadErr("");
    try {
      setStatus(await api.sshServerAuditStatus(sid));
    } catch (e) {
      setLoadErr(String(e));
    }
  }, [sid]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const runAction = (action: string, label: string) => {
    if (confirming !== action) {
      setConfirming(action);
      return;
    }
    setConfirming(null);
    setBusy(true);
    api
      .sshServerModify(sid, action)
      .then((detail) => {
        onToast("info", `${label}：${detail}`);
      })
      .catch((e) => {
        onToast("error", `${label}失败：${String(e)}`);
      })
      .finally(() => {
        setBusy(false);
        void refresh();
      });
  };

  const actionBtn = (action: string, label: string, enabled: boolean, hint: string) => {
    const confirmingThis = confirming === action;
    return (
      <button
        key={action}
        className={`h-7 rounded-md px-3 text-xs font-semibold disabled:opacity-40 ${
          confirmingThis ? "bg-accent" : "border border-line bg-raised hover:bg-line"
        } ${confirmingThis ? "text-onaccent" : "text-txt1"}`}
        disabled={busy || !enabled}
        title={hint}
        onClick={() => runAction(action, label)}
      >
        {busy ? "执行中…" : confirmingThis ? "确认执行？" : label}
      </button>
    );
  };

  return (
    <div className="fixed inset-0 z-[70] grid place-items-center jsh-overlay">
      <div className="animate-jsh-pop w-[26rem] rounded-2xl border border-linehi/60 bg-panel/95 p-4 shadow-2xl backdrop-blur">
        <div className="flex items-center justify-between pb-2">
          <div className="text-sm font-semibold">服务端修改（直接修改目标登录审计面）</div>
          <button className="grid size-6 place-items-center rounded-md text-txt3 hover:bg-raised hover:text-txt1" onClick={onClose}>
            <X className="size-3.5" />
          </button>
        </div>
        <div className="pb-2 text-2xs leading-relaxed text-txt3">
          动作经 SSH exec 通道执行（无 PTY、不落 shell 历史），后端写入后回读验证，
          并记入本机 <span className="font-mono">commands.log</span>（SERVER-CHANGE）。
          请确认该目标在演练授权范围内。
        </div>
        {status ? (
          <div className="space-y-1 rounded-md border border-line bg-raised p-2 font-mono text-2xs leading-relaxed text-txt2">
            <div>
              身份：uid={status.uid ?? "?"} {status.username}
              {status.uid === 0 ? "（root）" : status.sudo ? "（sudo -n 可用）" : "（非 root，无 NOPASSWD）"}
            </div>
            <div>
              pam_lastlog：
              {status.lastlogActive ? (
                <span className="text-red-400">登录写 wtmp / lastlog（可注释）</span>
              ) : status.pamSshdPresent ? (
                <span className="text-emerald-400">已注释 / 未启用</span>
              ) : (
                <span className="text-txt3">无 /etc/pam.d/sshd（非 PAM 目标？）</span>
              )}
            </div>
            <div>
              auditd：
              {status.auditctl
                ? status.auditExcludeSelf
                  ? <span className="text-emerald-400">已排除当前账号</span>
                  : "可用（当前账号未排除）"
                : <span className="text-txt3">不可用</span>}
            </div>
          </div>
        ) : loadErr ? (
          <div className="rounded-md border border-line bg-raised p-2 text-2xs text-red-400">
            查询失败：{loadErr}
          </div>
        ) : (
          <div className="grid place-items-center rounded-md border border-line bg-raised p-2 text-2xs text-txt3">
            正在查询目标审计面…
          </div>
        )}
        <div className="flex flex-wrap justify-end gap-2 pt-3">
          {actionBtn(
            "disable_lastlog",
            "注释 pam_lastlog",
            !!status && status.lastlogActive,
            "注释 /etc/pam.d/sshd 的 pam_lastlog 行（首次自动备份 sshd.pre-jsh）：登录不再写 wtmp / lastlog",
          )}
          {actionBtn(
            "audit_exclude_self",
            "auditd 排除当前账号",
            !!status && status.auditctl && !status.auditExcludeSelf,
            "auditctl -a exclude,always -F auid=<uid>：auditd 不再记录当前账号",
          )}
          {actionBtn(
            "restore",
            "回滚",
            !!status,
            "恢复 pam 备份（sshd.pre-jsh）并删除 auditd 排除规则",
          )}
        </div>
      </div>
    </div>
  );
}
