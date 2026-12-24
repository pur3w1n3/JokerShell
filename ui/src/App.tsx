import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AlertCircle, Copy, Download, Info, Settings, ShieldCheck, Unplug, X } from "lucide-react";
import {
  api,
  dirRequestSession,
  isTauri,
  markRemoteFileClipboard,
  onEvent,
  type AppSettings,
  type Metrics,
  type Profile,
  type SessionInfo,
  type Unlisten,
  type UpdateCheckResult,
  type VaultStatus,
} from "./lib/bridge";
import ConnectionsPage from "./components/Connections";
import { terminalOutput } from "./lib/terminalOutput";
import ConnectingWorkspace from "./components/ConnectingWorkspace";
import TitleBar from "./components/TitleBar";
import TopBar from "./components/TopBar";
import WorkspacePage, {
  type RightPanel,
  type WorkspaceHandle,
} from "./components/Workspace";
import SettingsDialog from "./components/SettingsDialog";
import { UpdateModal } from "./components/UpdatePanel";
import VaultSetupDialog from "./components/VaultSetupDialog";
import Mascot from "./lib/mascot";
import { isLightBackground } from "./lib/backgrounds";
import SettingsButton from "./components/SettingsButton";
import ResizeHandles from "./components/ResizeHandles";
import CommandPalette, { type PaletteCommand } from "./components/CommandPalette";
import ShortcutHelp from "./components/ShortcutHelp";
import {
  matchShortcut,
  isEditableTarget,
  isTerminalLikeTarget,
  focusVisibleTerminal,
  resolveCtrlFRoute,
} from "./lib/shortcuts";
import {
  mergeSessionFromSnapshot,
  normalizeDetachedSeed,
  sessionFromSnapshot,
  toDetachedSessionInfo,
  type SessionSnapshotItem,
} from "./lib/detachedSession";
import { reconcileSessionsOnResync } from "./lib/sessionReconcile";
import { applyAccent } from "./lib/accents";
import { applyBackground } from "./lib/backgrounds";
import { applyUiScale } from "./lib/uiScale";
import { applyUiDensity } from "./lib/uiDensity";
import { applyUiFontSize } from "./lib/uiFont";
import type { AiTimelineItem, AiToolCard } from "./lib/aiTypes";
import {
  mergeTransferEvent,
  mergeTransferRecords,
  summarizeTransfer,
  type TransferAction,
  type TransferTaskView,
} from "./lib/transfer";

export type Toast = {
  id: number;
  kind: "error" | "info";
  text: string;
  /** 可选操作（如「撤销」）：点击后执行并关闭该提示。 */
  action?: { label: string; onClick: () => void };
};

/** 活动中心条目：错误/信息不再随 toast 消失，可回看、复制、清理。 */
export type ActivityEntry = {
  id: number;
  kind: "error" | "info";
  text: string;
  /** 毫秒时间戳。 */
  at: number;
  /** 关联会话（能归属时）。 */
  sid?: number | null;
};

export interface FileItem {
  name: string;
  isDir: boolean;
  size: number;
}

/** 拆分窗口启动参数：初始化脚本注入的 base64url(JSON)，或 ?detached=&d= 查询串。 */
function readDetachedSeed(): SessionInfo | null {
  try {
    if (typeof window === "undefined") return null;
    const injected = (window as unknown as { __JSH_DETACHED__?: string })
      .__JSH_DETACHED__;
    const raw =
      injected ?? new URLSearchParams(window.location.search).get("d");
    if (!raw) return null;
    const b64 = raw.replace(/-/g, "+").replace(/_/g, "/");
    const padded = b64 + "=".repeat((4 - (b64.length % 4)) % 4);
    const bin = atob(padded);
    const bytes = Uint8Array.from(bin, (c) => c.charCodeAt(0));
    const obj = JSON.parse(new TextDecoder().decode(bytes)) as Partial<SessionInfo> & {
      sid?: number;
    };
    return normalizeDetachedSeed(obj);
  } catch {
    return null;
  }
}
const DETACHED_SEED = readDetachedSeed();

export default function App() {
  // 拆分窗口：只承载一个从主窗口拆出的会话（关闭窗口时标签接回主窗口）。
  const detached = DETACHED_SEED;
  const [profiles, setProfiles] = useState<Profile[]>([]);
  const [sessions, setSessions] = useState<SessionInfo[]>(detached ? [detached] : []);
  const [activeSid, setActiveSid] = useState<number | null>(detached ? detached.sid : null);
  // 事件回调在挂载时注册一次，闭包里的 activeSid / sessions 会陈旧；用 ref 读取当前值。
  const activeSidRef = useRef<number | null>(activeSid);
  activeSidRef.current = activeSid;
  // 把标签焦点同步给后端：AI / MCP 工具省略 sid 时以它为目标，
  // 而不是「最后一个 ready 的会话」。会话关闭/切换都会更新。
  useEffect(() => {
    void api.setActiveSession(activeSid).catch(() => {});
  }, [activeSid]);
  const sessionsRef = useRef<SessionInfo[]>(sessions);
  sessionsRef.current = sessions;
  // 记录本地新建会话的时间：resync 时给 1 秒内尚未出现在快照里的占位会话一次宽限。
  const sessionAddedAtRef = useRef<Map<number, number>>(new Map());
  // 监控数据按会话 sid 索引：每个 LOCAL / SSH 会话各自上报自己的指标，
  // 避免全局单例在切换会话时把 A 机器的指标显示成 B 机器的。
  const [metrics, setMetrics] = useState<Record<number, Metrics>>({});
  const [toasts, setToasts] = useState<Toast[]>([]);
  // cwd / 认证报告按会话保存：切标签不能沿用上一个会话的路径或认证信息。
  const [cwdBySid, setCwdBySid] = useState<Record<number, string>>({});
  // sudo/SFTP 状态按会话 sid 索引：多会话下互不串扰。
  const [sftpKinds, setSftpKinds] = useState<Record<number, number>>({});
  // 文件平铺列表与 AI 文本按会话保存：切换标签恢复各自内容，后台输出不串台。
  const [fileEntries, setFileEntries] = useState<Record<number, FileItem[]>>({});
  const [fileStatus, setFileStatus] = useState("");
  const [transferText, setTransferText] = useState("");
  // 统一传输中心：taskId → 任务视图（含历史）。没有 taskId 的旧事件仍走 transferText。
  const [transferTasks, setTransferTasks] = useState<Map<number, TransferTaskView>>(
    new Map(),
  );
  const [aiTimelines, setAiTimelines] = useState<Record<number, AiTimelineItem[]>>({});
  // AI 时间线按 requestId 分段：同一会话并发提问时只显示最新一轮，
  // 旧轮迟到的 token 仍归入自己的分段，不会覆盖新回答。
  const aiTimelineRef = useRef<Map<number, Map<number, AiTimelineItem[]>>>(new Map());
  // 用户点了「重新提问」后，旧请求迟到的 token 不再上屏（新请求 id 一定更大）。
  const aiMinRequestRef = useRef<Map<number, number>>(new Map());
  // 每个会话是否有在途 AI 请求（用于停止按钮与忙碌提示）。
  const [aiBusy, setAiBusy] = useState<Record<number, boolean>>({});
  const [authBySid, setAuthBySid] = useState<Record<number, string>>({});
  // 会话状态 / 错误 / 重连中：按 sid 索引，供标签徽标与内联错误横幅使用。
  const [sessionStates, setSessionStates] = useState<Record<number, string>>({});
  const [sessionErrors, setSessionErrors] = useState<Record<number, string>>({});
  const [reconnecting, setReconnecting] = useState<Record<number, boolean>>({});
  // 事件回调注册一次，用 ref 读取最新的“重连中”集合。
  const reconnectingRef = useRef<Set<number>>(new Set());
  // 重连会在内部关闭旧会话（失败时还会清理新骨架），产生 1~2 条 session:closed。
  // 这些关闭事件不能销毁保留的标签；用时间窗忽略，正常关闭走撤销定时器兜底。
  const ignoredCloseUntilRef = useRef<Map<number, number>>(new Map());
  // SSH 弱网意外断联后的指数退避自动重连定时器与重试计数。
  const autoReconnectTimersRef = useRef<Map<number, number>>(new Map());
  const autoReconnectAttemptsRef = useRef<Map<number, number>>(new Map());
  // 因网络异常保留的断开标签（SSH 自动重连中/达上限，或 RDP 意外断开等待手动重连）：
  // session:snapshot 不得将其误删，仅在用户主动关闭或重连成功后移除。
  const preservedDisconnectedRef = useRef<Set<number>>(new Set());
  // 关闭标签的撤销窗口：先移除 UI，延迟才真正关闭后端会话。
  const closedTabsRef = useRef<
    { sid: number; index: number; session: SessionInfo }[]
  >([]);
  const closeTimersRef = useRef<Map<number, number>>(new Map());
  // 正在关闭的会话墓碑：从点击关闭到后端确认关闭之间，session:ready / 快照 /
  // 重连收尾都不能把标签加回来（重连内部会先关旧会话再开同 sid 的新会话）。
  // 值为真正向后端发出 close 的时间戳；0 表示仍在撤销窗口内。
  const closingRef = useRef<Map<number, number>>(new Map());
  // 已拆到独立窗口的会话：后端仍在运行，快照/resync 不能把它们加回本窗口。
  const detachedSidsRef = useRef<Set<number>>(new Set());
  // 关闭窗口前正在等待撤销窗口的会话：先把它们真正关闭再退出。
  const flushingClosesRef = useRef(false);
  const [settings, setSettings] = useState<AppSettings | null>(null);
  const [settingsError, setSettingsError] = useState("");
  // 终端设置独立保存：设置对话框尚未加载完成时，settings:changed 事件也不能丢。
  const [terminalSettings, setTerminalSettings] = useState<AppSettings["terminal"]>({
    fontSize: 13,
    scrollback: 5000,
    theme: "joker-dark",
    fontFamily: "",
    lineHeight: 1.25,
    cursorStyle: "block",
    confirmMultilinePaste: true,
  });
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsTab, setSettingsTab] = useState<
    "ai" | "vault" | "terminal" | "appearance"
  >("ai");
  const [updateInfo, setUpdateInfo] = useState<UpdateCheckResult | null>(null);
  const [updateModalOpen, setUpdateModalOpen] = useState(false);
  const [updateBannerDismissed, setUpdateBannerDismissed] = useState(false);
  const [vault, setVault] = useState<VaultStatus | null>(null);
  const [vaultLoadError, setVaultLoadError] = useState<string | null>(null);
  // 视图与会话解耦：切回连接管理不关闭会话，方便多屏/多任务来回切换。
  const [view, setView] = useState<"connections" | "workspace">(
    detached ? "workspace" : "connections",
  );
  // SSH 请求在获得真实 sid 之前只显示标签，不允许向上一个会话发送输入。
  const [opening, setOpening] = useState<Profile[]>([]);
  const openingRef = useRef(new Map<string, Profile>());
  const [selectedOpening, selectOpening] = useState<string | null>(null);
  const openingIdRef = useRef(selectedOpening);
  openingIdRef.current = selectedOpening;
  const viewRef = useRef(view);
  viewRef.current = view;
  const focusOpening = useCallback((id: string) => {
    selectOpening(id);
    setActiveSid(null);
    setView("workspace");
  }, []);
  const finishOpening = useCallback((id: string) => {
    openingRef.current.delete(id);
    setOpening([...openingRef.current.values()]);
    selectOpening((cur) => cur === id ? null : cur);
  }, []);
  // 其他协议继续使用独立的连接等待页。
  const [pendingConnect, setPendingConnect] = useState<Profile | null>(null);
  const pendingConnectRef = useRef<Profile | null>(pendingConnect);
  pendingConnectRef.current = pendingConnect;
  const startPendingConnect = useCallback((profile: Profile) => {
    if (profile.protocol === "SSH") {
      focusOpening(profile.id);
      if (openingRef.current.has(profile.id)) return false;
      openingRef.current.set(profile.id, profile);
      setOpening([...openingRef.current.values()]);
      return true;
    }
    setPendingConnect(profile);
    setView("workspace");
    return true;
  }, [focusOpening]);
  const failConnect = useCallback((profile: Profile) => {
    if (profile.protocol === "SSH") {
      finishOpening(profile.id);
      if (openingIdRef.current !== profile.id || activeSidRef.current != null) return;
      setActiveSid(sessionsRef.current.at(-1)?.sid ?? null);
    } else {
      setPendingConnect(null);
    }
    setView("connections");
  }, [finishOpening]);
  const cancelPendingConnect = useCallback(() => {
    setPendingConnect(null);
    setView("connections");
  }, []);
  // 命令面板 / 快捷键总览与工作区命令句柄（分屏 / 面板开关）。
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [shortcutsOpen, setShortcutsOpen] = useState(false);
  // 打开设置前的焦点元素：关闭弹框后把焦点还回去。
  const settingsTriggerRef = useRef<HTMLElement | null>(null);
  const workspaceRef = useRef<WorkspaceHandle>(null);
  // 活动中心：错误/信息长期保留（toast 只负责即时提醒）。
  const [activities, setActivities] = useState<ActivityEntry[]>([]);
  const [activityOpen, setActivityOpen] = useState(false);
  const activitySeq = useRef(1);
  // 后台标签产生输出：标签上显示小圆点，切过去即清除。
  const [outputTabs, setOutputTabs] = useState<Record<number, boolean>>({});
  // 从会话错误横幅跳到连接管理时，要求 Connections 打开对应连接的编辑框。
  const [editProfileId, setEditProfileId] = useState<string | null>(null);
  // 命令面板「新建连接」：递增序号触发 Connections 打开新建对话框。
  const [createRequest, setCreateRequest] = useState(0);
  const toastSeq = useRef(1);

  const pushToast = useCallback(
    (
      kind: "error" | "info",
      text: string,
      action?: Toast["action"],
      ttlMs?: number,
    ) => {
      const id = toastSeq.current++;
      setToasts((t) => [...t.slice(-4), { id, kind, text, action }]);
      // 错误同时进入活动中心：toast 4s 消失，但记录可回看 / 复制 / 清理。
      if (kind === "error") {
        setActivities((cur) =>
          [
            { id: activitySeq.current++, kind, text, at: Date.now() },
            ...cur,
          ].slice(0, 200),
        );
      }
      // 错误提示（连接失败等高频反馈）4s 收敛，info 保持 6s；带撤销动作的
      // 提示与关闭延迟窗口同寿（调用方显式传 ttlMs）。
      setTimeout(
        () => setToasts((t) => t.filter((x) => x.id !== id)),
        ttlMs ?? (kind === "error" ? 4000 : 6000),
      );
    },
    [],
  );

  // 首次打开程序后台静默检查更新（不阻塞首屏启动；仅主窗口执行）。
  useEffect(() => {
    if (!isTauri || detached) return;
    let cancelled = false;
    const timer = setTimeout(() => {
      void api
        .checkForUpdate()
        .then((res) => {
          if (!cancelled) setUpdateInfo(res);
        })
        .catch(() => {
          // 离线或未配置仓库时静默忽略，用户仍可手动点击更新按钮检查。
        });
    }, 1500);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [detached]);

  const openSettings = useCallback(
    (tab: "ai" | "vault" | "terminal" | "appearance" = "ai") => {
      settingsTriggerRef.current = document.activeElement as HTMLElement | null;
      setSettingsTab(tab);
      setSettingsOpen(true);
    },
    [],
  );

  /** 关闭弹层后的焦点回收：触发元素还在就还给它，否则交给可见终端。 */
  const restoreFocus = useCallback((el: HTMLElement | null) => {
    requestAnimationFrame(() => {
      if (el && document.contains(el)) el.focus();
      else focusVisibleTerminal();
    });
  }, []);

  /** 记录到活动中心（最多保留 200 条，最新的在前）。 */
  const pushActivity = useCallback(
    (kind: "error" | "info", text: string, sid?: number | null) => {
      setActivities((cur) =>
        [
          { id: activitySeq.current++, kind, text, at: Date.now(), sid },
          ...cur,
        ].slice(0, 200),
      );
    },
    [],
  );

  /// 从标签列表移除会话（乐观更新，保证点击必有响应）。
  /// 按会话索引的视图状态不在这里丢弃：关闭有撤销窗口，撤销后要原样恢复。
  const removeSession = useCallback((sid: number) => {
    setSessions((cur) => {
      const idx = cur.findIndex((s) => s.sid === sid);
      if (idx < 0) return cur;
      const next = cur.filter((s) => s.sid !== sid);
      setActiveSid((a) =>
        a === sid ? (next[Math.max(0, idx - 1)]?.sid ?? next[0]?.sid ?? null) : a,
      );
      return next;
    });
    sessionAddedAtRef.current.delete(sid);
  }, []);

  /// 真正丢弃某个会话的前端状态（撤销窗口结束或后端确认关闭后调用）。
  const finalizeSession = useCallback((sid: number) => {
    const drop = <T,>(cur: Record<number, T>): Record<number, T> => {
      if (!(sid in cur)) return cur;
      const next = { ...cur };
      delete next[sid];
      return next;
    };
    setMetrics(drop);
    setSftpKinds(drop);
    setFileEntries(drop);
    setAiTimelines(drop);
    setAiBusy(drop);
    setSessionStates(drop);
    setSessionErrors(drop);
    setReconnecting(drop);
    setOutputTabs(drop);
    setCwdBySid(drop);
    setAuthBySid(drop);
    aiTimelineRef.current.delete(sid);
    aiMinRequestRef.current.delete(sid);
  }, []);

  /** 撤销关闭：在延迟窗口内恢复标签（会话后端一直存活，无需重连）。 */
  const undoClose = useCallback(
    (sid?: number) => {
      const stack = closedTabsRef.current;
      const target =
        sid != null ? stack.find((x) => x.sid === sid) : stack[stack.length - 1];
      if (!target) {
        pushToast("info", "没有可恢复的标签");
        return;
      }
      const timer = closeTimersRef.current.get(target.sid);
      if (timer !== undefined) {
        window.clearTimeout(timer);
        closeTimersRef.current.delete(target.sid);
      }
      // 撤销后清除墓碑：后续 session:ready / 快照可以正常恢复该标签。
      closingRef.current.delete(target.sid);
      closedTabsRef.current = stack.filter((x) => x.sid !== target.sid);
      setSessions((cur) => {
        if (cur.some((s) => s.sid === target.sid)) return cur;
        const next = [...cur];
        next.splice(Math.min(target.index, next.length), 0, target.session);
        return next;
      });
      setActiveSid(target.sid);
      setView("workspace");
    },
    [pushToast],
  );

  const cancelAutoReconnect = useCallback((sid: number) => {
    const t = autoReconnectTimersRef.current.get(sid);
    if (t !== undefined) {
      window.clearTimeout(t);
      autoReconnectTimersRef.current.delete(sid);
    }
    autoReconnectAttemptsRef.current.delete(sid);
  }, []);

  /**
   * 关闭标签：UI 立即移除，后端延迟关闭，留出撤销窗口（Ctrl+Shift+T
   * 或提示里的「撤销」）。窗口过后才真正 close_session。
   */
  const UNDO_CLOSE_MS = 8000;
  const closeSession = useCallback(
    (sid: number) => {
      cancelAutoReconnect(sid);
      preservedDisconnectedRef.current.delete(sid);
      const list = sessionsRef.current;
      const index = list.findIndex((s) => s.sid === sid);
      if (index < 0) return;
      if (closedTabsRef.current.some((x) => x.sid === sid)) return;
      const session = list[index];
      removeSession(sid);
      closingRef.current.set(sid, 0);
      closedTabsRef.current = [
        ...closedTabsRef.current,
        { sid, index, session },
      ].slice(-10);
      const timer = window.setTimeout(() => {
        closeTimersRef.current.delete(sid);
        closingRef.current.set(sid, Date.now());
        closedTabsRef.current = closedTabsRef.current.filter((x) => x.sid !== sid);
        finalizeSession(sid);
        void api.closeSession(sid).catch(() => {});
        // 后端可能因事件丢失不再发 session:closed：60 秒后回收墓碑，避免无界增长。
        window.setTimeout(() => {
          if ((closingRef.current.get(sid) ?? 0) > 0) closingRef.current.delete(sid);
        }, 60_000);
      }, UNDO_CLOSE_MS);
      closeTimersRef.current.set(sid, timer);
      pushToast(
        "info",
        `已关闭会话「${session.name}」`,
        { label: "撤销", onClick: () => undoClose(sid) },
        UNDO_CLOSE_MS,
      );
      // 关闭后焦点可能随按钮一起消失：还给当前可见终端。
      requestAnimationFrame(() => focusVisibleTerminal());
    },
    [removeSession, finalizeSession, pushToast, undoClose, cancelAutoReconnect],
  );

  /**
   * 退出应用：先把撤销窗口内待关闭的会话真正关闭，再让后端关闭全部窗口并退出事件循环。
   * 标题栏 X、Alt+F4（系统关闭请求）、Ctrl+Shift+Q 与命令面板共用这一条路径。
   */
  const quitApplication = useCallback(async () => {
    if (flushingClosesRef.current) return;
    flushingClosesRef.current = true;
    for (const sid of Array.from(closeTimersRef.current.keys())) {
      const timer = closeTimersRef.current.get(sid);
      if (timer !== undefined) window.clearTimeout(timer);
      closeTimersRef.current.delete(sid);
      closingRef.current.set(sid, Date.now());
      closedTabsRef.current = closedTabsRef.current.filter((x) => x.sid !== sid);
      finalizeSession(sid);
      await api.closeSession(sid).catch(() => {});
    }
    try {
      await api.quitApp();
    } catch {
      // 后端不可用（浏览器预览 / IPC 异常）：至少把当前窗口关掉。
      void import("@tauri-apps/api/window")
        .then(({ getCurrentWindow }) => getCurrentWindow().close())
        .catch(() => {});
    }
  }, [finalizeSession]);

  /**
   * 原地重连：复用同一 sid，标签 / 终端缓冲 / 分屏引用都不失效。
   * 失败时保留标签，把错误内联展示（重试 / 编辑连接 / 关闭）。
   */
  const reconnectSession = useCallback(async (sid: number) => {
    cancelAutoReconnect(sid);
    const s = sessionsRef.current.find((x) => x.sid === sid);
    if (!s || reconnectingRef.current.has(sid)) return;
    reconnectingRef.current.add(sid);
    // 重连期间（及失败后短暂窗口）忽略该会话的关闭事件，标签与缓冲必须保留。
    ignoredCloseUntilRef.current.set(sid, Date.now() + 30_000);
    setReconnecting((cur) => ({ ...cur, [sid]: true }));
    setSessionErrors((cur) => {
      if (!(sid in cur)) return cur;
      const next = { ...cur };
      delete next[sid];
      return next;
    });
    try {
      await api.reconnectSession(sid, s.profileId, s.tabId ?? 0);
      // 重连期间标签已被关闭：墓碑负责挡住 ready，不能再更新它的状态。
      if (closingRef.current.has(sid)) return;
      preservedDisconnectedRef.current.delete(sid);
      setSessionStates((cur) => ({ ...cur, [sid]: "Active" }));
      // 成功：旧会话的关闭事件已按序先到；再保留 3 秒防迟到重放。
      ignoredCloseUntilRef.current.set(sid, Date.now() + 3_000);
    } catch (e) {
      if (closingRef.current.has(sid)) return;
      setSessionErrors((cur) => ({ ...cur, [sid]: String(e) }));
      setSessionStates((cur) => ({ ...cur, [sid]: "Failed" }));
      pushActivity("error", `重连失败（会话 ${sid}）：${String(e)}`, sid);
      // 失败时 open_session 的清理还会再发一条 Disconnected：延长忽略窗口。
      ignoredCloseUntilRef.current.set(sid, Date.now() + 10_000);
    } finally {
      reconnectingRef.current.delete(sid);
      setReconnecting((cur) => {
        if (!(sid in cur)) return cur;
        const next = { ...cur };
        delete next[sid];
        return next;
      });
    }
  }, [cancelAutoReconnect, pushActivity]);

  /**
   * SSH 弱网断联自动重连（指数退避：1.5s → 3s → 5s → 8s → 12s → 15s，最多 6 次）。
   * 原地复用同一 sid，保留标签、终端回滚历史与分屏布局；用户关闭或手动重连会立即取消。
   */
  const scheduleSshAutoReconnectRef = useRef<(sid: number) => void>(() => {});
  scheduleSshAutoReconnectRef.current = (sid: number) => {
    const BACKOFF_MS = [1500, 3000, 5000, 8000, 12000, 15000];
    if (closingRef.current.has(sid)) return;
    const s = sessionsRef.current.find((x) => x.sid === sid);
    if (!s || s.proto !== "SSH" || !s.profileId) return;
    if (autoReconnectTimersRef.current.has(sid)) return;

    const attempt = (autoReconnectAttemptsRef.current.get(sid) ?? 0) + 1;
    if (attempt > BACKOFF_MS.length) {
      autoReconnectAttemptsRef.current.delete(sid);
      setSessionStates((cur) => ({ ...cur, [sid]: "Disconnected" }));
      setSessionErrors((cur) => ({
        ...cur,
        [sid]: `网络断开，自动重连已达上限（${BACKOFF_MS.length} 次），请恢复网络后点击「重连」`,
      }));
      pushToast("error", `SSH「${s.name}」自动重连失败，请检查网络后手动重连`);
      return;
    }

    autoReconnectAttemptsRef.current.set(sid, attempt);
    preservedDisconnectedRef.current.add(sid);
    const delay = BACKOFF_MS[attempt - 1];
    setSessionStates((cur) => ({ ...cur, [sid]: "Connecting" }));
    setSessionErrors((cur) => ({
      ...cur,
      [sid]: `SSH 连接因网络波动断开，${(delay / 1000).toFixed(1)}s 后进行第 ${attempt}/${BACKOFF_MS.length} 次自动重连…`,
    }));

    const timer = window.setTimeout(() => {
      autoReconnectTimersRef.current.delete(sid);
      void (async () => {
        if (closingRef.current.has(sid) || reconnectingRef.current.has(sid)) return;
        const curSession = sessionsRef.current.find((x) => x.sid === sid);
        if (!curSession || !curSession.profileId) return;
        reconnectingRef.current.add(sid);
        ignoredCloseUntilRef.current.set(sid, Date.now() + 30_000);
        setReconnecting((cur) => ({ ...cur, [sid]: true }));
        try {
          await api.reconnectSession(sid, curSession.profileId, curSession.tabId ?? 0);
          if (closingRef.current.has(sid)) return;
          autoReconnectAttemptsRef.current.delete(sid);
          preservedDisconnectedRef.current.delete(sid);
          setSessionStates((cur) => ({ ...cur, [sid]: "Active" }));
          setSessionErrors((cur) => {
            if (!(sid in cur)) return cur;
            const next = { ...cur };
            delete next[sid];
            return next;
          });
          ignoredCloseUntilRef.current.set(sid, Date.now() + 3_000);
          pushToast("info", `SSH「${curSession.name}」已自动重连`);
          pushActivity("info", `SSH「${curSession.name}」第 ${attempt} 次自动重连成功`, sid);
        } catch (e) {
          if (closingRef.current.has(sid)) return;
          ignoredCloseUntilRef.current.set(sid, Date.now() + 10_000);
          pushActivity(
            "error",
            `SSH「${curSession.name}」第 ${attempt}/${BACKOFF_MS.length} 次自动重连失败：${String(e)}`,
            sid,
          );
          // 继续排期下一次退避重试
          reconnectingRef.current.delete(sid);
          setReconnecting((cur) => {
            if (!(sid in cur)) return cur;
            const next = { ...cur };
            delete next[sid];
            return next;
          });
          scheduleSshAutoReconnectRef.current(sid);
          return;
        }
        reconnectingRef.current.delete(sid);
        setReconnecting((cur) => {
          if (!(sid in cur)) return cur;
          const next = { ...cur };
          delete next[sid];
          return next;
        });
      })();
    }, delay);
    autoReconnectTimersRef.current.set(sid, timer);
  };

  /** 把标签拆出到独立窗口：新窗口承载该会话，本窗口移除标签（不关闭会话）。 */
  const detachSession = useCallback(
    (sid: number) => {
      if (detached) return;
      const s = sessions.find((x) => x.sid === sid);
      if (!s) return;
      cancelAutoReconnect(sid);
      preservedDisconnectedRef.current.delete(sid);
      void api
        .detachSession(toDetachedSessionInfo(s))
        .then(() => {
          detachedSidsRef.current.add(sid);
          removeSession(sid);
        })
        .catch((e) => pushToast("error", String(e)));
    },
    [detached, sessions, removeSession, pushToast],
  );

  /** 拆分窗口「交回主窗口」：关闭本窗口，窗口事件会把标签接回主窗口。 */
  const closeDetachedWindow = useCallback(() => {
    if (!isTauri) return;
    void import("@tauri-apps/api/window")
      .then(({ getCurrentWindow }) => getCurrentWindow().close())
      .catch(() => {});
  }, []);

  /** 标签拖拽结束：拖出窗口=拆分为新窗口；拖到主窗口内=合并进主窗口。 */
  const handleTabDragEnd = useCallback(
    async (sid: number, screenX: number, screenY: number) => {
      if (!isTauri) return;
      const s = sessions.find((x) => x.sid === sid);
      if (!s) return;
      const info = toDetachedSessionInfo(s);
      try {
        const { getAllWindows, getCurrentWindow } = await import("@tauri-apps/api/window");
        const cur = getCurrentWindow();
        // dragend 的 screenX/Y 是逻辑(CSS)像素，窗口几何是物理像素。
        const sf = await cur.scaleFactor();
        const px = screenX * sf;
        const py = screenY * sf;
        const [cx, cy, cw, ch] = [
          (await cur.outerPosition()).x,
          (await cur.outerPosition()).y,
          (await cur.outerSize()).width,
          (await cur.outerSize()).height,
        ];
        if (px >= cx && px < cx + cw && py >= cy && py < cy + ch) {
          return; // 在本窗口内松开：保持原样
        }
        // 命中主窗口 → 合并过去（拆分窗口不再嵌套拆分）。
        for (const win of await getAllWindows()) {
          if (win.label === cur.label || win.label !== "main") continue;
          const pos = await win.outerPosition();
          const size = await win.outerSize();
          if (
            px < pos.x ||
            px >= pos.x + size.width ||
            py < pos.y ||
            py >= pos.y + size.height
          ) {
            continue;
          }
          const { emitTo } = await import("@tauri-apps/api/event");
          await emitTo(win.label, "session:adopt", info);
          removeSession(sid);
          if (detached) closeDetachedWindow();
          return;
        }
        // 已在独立窗口：拖到窗口外不应“再拆一次”（后端会复用已有窗口，
        // 前端却把标签移除，窗口只剩“会话已结束”）。
        if (detached) return;
        // 不在任何窗口内 → 拉出为独立窗口。
        await api.detachSession(info);
        detachedSidsRef.current.add(sid);
        removeSession(sid);
      } catch (e) {
        pushToast("error", `标签拖拽失败：${String(e)}`);
      }
    },
    [sessions, detached, removeSession, closeDetachedWindow, pushToast],
  );

  const refreshProfiles = useCallback(async () => {
    try {
      setProfiles(await api.listProfiles());
    } catch (e) {
      pushToast("error", String(e));
    }
  }, [pushToast]);

  const refreshVault = useCallback(async () => {
    try {
      const st = await api.vaultStatus();
      setVault(st);
      setVaultLoadError(null);
      return st;
    } catch (e) {
      setVaultLoadError(String(e));
      throw e;
    }
  }, []);

  /** 统一加载设置：初始加载与 app:resync 重同步共用，保证弹窗不会拿到硬编码默认值。 */
  const loadSettings = useCallback(async () => {
    try {
      const s = await api.getSettings();
      setSettings(s);
      setTerminalSettings(s.terminal);
      applyAccent(s.accent);
      applyBackground(s.background);
      void applyUiScale(s.uiScale);
      applyUiFontSize(s.uiFontSize);
      applyUiDensity(s.uiDensity);
      setSettingsError("");
    } catch (e) {
      setSettingsError(String(e));
      throw e;
    }
  }, []);

  /** EventBus Lagged 后的重同步：重新拉取配置 / 连接 / 凭证状态 / 会话快照。 */
  const resync = useCallback(() => {
    // 拆分窗口只显示自己的会话：整表重同步会把它覆盖掉。
    if (detached) return;
    void refreshProfiles();
    void refreshVault().catch(() => {});
    void loadSettings().catch(() => {});
    void api.listSessions()
      .then((list) => {
        if (!Array.isArray(list)) return;
        // 重同步以快照为准：快照里没有的旧标签必须移除（此前只合并不清理，
        // 会留下幽灵标签）。1 秒内刚新建、快照可能还没来得及包含的占位会话
        // 给予宽限，避免刚点“新建”就被 resync 抹掉。
        const now = Date.now();
        // 撤销窗口内的标签、正在关闭的标签、已拆到独立窗口的会话都不能被
        // 重同步加回来（否则撤销期内会复活、拆分窗口会双开同一 PTY）；
        // 意外断联保留的标签（preservedDisconnectedRef）也不能被 resync 抹掉。
        const hidden = new Set<number>();
        for (const sid of closingRef.current.keys()) hidden.add(sid);
        for (const item of closedTabsRef.current) hidden.add(item.sid);
        for (const sid of detachedSidsRef.current) hidden.add(sid);
        const result = reconcileSessionsOnResync(
          sessionsRef.current,
          list,
          activeSidRef.current,
          {
            now,
            hidden,
            reconnecting: reconnectingRef.current,
            preservedDisconnected: preservedDisconnectedRef.current,
            addedAt: sessionAddedAtRef.current,
          },
        );
        setSessions(result.sessions);
        setActiveSid((a) => {
          if (a != null && reconnectingRef.current.has(a)) return a;
          if (a != null && preservedDisconnectedRef.current.has(a)) return a;
          if (a != null && result.sessions.some((s) => s.sid === a)) return a;
          return result.sessions[0]?.sid ?? a;
        });
      })
      .catch(() => {});
  }, [refreshProfiles, refreshVault, loadSettings]);

  // AI 时间线：按会话 + requestId 分段，只展示最新一轮（与旧 aiTexts 语义一致）。
  const publishAiTimeline = useCallback((sid: number) => {
    const byReq = aiTimelineRef.current.get(sid);
    if (!byReq) return;
    let latest = -1;
    for (const id of byReq.keys()) if (id > latest) latest = id;
    for (const id of byReq.keys()) if (id < latest - 3) byReq.delete(id);
    const items = latest >= 0 ? [...(byReq.get(latest) ?? [])] : [];
    setAiTimelines((cur) => ({ ...cur, [sid]: items }));
  }, []);

  // 工具卡片按 (requestId, callId) 就地更新；与文本段共享同一时间线保持到达顺序。
  const pushAiTool = useCallback(
    (sid: number, card: AiToolCard) => {
      let byReq = aiTimelineRef.current.get(sid);
      if (!byReq) {
        byReq = new Map();
        aiTimelineRef.current.set(sid, byReq);
      }
      const items = byReq.get(card.requestId) ?? [];
      const idx = items.findIndex((it) => it.kind === "tool" && it.callId === card.callId);
      if (idx >= 0) items[idx] = { kind: "tool", ...card };
      else items.push({ kind: "tool", ...card });
      byReq.set(card.requestId, items);
      publishAiTimeline(sid);
    },
    [publishAiTimeline],
  );

  useEffect(() => {
    // onEvent 是异步的：StrictMode 的 setup → cleanup → setup 中，第一次 cleanup
    // 执行时 unlisteners 仍为空。必须记录 cancelled，并在 await 返回后立即自注销。
    let cancelled = false;
    void refreshProfiles();
    void refreshVault().catch(() => {});
    void loadSettings().catch(() => {});
    const unlisteners: Unlisten[] = [];
    const reg = async (name: string, fn: (p: any) => void) => {
      if (cancelled) return;
      const un = await onEvent(name, fn);
      if (cancelled) {
        un();
        return;
      }
      unlisteners.push(un);
    };

    void (async () => {
      // 在 ready 之前监听，保留首包，直到对应的终端窗格挂载。
      await reg("term:out", (p: { sid: number; data: string }) => {
        if (typeof p?.sid !== "number" || typeof p.data !== "string") return;
        terminalOutput.publish(p.sid, p.data);
        if (p.sid === activeSidRef.current) return;
        setOutputTabs((cur) => (cur[p.sid] ? cur : { ...cur, [p.sid]: true }));
      });
      // OS 探测回写后后端发布 ProfileList → 桥转成此事件，前端重新拉取列表以刷新 OS 图标。
      await reg("profiles:changed", () => {
        void refreshProfiles();
      });
      await reg("session:ready", (p: SessionInfo) => {
        // 拆分窗口只关心自己的会话（会话事件是全局广播的）。
        if (detached && p.sid !== detached.sid) return;
        // 已拆分到独立窗口的会话（含独立窗口内点击刷新/重连触发的新 ready）：
        // 主窗口不得将其重新加回标签栏。
        if (!detached && detachedSidsRef.current.has(p.sid)) return;
        // 标签正在关闭（含撤销窗口与等待后端确认）：不要再加回来。
        if (closingRef.current.has(p.sid)) return;
        const known = sessionsRef.current.find((s) => s.sid === p.sid);
        const openingSsh = p.proto === "SSH" && openingRef.current.has(p.profileId) &&
          !reconnectingRef.current.has(p.sid) && !known?.tabId;
        if (openingSsh) finishOpening(p.profileId);
        if (!known && !detached && p.proto === "SSH") terminalOutput.prepare(p.sid);
        setSessions((cur) => {
          const idx = cur.findIndex((s) => s.sid === p.sid);
          if (idx < 0) {
            sessionAddedAtRef.current.set(p.sid, Date.now());
            return [...cur, p];
          }
          // 快照可能先用占位数据（proto 未知 / addr 为空）建了标签；
          // ready 是权威信息，需就地纠正，否则不支持监控的协议会被误判。
          const next = [...cur];
          next[idx] = { ...next[idx], ...p };
          return next;
        });
        setSessionStates((cur) => ({ ...cur, [p.sid]: "Active" }));
        // 重连已成功：旧会话的关闭事件先于 ready 到达，忽略窗口再兜底几秒。
        // 只对重连会话设置：全新会话在 3 秒内真实断开不能被吞掉（会留幽灵标签）。
        if (reconnectingRef.current.has(p.sid)) {
          ignoredCloseUntilRef.current.set(p.sid, Date.now() + 3_000);
        }
        setSessionErrors((cur) => {
          if (!(p.sid in cur)) return cur;
          const next = { ...cur };
          delete next[p.sid];
          return next;
        });
        // 连接真正 ready 才写“最近使用”，失败不影响会话。
        if (p.profileId) {
          void api
            .markProfileUsed(p.profileId)
            .then((lastUsed) => setProfiles((cur) => cur.map((profile) =>
              profile.id === p.profileId ? { ...profile, recent: true, lastUsed } : profile,
            )))
            .catch(() => {});
        }
        // 若这是刚刚点击连接的目标，结束占位等待页（后台其它会话 ready 不干扰）。
        setPendingConnect((cur) => {
          if (!cur) return cur;
          return !p.profileId || p.profileId === cur.id ? null : cur;
        });
        // 只有新会话才抢焦点 / 切到工作区；后台标签的重连完成不打断当前操作。
        if (!known || openingSsh) {
          if (openingSsh && (openingIdRef.current !== p.profileId || activeSidRef.current != null || viewRef.current === "connections")) {
            // 用户已切走。后端 ready 会自动激活新会话，恢复用户实际选中的标签。
            const current = activeSidRef.current ?? (openingIdRef.current === p.profileId ? p.sid : null);
            setActiveSid(current);
            void api.setActiveSession(current).catch(() => {});
          } else {
            setActiveSid(p.sid);
            setView("workspace");
          }
          setCwdBySid((cur) => (cur[p.sid] === "~" ? cur : { ...cur, [p.sid]: "~" }));
          setAuthBySid((cur) => (cur[p.sid] ? { ...cur, [p.sid]: "" } : cur));
        }
      });
      await reg("session:closed", (p: { sid: number }) => {
        terminalOutput.discard(p.sid);
        // 已拆分到独立窗口的会话：独立窗口原地刷新/重连也会先发 session:closed 再发
        // 同 sid 的 session:ready；主窗口不能在此清除 detachedSidsRef（只有独立窗口
        // 真正关闭触发 session:reattached 或拖回触发 session:adopt 时才交回主窗口）。
        if (!detached && detachedSidsRef.current.has(p.sid)) return;
        const closing = closingRef.current.get(p.sid);
        // 原地重连期间（含失败后的清理）旧会话会关闭：此时不能销毁标签。
        const ignoredUntil = ignoredCloseUntilRef.current.get(p.sid) ?? 0;
        if (closing !== undefined) {
          // 撤销窗口内的关闭来自重连/旧会话，标签还在撤销栈里。
          // 已发出 close 之后的事件才做最终清理；墓碑保留到超时回收，
          // 防止重连 ready 在最终关闭事件之前把标签加回来。
          if (closing === 0) return;
        } else if (reconnectingRef.current.has(p.sid) || Date.now() < ignoredUntil) {
          return;
        }
        ignoredCloseUntilRef.current.delete(p.sid);
        // 非用户主动关闭的意外断联：
        // - SSH：保留标签与终端历史，自动启动指数退避后台重连；
        // - RDP：保留标签并标记为已断开，方便一键点击重连恢复。
        if (closing === undefined) {
          const dropped = sessionsRef.current.find((x) => x.sid === p.sid);
          if (dropped?.proto === "SSH" && dropped.profileId) {
            pushToast("info", `SSH「${dropped.name}」因网络波动断开，正在自动重连…`);
            scheduleSshAutoReconnectRef.current(p.sid);
            return;
          }
          if (dropped?.proto === "RDP" && dropped.profileId) {
            preservedDisconnectedRef.current.add(p.sid);
            setSessionStates((cur) => ({ ...cur, [p.sid]: "Disconnected" }));
            setSessionErrors((cur) => ({
              ...cur,
              [p.sid]: "RDP 连接已断开，可点击「重连」按钮恢复会话",
            }));
            pushToast("info", `RDP「${dropped.name}」连接已断开，可点击重连恢复`);
            return;
          }
        }
        // 后端确认关闭：结束撤销窗口（若仍在），并丢弃该会话的前端状态。
        cancelAutoReconnect(p.sid);
        preservedDisconnectedRef.current.delete(p.sid);
        const timer = closeTimersRef.current.get(p.sid);
        if (timer !== undefined) {
          window.clearTimeout(timer);
          closeTimersRef.current.delete(p.sid);
        }
        closedTabsRef.current = closedTabsRef.current.filter((x) => x.sid !== p.sid);
        detachedSidsRef.current.delete(p.sid);
        removeSession(p.sid);
        finalizeSession(p.sid);
      });
      // 后端会话状态（Connecting/Active/Failed/Disconnected…）：标签徽标用。
      await reg("session:state", (p: { sid?: number; state?: string }) => {
        if (typeof p?.sid !== "number" || typeof p?.state !== "string") return;
        if (p.state === "Connecting" && !detached && openingRef.current.size &&
            !sessionsRef.current.some((s) => s.sid === p.sid)) terminalOutput.prepare(p.sid);
        setSessionStates((cur) => ({ ...cur, [p.sid as number]: p.state as string }));
      });
      // 事件总线 Lagged 后后端会重发会话快照；用它校对本地标签，避免丢失的
      // SessionReady / Disconnected 造成幽灵标签或漏标签。
      await reg(
        "session:snapshot",
        (p: { sessions?: SessionSnapshotItem[] }) => {
          if (detached) return;
          const list = p?.sessions;
          if (!Array.isArray(list)) return;
          const ids = new Set(list.map((s) => s.sid));
          setSessions((cur) => {
            const kept = cur
              // 重连中或意外断联保留的标签可能暂时不在快照里，保留它。
              .filter(
                (s) =>
                  ids.has(s.sid) ||
                  reconnectingRef.current.has(s.sid) ||
                  preservedDisconnectedRef.current.has(s.sid),
              )
              .map((s) => {
                const snap = list.find((x) => x.sid === s.sid);
                // 快照是 ready 丢失/重放时的兜底：只补本地缺失字段，
                // 不用快照空值覆盖已确定信息，并保留 tabId/smbWmi。
                return mergeSessionFromSnapshot(s, snap);
              });
            for (const s of list) {
              // 已撤销关闭 / 重连中 / 正在关闭 / 已拆出的会话不因快照重复加回。
              if (reconnectingRef.current.has(s.sid)) continue;
              if (closingRef.current.has(s.sid)) continue;
              if (detachedSidsRef.current.has(s.sid)) continue;
              if (!cur.some((c) => c.sid === s.sid)) {
                sessionAddedAtRef.current.set(s.sid, Date.now());
                kept.push(sessionFromSnapshot(s));
              }
            }
            return kept;
          });
          const current = activeSidRef.current;
          if (current != null && reconnectingRef.current.has(current)) return;
          const active = list.find(
            (s) =>
              s.active &&
              !detachedSidsRef.current.has(s.sid) &&
              !closingRef.current.has(s.sid),
          )?.sid;
          if (active !== undefined) setActiveSid(active);
        },
      );
      await reg("metrics", (p: (Metrics & { sid?: number }) | null) => {
        // 没有 sid 的事件无法归属会话，直接丢弃，避免污染其它会话的监控数据。
        const sid = p?.sid;
        if (!p || typeof sid !== "number") return;
        setMetrics((cur) => ({ ...cur, [sid]: p }));
      });
      await reg("term:cwd", (p: { sid?: number; path: string }) => {
        // 按会话保存：切回后台标签时恢复它自己的路径，后台 cd 也不会污染当前标签。
        const sid = typeof p.sid === "number" ? p.sid : activeSidRef.current;
        if (sid == null) return;
        setCwdBySid((cur) => ({ ...cur, [sid]: p.path }));
      });
      await reg("file:entries", (p: { requestId?: number; sid?: number | null; entries: FileItem[] }) => {
        // 优先用事件自带的 sid（FTP/SMB 直发路径会在命令返回前发事件）；
        // 否则用发起列目录时登记的 requestId → sid 归属，
        // 未知请求才退回当前活动会话（兼容旧调用方）。树视图按 requestId 自行归属。
        const sid =
          typeof p.sid === "number"
            ? p.sid
            : dirRequestSession(p.requestId) ?? activeSidRef.current;
        if (sid == null) return;
        setFileEntries((cur) => ({ ...cur, [sid]: p.entries }));
      });
      await reg("file:status", (p: { text: string }) => setFileStatus(p.text));
      await reg("sftp:state", (p: { sid?: number; kind: number; detail: string }) => {
        // 后端现在带 sid：只更新对应会话；旧后端无 sid 时兼容全局更新。
        if (typeof p.sid === "number") {
          setSftpKinds((cur) => ({ ...cur, [p.sid as number]: p.kind }));
        } else {
          // 旧后端无 sid：用 ref 读取当前会话（注册时的 activeSid 闭包会陈旧）。
          const sid = activeSidRef.current;
          setSftpKinds((cur) => (sid == null ? cur : { ...cur, [sid]: p.kind }));
        }
        setFileStatus(p.detail || "");
      });
      await reg(
        "transfer",
        (p: {
          taskId?: number;
          state?: string;
          done?: number;
          total?: number;
          text?: string;
          protocol?: string;
          direction?: string;
          name?: string;
          error?: string | null;
          speed?: number;
          eta?: number | null;
          resumable?: boolean;
          offset?: number;
        }) => {
          if (p.taskId == null) {
            // 旧格式事件：保持原有单行展示。
            const progress =
              typeof p.done === "number" && typeof p.total === "number"
                ? `${p.done}/${p.total}`
                : "";
            setTransferText(
              p.text || [p.state, progress].filter(Boolean).join(" ") || "传输中",
            );
            return;
          }
          setTransferTasks((cur) => mergeTransferEvent(cur, p));
        },
      );
      await reg(
        "ai:thinking",
        (p: { sid?: number | null; requestId?: number; text: string }) => {
          const sid = typeof p?.sid === "number" ? p.sid : activeSidRef.current;
          if (sid == null || typeof p.requestId !== "number" || !p.text) return;
          if (p.requestId < (aiMinRequestRef.current.get(sid) ?? 0)) return;
          let byReq = aiTimelineRef.current.get(sid);
          if (!byReq) {
            byReq = new Map();
            aiTimelineRef.current.set(sid, byReq);
          }
          const items = byReq.get(p.requestId) ?? [];
          const last = items[items.length - 1];
          if (last && last.kind === "thinking") {
            last.text += p.text;
          } else {
            items.push({ kind: "thinking", text: p.text });
          }
          byReq.set(p.requestId, items);
          publishAiTimeline(sid);
          setAiBusy((cur) => (cur[sid] ? cur : { ...cur, [sid]: true }));
        },
      );
      await reg(
        "ai:token",
        (p: { sid?: number | null; requestId?: number; text: string }) => {
          // 流式输出归属发起请求的会话；没有 sid 的旧事件才落到当前标签。
          const sid = typeof p?.sid === "number" ? p.sid : activeSidRef.current;
          if (sid == null) return;
          if (typeof p.requestId !== "number") {
            // 浏览器 mock / 旧后端没有 requestId：保持单一文本流的旧行为。
            setAiTimelines((cur) => {
              const items = cur[sid] ?? [];
              const last = items[items.length - 1];
              const text =
                last?.kind === "text" ? (isTauri ? p.text : last.text + p.text) : p.text;
              const next =
                last?.kind === "text"
                  ? [...items.slice(0, -1), { kind: "text" as const, text }]
                  : [...items, { kind: "text" as const, text }];
              return { ...cur, [sid]: next };
            });
            return;
          }
          // 已被「重新提问」清空：旧请求的迟到 token 直接丢弃。
          if (p.requestId < (aiMinRequestRef.current.get(sid) ?? 0)) return;
          let byReq = aiTimelineRef.current.get(sid);
          if (!byReq) {
            byReq = new Map();
            aiTimelineRef.current.set(sid, byReq);
          }
          const items = byReq.get(p.requestId) ?? [];
          const last = items[items.length - 1];
          if (last && last.kind === "text") {
            // Tauri 后端发的是本段累计文本；浏览器 mock 是增量。
            last.text = isTauri ? p.text : last.text + p.text;
          } else {
            items.push({ kind: "text", text: p.text });
          }
          byReq.set(p.requestId, items);
          publishAiTimeline(sid);
          setAiBusy((cur) => (cur[sid] ? cur : { ...cur, [sid]: true }));
        },
      );
      await reg(
        "ai:tool",
        (p: {
          sid?: number | null;
          requestId?: number;
          callId?: string;
          server?: string;
          tool?: string;
          argsSummary?: string;
          risk?: string;
          status?: string;
          resultSummary?: string;
        }) => {
          const sid = typeof p?.sid === "number" ? p.sid : activeSidRef.current;
          if (sid == null || typeof p.requestId !== "number" || !p.callId) return;
          if (p.requestId < (aiMinRequestRef.current.get(sid) ?? 0)) return;
          pushAiTool(sid, {
            requestId: p.requestId,
            callId: p.callId,
            server: p.server ?? "",
            tool: p.tool ?? "",
            argsSummary: p.argsSummary ?? "",
            risk: p.risk ?? "Unknown",
            status: p.status ?? "running",
            resultSummary: p.resultSummary ?? "",
          });
          setAiBusy((cur) => (cur[sid] ? cur : { ...cur, [sid]: true }));
        },
      );
      await reg(
        "ai:done",
        (p: { sid?: number | null; requestId?: number; reason?: string }) => {
          const sid = typeof p?.sid === "number" ? p.sid : activeSidRef.current;
          if (sid == null) return;
          // 旧请求迟到的 done 不能清掉新请求的忙碌状态。
          if (typeof p.requestId === "number") {
            let latest = -1;
            const byReq = aiTimelineRef.current.get(sid);
            if (byReq) for (const id of byReq.keys()) latest = Math.max(latest, id);
            if (latest > p.requestId) return;
          }
          setAiBusy((cur) => (cur[sid] ? { ...cur, [sid]: false } : cur));
        },
      );
      await reg("auth:report", (p: { sid?: number; method: string; detail: string }) => {
        // 认证报告按 sid 保存：后台会话的认证过程不污染当前标签，切回时仍能看到。
        const sid = typeof p.sid === "number" ? p.sid : activeSidRef.current;
        if (sid == null) return;
        setAuthBySid((cur) => ({ ...cur, [sid]: `${p.method} · ${p.detail}` }));
      });
      await reg("app:error", (p: { message: string }) => {
        // 连接异步失败时退出占位等待页并返回连接管理（错误由 toast 展示）。
        if (pendingConnectRef.current) {
          setPendingConnect(null);
          setView("connections");
        }
        // pushToast 会把错误同时记入活动中心。
        pushToast("error", p.message);
      });
      await reg("app:info", (p: { message: string }) => {
        pushActivity("info", p.message);
        pushToast("info", p.message);
      });
      // RDP 远端剪贴板收到文件：已尝试写回本机剪贴板，提供“打开目录”兜底。
      await reg(
        "rdp:files",
        (p: {
          sid?: number;
          dir: string;
          files?: string[];
          copied: number;
          error?: string | null;
        }) => {
          if (!p?.dir) return;
          // 文件已由后端写进本机剪贴板：抑制 1 秒轮询把它当作“本地复制”再宣告回远端
          // （否则会把远端刚复制的剪贴板覆盖掉）。必须在任何 await 之前打标记。
          markRemoteFileClipboard(p.files);
          const text = p.error
            ? `RDP 剪贴板文件已保存到 ${p.dir}；写入本机剪贴板失败：${p.error}`
            : `RDP 剪贴板文件已复制到剪贴板（${p.copied} 项），可直接在本机粘贴或从右上角拖出`;
          pushToast(
            "info",
            text,
            {
              label: "打开目录",
              onClick: () => {
                void api.openLocalPath(p.dir).catch(() => {});
              },
            },
            10000,
          );
        },
      );
      // 后端 EventBus Lagged 后要求前端重新拉取快照（事件可能已经丢失）。
      await reg("app:resync", () => resync());
      await reg(
        "settings:changed",
        (p: {
          terminal: AppSettings["terminal"];
          uiScale?: number;
          uiFontSize?: number;
          uiDensity?: AppSettings["uiDensity"];
          graphics?: AppSettings["graphics"];
          accent?: string;
          background?: string;
        }) => {
          setTerminalSettings(p.terminal);
          setSettings((cur) =>
            cur
              ? {
                  ...cur,
                  terminal: p.terminal,
                  uiScale: p.uiScale ?? cur.uiScale,
                  uiFontSize: p.uiFontSize ?? cur.uiFontSize,
                  uiDensity: p.uiDensity ?? cur.uiDensity,
                  graphics: p.graphics ?? cur.graphics,
                  accent: p.accent ?? cur.accent,
                  background: p.background ?? cur.background,
                }
              : cur,
          );
          if (typeof p.uiScale === "number") void applyUiScale(p.uiScale);
          if (typeof p.uiFontSize === "number") applyUiFontSize(p.uiFontSize);
          if (p.uiDensity) applyUiDensity(p.uiDensity);
          // 主题与图形设置可能来自另一窗口：本窗口同步应用。
          if (p.accent) applyAccent(p.accent);
          if (p.background) applyBackground(p.background);
          if (p.graphics) {
            // 图形帧率上限由各画布自行读取有效规格（含连接级覆盖）。
            window.dispatchEvent(new CustomEvent("jokershell:graphics-changed"));
          }
          // 事件只带界面相关的部分字段；重新拉取完整设置，避免设置弹框
          // 用「只更新了一半」的 initial 判定并覆盖其它字段（AI/MCP/日志等）。
          void loadSettings().catch(() => {});
        },
      );
      // 另一个窗口把标签拖到本窗口：接管该会话（仅主窗口）。
      await reg("session:adopt", (p: SessionInfo) => {
        if (detached || typeof p?.sid !== "number") return;
        detachedSidsRef.current.delete(p.sid);
        setSessions((cur) => (cur.some((c) => c.sid === p.sid) ? cur : [...cur, p]));
        setActiveSid(p.sid);
        setView("workspace");
      });
      // 拆分窗口关闭：把标签接回主窗口（会话一直在后台保持连接）。
      await reg("session:reattached", (p: { sid?: number }) => {
        if (detached || typeof p?.sid !== "number") return;
        const sid = p.sid;
        detachedSidsRef.current.delete(sid);
        // 拆分窗口挂载时可能把后端“当前会话”改成它自己的 sid；接回后恢复主窗口焦点。
        void api.setActiveSession(activeSidRef.current).catch(() => {});
        void api
          .listSessions()
          .then((list) => {
            const s = Array.isArray(list)
              ? list.find((x) => x.sid === sid)
              : undefined;
            if (s) {
              setSessions((cur) =>
                cur.some((c) => c.sid === sid) ? cur : [...cur, s],
              );
            } else {
              resync();
            }
          })
          .catch(() => {});
      });
    })();

    return () => {
      cancelled = true;
      unlisteners.forEach((u) => u());
    };
  }, [pushToast, pushActivity, refreshProfiles, refreshVault, loadSettings, resync, removeSession, finalizeSession, finishOpening]);

  const [closePromptOpen, setClosePromptOpen] = useState(false);
  const [closeRemember, setCloseRemember] = useState(false);

  const requestMainClose = useCallback(() => {
    let pref: string | null = null;
    try {
      pref = window.localStorage.getItem("jsh.closeAction");
    } catch {}
    if (pref === "tray") {
      void api.hideToTray();
      return;
    }
    if (pref === "quit") {
      void quitApplication();
      return;
    }
    setCloseRemember(false);
    setClosePromptOpen(true);
  }, [quitApplication]);

  const confirmCloseAction = useCallback(
    (action: "tray" | "quit") => {
      if (closeRemember) {
        try {
          window.localStorage.setItem("jsh.closeAction", action);
        } catch {}
      }
      setClosePromptOpen(false);
      if (action === "tray") {
        void api.hideToTray();
      } else {
        void quitApplication();
      }
    },
    [closeRemember, quitApplication],
  );

  // 关闭应用时若仍有标签处在撤销窗口：先把它们真正关闭，再放行窗口关闭，
  // 避免进程退出后远端会话只能等 TCP 超时。Tauri 2 在 JS 注册 close-requested
  // 监听后会自动 prevent_close，由 JS 侧负责 destroy；主窗口因此统一改走 quit_app
  // （关闭全部窗口并退出事件循环），拆分窗口则只关闭自身并把会话接回主窗口。
  useEffect(() => {
    if (!isTauri) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void (async () => {
      try {
        const { getCurrentWindow } = await import("@tauri-apps/api/window");
        const win = getCurrentWindow();
        const un = await win.onCloseRequested(async (event) => {
          if (flushingClosesRef.current) return;
          if (!detached) {
            // 主窗口：X / Alt+F4 按关闭偏好决定最小化到托盘、直接退出或弹窗询问。
            event.preventDefault();
            requestMainClose();
            return;
          }
          const pending = Array.from(closeTimersRef.current.keys());
          if (pending.length === 0) return;
          event.preventDefault();
          flushingClosesRef.current = true;
          for (const sid of pending) {
            const timer = closeTimersRef.current.get(sid);
            if (timer !== undefined) window.clearTimeout(timer);
            closeTimersRef.current.delete(sid);
            closingRef.current.set(sid, Date.now());
            closedTabsRef.current = closedTabsRef.current.filter((x) => x.sid !== sid);
            finalizeSession(sid);
            await api.closeSession(sid).catch(() => {});
          }
          await win.close().catch(() => {});
        });
        if (disposed) un();
        else unlisten = un;
      } catch {
        // 非桌面环境或旧版 API：退出时由进程结束兜底（服务端最终会看到连接断开）。
      }
    })();
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [detached, finalizeSession, requestMainClose]);

  // 切到某个标签即视为已读：清除它的后台输出圆点。
  useEffect(() => {
    if (activeSid == null) return;
    setOutputTabs((cur) => {
      if (!cur[activeSid]) return cur;
      const next = { ...cur };
      delete next[activeSid];
      return next;
    });
  }, [activeSid]);

  const activeSession = sessions.find((s) => s.sid === activeSid) ?? null;
  const openingTab = activeSession ? undefined : opening.find((p) => p.id === selectedOpening) ?? opening[0];
  const connecting = view === "workspace" ? pendingConnect ?? openingTab : null;
  const activeMetrics = metrics[activeSid ?? -1] ?? null;
  // 状态栏只汇总进行中的任务；历史保留在传输面板里。
  const activeTransfers = Array.from(transferTasks.values()).filter(
    (t) => t.state === "running" || t.state === "queued",
  );
  const transferDisplay =
    activeTransfers.length > 0
      ? activeTransfers
          .slice(0, 3)
          .map((t) => `${t.name} ${summarizeTransfer(t)}`)
          .join(" | ") +
        (activeTransfers.length > 3 ? ` | +${activeTransfers.length - 3}` : "")
      : transferText;

  /** 从后端拉取完整任务列表，与事件流合并（历史任务在面板打开时也能看到）。 */
  const refreshTransfers = useCallback(async () => {
    try {
      const records = await api.listTransfers();
      setTransferTasks((cur) => mergeTransferRecords(cur, records));
    } catch (e) {
      pushToast("error", `读取传输列表失败：${String(e)}`);
    }
  }, [pushToast]);

  /** 传输面板操作：暂停/恢复/取消/重试/清空。恢复和重试可能长时间运行，不阻塞 UI。 */
  const handleTransferAction = useCallback(
    (action: TransferAction, id?: number) => {
      const report = (e: unknown) => pushToast("error", `传输操作失败：${String(e)}`);
      switch (action) {
        case "clear":
          void api
            .clearTransfers()
            .then(() => {
              setTransferTasks((cur) => {
                const next = new Map(cur);
                for (const [key, t] of next) {
                  if (t.state === "completed" || t.state === "failed" || t.state === "cancelled")
                    next.delete(key);
                }
                return next;
              });
            })
            .catch(report);
          break;
        case "pause":
          if (id != null) void api.pauseTransfer(id).catch(report);
          break;
        case "resume":
          if (id != null) void api.resumeTransfer(id).catch(report);
          break;
        case "cancel":
          if (id != null) void api.cancelTransfer(id).catch(report);
          break;
        case "retry":
          if (id != null) void api.retryTransfer(id).catch(report);
          break;
      }
    },
    [pushToast],
  );

  // 启动时同步一次后端任务列表：事件流只覆盖订阅之后的任务。
  useEffect(() => {
    void refreshTransfers();
  }, [refreshTransfers]);

  // ─── 应用级快捷键与命令面板 ───────────────────────────────────────────
  const cycleTab = useCallback((delta: number) => {
    const list = sessionsRef.current;
    if (list.length === 0) return;
    const idx = list.findIndex((s) => s.sid === activeSidRef.current);
    const next = list[(idx + delta + list.length) % list.length];
    if (!next) return;
    setActiveSid(next.sid);
    setView("workspace");
  }, []);

  const gotoTab = useCallback((n: number) => {
    const s = sessionsRef.current[n - 1];
    if (!s) return;
    setActiveSid(s.sid);
    setView("workspace");
  }, []);

  /** 打开本地终端；失败必须有反馈，不能因为 promise 未处理而“点了没反应”。 */
  const openLocalTerminal = useCallback(() => {
    void api
      .newLocalSession()
      .catch((e) => pushToast("error", `打开本地终端失败：${String(e)}`));
  }, [pushToast]);

  const clearAiTextForSid = useCallback((sid: number) => {
    // 记录当前已见的最大 requestId：下一轮请求的 id 必然更大，
    // 旧请求的迟到 token 因此不会再覆盖空白的新一轮。
    let latest = 0;
    const byReq = aiTimelineRef.current.get(sid);
    if (byReq) for (const id of byReq.keys()) if (id > latest) latest = id;
    aiMinRequestRef.current.set(sid, latest + 1);
    setAiTimelines((cur) => ({ ...cur, [sid]: [] }));
  }, []);

  // window 捕获阶段统一分发：命中且允许拦截时才阻止事件到达 xterm。
  // 终端内只拦截 inTerminal 档（Ctrl+Shift+T/D/K、Ctrl+Tab、Ctrl+1..9），
  // 其余组合（Ctrl+T/W/K、Alt+方向键）保留 shell 语义。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      // 设置页正在录制快捷键：所有按键交给录制器，不能触发退出/关闭等动作。
      if (document.documentElement.dataset.jshRecordingShortcut === "1") return;
      // Alt+F4 是系统窗口关闭键：WebView2 里它不一定能冒泡到窗口层，
      // 因此在应用层显式处理，并阻止 xterm/画布把它当普通按键消费。
      // 拆分窗口里 Alt+F4 只关闭该窗口（标签接回主窗口），不退出整个应用。
      if (e.altKey && e.key === "F4") {
        e.preventDefault();
        e.stopPropagation();
        if (detached) closeDetachedWindow();
        else void quitApplication();
        return;
      }
      if (e.defaultPrevented) return;
      const m = matchShortcut(e);
      // 退出是最高优先级：命令面板 / 设置 / 快捷键总览打开时、输入框或终端焦点下都生效。
      if (m?.id === "quit-app") {
        e.preventDefault();
        e.stopPropagation();
        void quitApplication();
        return;
      }
      // 全局屏蔽 WebView2 / 浏览器原生白色查找框（Ctrl+F），按焦点所在区域路由到内置查找：
      // 文件功能区内 → 聚焦文件查找框；工作区非终端处 → 打开当前终端搜索（纯文件会话路由到文件查找）。
      if (
        (e.ctrlKey || e.metaKey) &&
        !e.shiftKey &&
        !e.altKey &&
        e.key.toLowerCase() === "f"
      ) {
        const route = resolveCtrlFRoute(e.target, {
          view,
          overlayOpen: paletteOpen || settingsOpen || shortcutsOpen,
          activeSid: activeSidRef.current,
          activeSession:
            sessionsRef.current.find((s) => s.sid === activeSidRef.current) ?? null,
        });
        if (route === "passthrough") return;
        e.preventDefault();
        if (route === "file-search") {
          e.stopPropagation();
          window.dispatchEvent(new CustomEvent("jsh:file-search"));
        } else if (route === "term-search") {
          window.dispatchEvent(
            new CustomEvent("jsh:term-search", { detail: { sid: activeSidRef.current } }),
          );
        }
        return;
      }
      if (paletteOpen || settingsOpen || shortcutsOpen) return;
      const terminal = isTerminalLikeTarget(e.target);
      // 普通输入框（搜索框 / 对话框表单）优先；终端的隐藏 textarea 不在此列。
      if (isEditableTarget(e.target) && !terminal) return;
      if (!m) return;
      if (terminal && !m.inTerminal) return;
      e.preventDefault();
      e.stopPropagation();
      switch (m.id) {
        case "new-terminal":
          openLocalTerminal();
          break;
        case "close-tab":
          if (activeSidRef.current != null) closeSession(activeSidRef.current);
          break;
        case "undo-close":
          undoClose();
          break;
        case "cycle-tab":
          cycleTab(Number(m.arg) || 1);
          break;
        case "goto-tab":
          gotoTab(Number(m.arg));
          break;
        case "command-palette":
          setPaletteOpen(true);
          break;
        case "shortcuts-help":
          setShortcutsOpen(true);
          break;
        case "focus-pane":
          workspaceRef.current?.focusPaneDirection(
            m.arg as "left" | "right" | "up" | "down",
          );
          break;
        case "split-pane":
          workspaceRef.current?.splitActivePane(
            m.arg === "vertical" ? "vertical" : "horizontal",
          );
          break;
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [
    paletteOpen,
    settingsOpen,
    shortcutsOpen,
    closeSession,
    undoClose,
    cycleTab,
    gotoTab,
    openLocalTerminal,
    quitApplication,
    detached,
    closeDetachedWindow,
  ]);

  const paletteCommands = useMemo<PaletteCommand[]>(() => {
    const cmds: PaletteCommand[] = [];
    if (sessions.length > 0) {
      cmds.push({
        id: "new-terminal",
        title: "新建本地终端",
        group: "会话",
        hint: "Ctrl+T（终端外）",
        run: openLocalTerminal,
      });
      if (activeSid != null) {
        const act = sessions.find((s) => s.sid === activeSid);
        cmds.push({
          id: "close-tab",
          title: `关闭当前标签${act ? `：${act.name}` : ""}`,
          group: "会话",
          hint: "Ctrl+W（终端外）",
          run: () => closeSession(activeSid),
        });
        cmds.push({
          id: "reconnect",
          title: "重新连接当前会话",
          group: "会话",
          run: () => void reconnectSession(activeSid),
        });
        if (sessions.length > 1) {
          cmds.push({
            id: "close-others",
            title: "关闭其它标签",
            group: "会话",
            run: () =>
              sessions
                .filter((s) => s.sid !== activeSid)
                .forEach((s) => closeSession(s.sid)),
          });
        }
      }
      cmds.push({
        id: "undo-close",
        title: "撤销关闭标签",
        group: "会话",
        hint: "Ctrl+Shift+T",
        run: () => undoClose(),
      });
      sessions.forEach((s, i) =>
        cmds.push({
          id: `switch-${s.sid}`,
          title: `切换到会话：${s.name}`,
          group: "切换会话",
          hint: `${s.proto}${i < 9 ? ` · Ctrl+${i + 1}` : ""}`,
          run: () => {
            setActiveSid(s.sid);
            setView("workspace");
          },
        }),
      );
    }
    if (activeSid != null) {
      cmds.push(
        {
          id: "toggle-files",
          title: "开关文件工作区",
          group: "面板",
          run: () => workspaceRef.current?.toggleFiles(),
        },
        {
          id: "panel-monitor",
          title: "打开监控面板",
          group: "面板",
          run: () => workspaceRef.current?.setRightPanel("monitor"),
        },
        {
          id: "panel-ai",
          title: "打开 AI 助手",
          group: "面板",
          run: () => workspaceRef.current?.setRightPanel("ai"),
        },
        {
          id: "panel-forward",
          title: "打开端口转发面板",
          group: "面板",
          run: () => workspaceRef.current?.setRightPanel("forward"),
        },
        {
          id: "panel-close",
          title: "收起右侧面板",
          group: "面板",
          run: () => workspaceRef.current?.setRightPanel(null),
        },
        {
          id: "split-h",
          title: "水平拆分当前窗格（左右）",
          group: "分屏",
          hint: "Ctrl+Shift+D",
          run: () => workspaceRef.current?.splitActivePane("horizontal"),
        },
        {
          id: "split-v",
          title: "垂直拆分当前窗格（上下）",
          group: "分屏",
          run: () => workspaceRef.current?.splitActivePane("vertical"),
        },
        {
          id: "pane-reset",
          title: "重置为单窗格",
          group: "分屏",
          run: () => workspaceRef.current?.resetPanes(),
        },
      );
    }
    cmds.push(
      {
        id: "new-connection",
        title: "新建连接",
        group: "导航",
        run: () => {
          setView("connections");
          setCreateRequest((n) => n + 1);
        },
      },
      {
        id: "go-connections",
        title: "返回连接管理",
        group: "导航",
        run: () => setView("connections"),
      },
      {
        id: "go-workspace",
        title: "返回工作区",
        group: "导航",
        run: () => setView("workspace"),
      },
      {
        id: "open-settings",
        title: "打开设置",
        group: "导航",
        run: () => openSettings("ai"),
      },
      {
        id: "open-vault",
        title: "打开凭证保险库设置",
        group: "导航",
        run: () => openSettings("vault"),
      },
      {
        id: "open-terminal-settings",
        title: "打开终端设置（字体 / 行高 / 配色）",
        group: "导航",
        run: () => openSettings("terminal"),
      },
      {
        id: "open-appearance-settings",
        title: "打开外观设置（主题 / 界面缩放）",
        group: "导航",
        run: () => openSettings("appearance"),
      },
      {
        id: "shortcuts-help",
        title: "快捷键总览",
        group: "帮助",
        hint: "Ctrl+Shift+/",
        run: () => setShortcutsOpen(true),
      },
      {
        id: "quit-app",
        title: "退出应用",
        group: "应用",
        hint: "Ctrl+Shift+Q",
        run: () => void quitApplication(),
      },
    );
    return cmds;
  }, [
    sessions,
    activeSid,
    closeSession,
    reconnectSession,
    undoClose,
    openSettings,
    openLocalTerminal,
    quitApplication,
  ]);

  // 活动中心：单条/全部复制统一格式，便于贴到 issue 或日志里。
  const activityLine = (a: ActivityEntry) =>
    `[${new Date(a.at).toLocaleString()}] ${a.kind === "error" ? "ERROR" : "INFO"}${
      a.sid != null ? ` sid=${a.sid}` : ""
    } ${a.text}`;
  const copyActivities = () => {
    const text = activities.map(activityLine).join("\n");
    if (text) void navigator.clipboard.writeText(text).catch(() => {});
  };

  // 桌面端必须等凭证后端状态确定后才渲染主界面：
  // 否则首次启动的空窗期可绕过「必须设置主口令」的强制门禁。
  if (isTauri && (vault === null || vaultLoadError)) {
    return (
      <div className="fixed inset-0 grid place-items-center bg-bg text-txt2">
        <div className="animate-jsh-pop flex w-80 flex-col items-center gap-3 rounded-2xl border border-linehi/60 bg-panel/95 p-6 text-center shadow-2xl backdrop-blur">
          <span className="grid size-10 place-items-center rounded-xl bg-accentdim text-accent">
            <ShieldCheck className="size-5" />
          </span>
          {vaultLoadError ? (
            <>
              <div className="text-sm font-bold text-txt1">无法读取凭证后端状态</div>
              <div className="break-all text-2xs text-danger">{vaultLoadError}</div>
              <button
                onClick={() => void refreshVault().catch(() => {})}
                className="h-8 rounded-md bg-accent px-4 text-xs font-bold text-onaccent"
              >
                重试
              </button>
            </>
          ) : (
            <>
              <div className="text-sm font-bold text-txt1">正在检查凭证后端…</div>
              <div className="text-2xs text-txt3">请稍候，首次启动需要确认保险库状态。</div>
            </>
          )}
        </div>
      </div>
    );
  }

  return (
    <div className="flex h-full flex-col">
      <TitleBar onClose={detached ? undefined : requestMainClose} />
      {pendingConnect && view === "workspace" ? (
        <ConnectingWorkspace
          profile={pendingConnect}
          themeLight={isLightBackground(settings?.background)}
          onBack={cancelPendingConnect}
        />
      ) : activeSession || openingTab ? (
        <WorkspacePage
          ref={workspaceRef}
          view={view}
          opening={opening}
          openingTab={openingTab}
          onFocusOpening={focusOpening}
          onDuplicate={(s) => {
            const profile = profiles.find((p) => p.id === s.profileId);
            const track = profile?.protocol === "SSH" && !detached;
            if (track && !startPendingConnect(profile)) return;
            void api.connect(s.profileId).catch((e) => {
              if (track) failConnect(profile);
              pushToast("error", String(e));
            });
          }}
          onGoWorkspace={() => setView("workspace")}
          sessions={sessions}
          activeSid={activeSession?.sid ?? 0}
          onSwitch={(sid) => setActiveSid(sid)}
          onClose={closeSession}
          metrics={activeMetrics}
          cwd={activeSid != null ? cwdBySid[activeSid] ?? "~" : "~"}
          sftpKind={sftpKinds[activeSid ?? -1] ?? 0}
          fileEntries={fileEntries[activeSid ?? -1] ?? []}
          fileStatus={fileStatus}
          cwdBySid={cwdBySid}
          sftpKinds={sftpKinds}
          fileEntriesBySid={fileEntries}
          transferText={transferText}
          transferTasks={Array.from(transferTasks.values())}
          onTransferAction={handleTransferAction}
          onTransferRefresh={() => void refreshTransfers()}
          aiItems={aiTimelines[activeSid ?? -1] ?? []}
          aiBusy={aiBusy[activeSid ?? -1] ?? false}
          authReport={activeSid != null ? authBySid[activeSid] ?? "" : ""}
          terminalSettings={terminalSettings}
          onSilenceMultilinePaste={() => {
            setTerminalSettings((cur) => ({ ...cur, confirmMultilinePaste: false }));
            void api
              .getSettings()
              .then(async (cur) => {
                const next: AppSettings = {
                  ...cur,
                  terminal: { ...cur.terminal, confirmMultilinePaste: false },
                };
                await api.saveSettings(next);
                setSettings(next);
                setTerminalSettings(next.terminal);
              })
              .catch(() => {});
          }}
          onAiTextReset={clearAiTextForSid}
          onAiStarted={(sid) => {
            setAiBusy((cur) => (cur[sid] ? cur : { ...cur, [sid]: true }));
          }}
          onOpenSettings={() => openSettings("appearance")}
          onBackToConnections={() => setView("connections")}
          sessionErrors={sessionErrors}
          sessionStates={sessionStates}
          reconnecting={reconnecting}
          outputTabs={outputTabs}
          onReconnect={(sid) => void reconnectSession(sid)}
          onEditProfile={(profileId) => {
            setEditProfileId(profileId);
            setView("connections");
          }}
          onDismissSessionError={(sid) =>
            setSessionErrors((cur) => {
              if (!(sid in cur)) return cur;
              const next = { ...cur };
              delete next[sid];
              return next;
            })
          }
          detached={!!detached}
          onDetach={detachSession}
          onReattach={closeDetachedWindow}
          onTabDragEnd={(sid, sx, sy) => void handleTabDragEnd(sid, sx, sy)}
          onToast={pushToast}
          themeLight={isLightBackground(settings?.background)}
          onChangeTermTheme={(themeId) => {
            setTerminalSettings((cur) => ({ ...cur, theme: themeId }));
            void api
              .getSettings()
              .then(async (cur) => {
                const next: AppSettings = {
                  ...cur,
                  terminal: { ...cur.terminal, theme: themeId },
                };
                await api.saveSettings(next);
                setSettings(next);
                setTerminalSettings(next.terminal);
              })
              .catch(() => {});
          }}
        />
      ) : detached ? (
        <div className="grid flex-1 place-items-center text-txt2">
          <div className="flex w-80 flex-col items-center gap-3 rounded-2xl border border-linehi/60 bg-panel/95 p-6 text-center shadow-2xl backdrop-blur">
            <Mascot state="confused" tone={settings && isLightBackground(settings.background) ? "light" : "dark"} size={88} className="mx-auto" />
            <div className="text-sm font-bold text-txt1">会话已结束</div>
            <div className="text-xs leading-relaxed text-txt3">
              该会话已断开，可以关闭这个窗口。
            </div>
            <button
              onClick={closeDetachedWindow}
              className="h-8 rounded-lg bg-accent px-4 text-xs font-semibold text-onaccent"
            >
              关闭窗口
            </button>
          </div>
        </div>
      ) : null}
      {/* 首次打开程序发现新版本时展示顶部更新横幅，点击可查看更新内容并先下载后更新。 */}
      {!detached && updateInfo?.hasUpdate && !updateBannerDismissed && (
        <div className="mx-3 mt-2 flex shrink-0 items-center gap-2 rounded-xl border border-accent/40 bg-accentdim px-3 py-2 text-2xs text-txt1">
          <span className="grid size-6 shrink-0 place-items-center rounded-md bg-accent/20 text-accent">
            <Download className="size-3.5" />
          </span>
          <span className="min-w-0 flex-1 truncate">
            发现新版本 <strong className="text-accent">v{updateInfo.latestVersion}</strong>
            （当前 v{updateInfo.currentVersion}）— 可查看更新内容并完整下载后启动安装程序更新
          </span>
          <button
            type="button"
            onClick={() => setUpdateModalOpen(true)}
            className="shrink-0 rounded-md bg-accent px-2.5 py-1 font-semibold text-onaccent hover:brightness-110"
          >
            立即更新
          </button>
          <button
            type="button"
            onClick={() => setUpdateBannerDismissed(true)}
            className="grid size-6 shrink-0 place-items-center rounded-md text-txt3 hover:bg-raised hover:text-txt1"
            title="稍后提醒"
          >
            <X className="size-3.5" />
          </button>
        </div>
      )}
      {/* 凭证按需解密：日常不存在"已锁定"状态；仅在首次未设主口令时提示初始化。 */}
      {vault?.mode === "vault" && !vault.initialized && (
        <div className="mx-3 mt-2 flex shrink-0 items-center gap-2 rounded-xl border border-warn/40 bg-warn/10 px-3 py-2 text-2xs text-txt2">
          <span className="grid size-6 shrink-0 place-items-center rounded-md bg-warn/15 text-warn">
            <ShieldCheck className="size-3.5" />
          </span>
          <span className="flex-1">
            首次使用：请设置主口令以加密保存连接凭证（丢失无法恢复）。
          </span>
          <button
            onClick={() => openSettings("vault")}
            className="shrink-0 rounded border border-warn/50 px-2 py-1 font-semibold text-warn hover:bg-warn/10"
          >
            前往设置
          </button>
        </div>
      )}
      {!detached && (view === "connections" || (!activeSession && !pendingConnect && !openingTab)) && (
        <ConnectionsPage
          profiles={profiles}
          onRefresh={refreshProfiles}
          onToast={pushToast}
          onOpenSettings={() => openSettings("appearance")}
          editProfileId={editProfileId}
          onEditHandled={() => setEditProfileId(null)}
          createRequest={createRequest}
          onCreateHandled={() => setCreateRequest(0)}
          themeLight={!!settings && isLightBackground(settings.background)}
          onConnectStart={startPendingConnect}
          onConnectFail={failConnect}
        />
      )}

      {/* 状态栏 */}
      <div className="flex h-7 shrink-0 items-center gap-2.5 border-t border-line/70 bg-panel/70 px-3 text-2xs">
        <span
          className={`size-2 rounded-full ${
            connecting
              ? "bg-accent ring-2 ring-accent/20"
              : activeSession
                ? "bg-ok ring-2 ring-ok/20"
                : "bg-txt3"
          }`}
        />
        <span
          className={
            connecting
              ? "font-semibold text-accent"
              : activeSession
                ? "font-semibold text-ok"
                : "font-semibold text-txt2"
          }
        >
          {connecting
            ? `正在连接 ${connecting.name}…`
            : view === "connections" && sessions.length > 0
              ? `连接管理 · 后台 ${sessions.length} 个会话`
              : activeSession
                ? "已连接"
                : "就绪"}
        </span>
        <span className="h-3 w-px bg-line" />
        <span className="truncate font-mono text-txt3">
          {activeSid != null ? cwdBySid[activeSid] ?? "~" : "~"}
        </span>
        {activeSession && transferDisplay && (
          <>
            <span className="h-3 w-px bg-line" />
            <span className="max-w-[480px] truncate rounded bg-raised px-1.5 font-mono text-2xs text-warn" title={transferDisplay}>
              {transferDisplay}
            </span>
          </>
        )}
        <div className="flex-1" />
        {activities.length > 0 && (
          <>
            <button
              title="活动中心：错误 / 信息记录（可复制、清空）"
              className={`flex h-5 items-center gap-1 rounded-full border px-1.5 text-2xs transition ${
                activities.some((a) => a.kind === "error")
                  ? "border-danger/40 text-danger hover:bg-danger/10"
                  : "border-line/60 text-txt3 hover:bg-raised hover:text-txt1"
              }`}
              onClick={() => setActivityOpen((v) => !v)}
            >
              <AlertCircle className="size-3" />
              活动 {activities.length}
            </button>
            <span className="h-3 w-px bg-line" />
          </>
        )}
        <span className="font-mono text-txt3">
          会话 {sessions.length}{opening.length > 0 && ` · 连接中 ${opening.length}`}
        </span>
        <span className="h-3 w-px bg-line" />
        <button
          type="button"
          onClick={() => setUpdateModalOpen(true)}
          className={`flex items-center gap-1 rounded-full border px-2 py-0.5 text-2xs transition ${
            updateInfo?.hasUpdate
              ? "border-accent/50 bg-accentdim font-semibold text-accent hover:brightness-110"
              : "border-line/60 text-txt3 hover:border-accent/50 hover:text-txt1"
          }`}
          title={
            updateInfo?.hasUpdate
              ? `发现新版本 v${updateInfo.latestVersion}，点击查看更新内容并更新`
              : "检查软件更新"
          }
        >
          <Download className="size-2.5" />
          {updateInfo?.hasUpdate ? `更新 v${updateInfo.latestVersion}` : "检查更新"}
        </button>
        <span className="rounded-full border border-line/60 px-1.5 py-0.5 text-2xs text-txt3">
          v{__APP_VERSION__} · {isTauri ? "Tauri" : "浏览器预览"}
        </span>
      </div>

      {/* 无边框窗口的边缘缩放热区（主窗口与拆分窗口共用）。 */}
      <ResizeHandles />

      {/* Toasts：右下角、状态栏之上，避免遮挡 TopBar 右上角的设置按钮；
          限制最大高度，多条堆叠时可在容器内滚动，不溢出窗口。 */}
      <div className="pointer-events-none fixed bottom-10 right-7 z-50 flex max-h-[calc(100vh-5.5rem)] w-96 max-w-[calc(100vw-2rem)] flex-col gap-2 overflow-y-auto">
        {toasts.map((t) => (
          <div
            key={t.id}
            className={`animate-jsh-toast pointer-events-auto flex items-start gap-2.5 rounded-xl border px-3.5 py-2.5 text-xs shadow-2xl backdrop-blur ${
              t.kind === "error"
                ? "border-danger/40 bg-panel/95 text-txt1"
                : "border-linehi/60 bg-panel/95 text-txt2"
            }`}
          >
            {t.kind === "error" ? (
              <AlertCircle className="mt-0.5 size-3.5 shrink-0 text-danger" />
            ) : (
              <Info className="mt-0.5 size-3.5 shrink-0 text-accent" />
            )}
            <span className="flex-1 break-all leading-relaxed">{t.text}</span>
            {t.action && (
              <button
                className="shrink-0 rounded border border-accent/40 px-1.5 py-0.5 text-2xs font-semibold text-accent hover:bg-accentdim"
                onClick={() => {
                  t.action?.onClick();
                  setToasts((x) => x.filter((y) => y.id !== t.id));
                }}
              >
                {t.action.label}
              </button>
            )}
            <button
              className="text-txt3 hover:text-txt1"
              onClick={() => setToasts((x) => x.filter((y) => y.id !== t.id))}
            >
              <X className="size-3.5" />
            </button>
          </div>
        ))}
      </div>

      {/* 活动中心：错误/信息长期保留，不随 toast 消失。 */}
      {activityOpen && (
        <div className="fixed bottom-9 right-3 z-[85] flex max-h-[50vh] w-[560px] flex-col overflow-hidden rounded-xl border border-linehi/70 bg-panel/95 shadow-2xl backdrop-blur">
          <div className="flex h-9 shrink-0 items-center gap-2 border-b border-line/70 px-3">
            <AlertCircle className="size-3.5 text-accent" />
            <span className="text-xs font-semibold">活动中心</span>
            <span className="rounded bg-raised px-1.5 py-0.5 text-2xs text-txt3">
              {activities.length}
            </span>
            <div className="flex-1" />
            <button
              className="rounded px-1.5 py-0.5 text-2xs text-txt2 hover:bg-raised hover:text-accent disabled:opacity-40"
              disabled={activities.length === 0}
              onClick={copyActivities}
            >
              复制全部
            </button>
            <button
              className="rounded px-1.5 py-0.5 text-2xs text-txt2 hover:bg-raised hover:text-danger disabled:opacity-40"
              disabled={activities.length === 0}
              onClick={() => setActivities([])}
            >
              清空
            </button>
            <button
              className="grid size-6 place-items-center rounded text-txt3 hover:bg-raised hover:text-txt1"
              onClick={() => setActivityOpen(false)}
            >
              <X className="size-3.5" />
            </button>
          </div>
          <div className="min-h-0 flex-1 overflow-y-auto p-1.5">
            {activities.length === 0 ? (
              <div className="flex flex-col items-center gap-1 px-3 py-6 text-center text-2xs text-txt3">
                <Mascot
                  state="busy"
                  tone={settings && isLightBackground(settings.background) ? "light" : "dark"}
                  size={64}
                />
                暂无活动记录
              </div>
            ) : (
              activities.map((a) => (
                <div
                  key={a.id}
                  className="group flex items-start gap-2 rounded-lg px-2 py-1.5 hover:bg-raised/60"
                >
                  {a.kind === "error" ? (
                    <AlertCircle className="mt-0.5 size-3 shrink-0 text-danger" />
                  ) : (
                    <Info className="mt-0.5 size-3 shrink-0 text-accent" />
                  )}
                  <span className="shrink-0 font-mono text-2xs leading-5 text-txt3">
                    {new Date(a.at).toLocaleTimeString()}
                  </span>
                  {a.sid != null && (
                    <span className="shrink-0 rounded bg-raised px-1 font-mono text-2xs leading-5 text-txt3">
                      #{a.sid}
                    </span>
                  )}
                  <span className="min-w-0 flex-1 break-all text-2xs leading-relaxed text-txt2">
                    {a.text}
                  </span>
                  <button
                    className="shrink-0 text-txt3 opacity-0 transition hover:text-accent group-hover:opacity-100"
                    title="复制这条"
                    onClick={() =>
                      void navigator.clipboard.writeText(activityLine(a)).catch(() => {})
                    }
                  >
                    <Copy className="size-3" />
                  </button>
                </div>
              ))
            )}
          </div>
        </div>
      )}

      <CommandPalette
        open={paletteOpen}
        commands={paletteCommands}
        onClose={() => setPaletteOpen(false)}
      />

      {shortcutsOpen && <ShortcutHelp onClose={() => setShortcutsOpen(false)} />}

      {vault?.mode === "vault" && !vault.initialized && (
        <VaultSetupDialog
          onDone={async () => {
            // 后端已初始化成功；先乐观更新，避免状态刷新失败时弹框死循环。
            setVault({ mode: "vault", initialized: true, unlocked: true });
            setVaultLoadError(null);
            await refreshVault().catch(() => {});
          }}
          onToast={pushToast}
          themeLight={!!settings && isLightBackground(settings.background)}
        />
      )}

      {settingsOpen && !settings && (
        <div className="fixed inset-0 z-40 grid place-items-center jsh-overlay text-xs text-txt2">
          <div className="flex max-w-md flex-col items-center gap-2 text-center">
            <span>正在读取设置…</span>
            {settingsError && (
              <>
                <span className="break-all text-danger">{settingsError}</span>
                {/* 读取失败不能把界面锁死：允许重试或直接关闭。 */}
                <div className="flex gap-2 pt-1">
                  <button
                    className="h-7 rounded-md border border-line bg-raised px-3 text-xs text-txt2 hover:border-accent hover:text-accent"
                    onClick={() => {
                      setSettingsError("");
                      void loadSettings().catch(() => {});
                    }}
                  >
                    重试
                  </button>
                  <button
                    className="h-7 rounded-md border border-line bg-raised px-3 text-xs text-txt2 hover:text-txt1"
                    onClick={() => setSettingsOpen(false)}
                  >
                    关闭
                  </button>
                </div>
              </>
            )}
          </div>
        </div>
      )}
      {updateModalOpen && (
        <UpdateModal
          initialResult={updateInfo}
          onResult={(res) => setUpdateInfo(res)}
          onClose={() => setUpdateModalOpen(false)}
        />
      )}
      {settingsOpen && settings && (
        <SettingsDialog
          initial={settings}
          initialTab={settingsTab}
          onClose={() => {
            setSettingsOpen(false);
            void refreshVault().catch(() => {});
            restoreFocus(settingsTriggerRef.current);
          }}
          onSaved={(s) => {
            setSettings(s);
            setTerminalSettings(s.terminal);
            applyAccent(s.accent);
            applyBackground(s.background);
            void applyUiScale(s.uiScale);
            applyUiFontSize(s.uiFontSize);
            applyUiDensity(s.uiDensity);
            setSettingsOpen(false);
            void refreshVault().catch(() => {});
            restoreFocus(settingsTriggerRef.current);
          }}
          onToast={pushToast}
        />
      )}
      {closePromptOpen && (
        <div className="fixed inset-0 z-[95] grid place-items-center jsh-overlay">
          <div className="animate-jsh-pop jsh-glass-card w-[min(400px,calc(100vw-24px))] rounded-2xl border border-linehi/70 bg-panel/95 p-5 backdrop-blur-md">
            <div className="text-sm font-bold text-txt1">关闭 JokerShell</div>
            <div className="mt-2 text-xs leading-relaxed text-txt2">
              选择将窗口最小化到系统托盘（保持后台 SSH / RDP / SMB 会话不断开），或直接退出整个应用。
            </div>
            <label className="mt-3.5 flex cursor-pointer items-center gap-2 text-2xs text-txt3">
              <input
                type="checkbox"
                className="accent-accent"
                checked={closeRemember}
                onChange={(e) => setCloseRemember(e.target.checked)}
              />
              记住我的选择（可在「设置 → 界面 → 快捷键总览」随时修改）
            </label>
            <div className="mt-4 flex items-center justify-end gap-2">
              <button
                type="button"
                onClick={() => setClosePromptOpen(false)}
                className="h-8 rounded-lg border border-line/80 bg-raised/60 px-3 text-xs text-txt2 transition hover:border-linehi hover:text-txt1"
              >
                取消
              </button>
              <button
                type="button"
                onClick={() => confirmCloseAction("quit")}
                className="h-8 rounded-lg border border-danger/40 bg-danger/12 px-3 text-xs font-semibold text-danger transition hover:bg-danger/20"
              >
                直接退出
              </button>
              <button
                type="button"
                onClick={() => confirmCloseAction("tray")}
                className="h-8 rounded-lg bg-accent px-3.5 text-xs font-semibold text-onaccent transition hover:opacity-90"
              >
                最小化到托盘
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

