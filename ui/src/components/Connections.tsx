import { useEffect, useMemo, useRef, useState, type ChangeEvent } from "react";
import {
  AlertTriangle,
  ArrowDown,
  ArrowUp,
  ArrowUpDown,
  Bolt,
  ChevronDown,
  ChevronRight,
  CircleHelp,
  Copy,
  Ellipsis,
  Eye,
  EyeOff,
  FileKey2,
  Folder,
  FolderOpen,
  FolderPlus,
  Grid2X2,
  KeyRound,
  Loader2,
  LockKeyhole,
  Network,
  Pencil,
  Plug,
  Plus,
  Rows3,
  Rows4,
  Save,
  Shield,
  Star,
  Trash2,
  X,
} from "lucide-react";
import { BrandIcon } from "../lib/brandIcon";
import SettingsButton from "./SettingsButton";
import TopBar from "./TopBar";
import PromptDialog, { type PromptRequest } from "./PromptDialog";
import {
  CONNECTION_GROUP_SEL_KEY,
  DEFAULT_GROUP_SEL,
  flattenVisibleConnections,
  nextFocusConnectionId,
  parseStoredGroupSel,
  resolveCreateGroup,
  resolveGroupSelAfterCreate,
} from "../lib/connectionsUi";
import { ContextMenu, type ContextMenuEntry } from "./ContextMenu";
import {
  api,
  normalizeGroup,
  readLocalGroups,
  writeLocalGroups,
  type JumpCandidate,
  type JumpHostInput,
  type NewConnection,
  type Profile,
  type SerialConfig,
  type AgentIdentity,
} from "../lib/bridge";
import { buildGroupChoices } from "../lib/groupPicker";
import { protoIconMeta } from "../lib/protoIcon";
import { OsIcon } from "../lib/osIcon";
import AppLogo from "../lib/appLogo";
import Mascot from "../lib/mascot";

type Toast = (kind: "error" | "info", text: string) => void;
type ListDensity = "comfortable" | "compact";
type SortMode = "name" | "protocol" | "recent";

/** 右键菜单目标：连接卡片 / 独立分组 / 列表空白区域。 */
type CtxTarget =
  | { kind: "profile"; p: Profile }
  | { kind: "group"; name: string }
  | { kind: "blank" };
/** page 是菜单内的二级页（移动到分组 / 复制到分组），避免再实现一层浮动子菜单。 */
type CtxMenuState = {
  x: number;
  y: number;
  target: CtxTarget;
  page: "main" | "move" | "copy";
};

const DENSITY_KEY = "jokershell.connections.density.v1";

function readDensity(): ListDensity {
  try {
    return localStorage.getItem(DENSITY_KEY) === "compact" ? "compact" : "comfortable";
  } catch {
    return "comfortable";
  }
}

/** 协议分区标题（顺序即页面展示顺序）。 */
const PROTO_ORDER = ["SSH", "RDP", "VNC", "TELNET", "FTP", "SMB", "SERIAL", "LOCAL"];
const PROTO_LABELS: Record<string, string> = {
  SSH: "SSH",
  RDP: "RDP",
  VNC: "VNC",
  TELNET: "Telnet",
  FTP: "FTP",
  SMB: "SMB",
  SERIAL: "串口/Serial",
  LOCAL: "LOCAL",
};

export default function ConnectionsPage({
  profiles,
  onRefresh,
  onToast,
  onOpenSettings,
  editProfileId,
  onEditHandled,
  createRequest,
  onCreateHandled,
  themeLight = false,
  onConnectStart,
  onConnectFail,
}: {
  profiles: Profile[];
  onRefresh: () => Promise<void>;
  onToast: Toast;
  onOpenSettings: () => void;
  /** 点击连接后立即回调（App 立即打开连接中工作区，防止重复点击）。 */
  onConnectStart?: (profile: Profile) => boolean;
  /** 只结束本次请求对应的等待状态。 */
  onConnectFail?: (profile: Profile) => void;
  /** 外部请求编辑某个连接（会话错误横幅 / 命令面板）；消费后调用 onEditHandled。 */
  editProfileId?: string | null;
  onEditHandled?: () => void;
  /** 递增序号：变化时打开「新建连接」对话框（命令面板）。 */
  createRequest?: number;
  /** 已处理新建请求：调用方应把序号清零，避免重挂载后重复打开。 */
  onCreateHandled?: () => void;
  /** 当前背景是否为浅色：决定吉祥物用深色还是浅色版本。 */
  themeLight?: boolean;
}) {
  const [search, setSearch] = useState("");
  // 内置视图用 "all"/"fav"/"recent"；自定义分组用 `g:<name>` 避免与保留字冲突。
  // 记忆上次所选分组：ConnectionsPage 进入工作区时会卸载，返回主页面/重启后需恢复。
  const [groupSel, setGroupSel] = useState(() => {
    try {
      return parseStoredGroupSel(localStorage.getItem(CONNECTION_GROUP_SEL_KEY));
    } catch {
      return DEFAULT_GROUP_SEL;
    }
  });
  useEffect(() => {
    try {
      localStorage.setItem(CONNECTION_GROUP_SEL_KEY, groupSel);
    } catch {
      // 隐私模式 / 存储不可用时只影响记忆，不影响当前列表。
    }
  }, [groupSel]);
  const [protoTab, setProtoTab] = useState(0); // 0 全部 1 SSH 2 RDP 3 VNC 4 Telnet 5 FTP 6 SMB 7 串口
  const [showDialog, setShowDialog] = useState(false);
  // 新建连接时默认选中的协议（跟随当前筛选分类）。
  const [createKind, setCreateKind] = useState(0);
  // 编辑中的连接：null 表示新建。点击连接卡片主体或「编辑」按钮进入编辑模式。
  const [editing, setEditing] = useState<Profile | null>(null);
  const openCreate = (group?: string | null) => {
    setEditing(null);
    // 协议筛选 1..7 与表单 kind 0..6 一一对应；「全部」用默认 SSH。
    setCreateKind(protoTab > 0 ? protoTab - 1 : 0);
    // 未显式指定分组时沿用当前选中的自定义分组（如选中新分组后点「新建连接」），
    // 否则保存后连接不在当前分组视图中，看起来像“消失”了。
    setCreateGroup(resolveCreateGroup(group, groupSel));
    setShowDialog(true);
  };
  const openEdit = (p: Profile) => {
    setEditing(p);
    setShowDialog(true);
  };
  const closeDialog = () => {
    setShowDialog(false);
    setEditing(null);
    setCreateGroup(null);
  };

  // 外部请求编辑（会话错误横幅 / 命令面板）：profiles 尚未加载时等待，
  // 处理成功后通知调用方清空请求，避免重复打开。
  const editHandledRef = useRef<string | null>(null);
  useEffect(() => {
    if (!editProfileId) {
      editHandledRef.current = null;
      return;
    }
    if (editHandledRef.current === editProfileId) return;
    const p = profiles.find((x) => x.id === editProfileId);
    if (!p) return;
    editHandledRef.current = editProfileId;
    openEdit(p);
    onEditHandled?.();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [editProfileId, profiles, onEditHandled]);

  // 命令面板「新建连接」：序号递增即打开新建框（初始值不触发）。
  const createHandledRef = useRef(0);
  useEffect(() => {
    if (!createRequest) {
      // 请求被清空：重置已处理序号，下一次（又从 1 开始计数）才能再次打开。
      createHandledRef.current = 0;
      return;
    }
    if (createRequest === createHandledRef.current) return;
    createHandledRef.current = createRequest;
    openCreate();
    onCreateHandled?.();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [createRequest, onCreateHandled]);
  const [armedId, setArmedId] = useState("");
  const [customGroups, setCustomGroups] = useState<string[]>(() => readLocalGroups());
  // 导入/导出 + 工作区统一收进「更多」菜单。
  const fileInputRef = useRef<HTMLInputElement>(null);
  const moreRef = useRef<HTMLDivElement>(null);
  const [moreOpen, setMoreOpen] = useState(false);
  const [workspaces, setWorkspaces] = useState<string[]>([]);
  // 列表密度持久化；排序只在当前页面会话内保留。
  const [density, setDensity] = useState<ListDensity>(() => readDensity());
  const [sortMode, setSortMode] = useState<SortMode>("protocol");
  const [focusId, setFocusId] = useState("");
  // 主题化文本输入弹框：取代原生 window.prompt（工作区 / 分组 / 设置分组）。
  const [promptCfg, setPromptCfg] = useState<PromptRequest | null>(null);
  // 应用内确认框：取代原生 window.confirm（删除分组 / 导入模式选择）。
  const [confirmReq, setConfirmReq] = useState<ConfirmRequest | null>(null);
  // 右键菜单（连接 / 分组 / 空白）与「在此分组新建连接」的预填分组。
  const [ctxMenu, setCtxMenu] = useState<CtxMenuState | null>(null);
  const [createGroup, setCreateGroup] = useState<string | null>(null);

  /** 合并后端分组（有连接的）与 localStorage 分组（含空分组），去重并规范化。 */
  const loadGroups = async () => {
    try {
      const backend = await api.listGroups();
      setCustomGroups(
        Array.from(
          new Set(
            [...backend, ...readLocalGroups()]
              .map(normalizeGroup)
              .filter((g): g is string => !!g),
          ),
        ),
      );
    } catch {
      setCustomGroups(readLocalGroups());
    }
  };

  /** 导出连接：后端导出不含明文密码，前端用 Blob 下载为 JSON。 */
  const handleExport = async () => {
    try {
      const json = await api.exportProfiles();
      const blob = new Blob([json], { type: "application/json" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `jokershell-profiles-${new Date().toISOString().slice(0, 10)}.json`;
      a.click();
      URL.revokeObjectURL(url);
      onToast("info", "连接已导出为 JSON");
    } catch (e) {
      onToast("error", String(e));
    }
  };

  /** 导入连接：确认框决定 merge / replace，导入后刷新列表与分组。 */
  const handleImport = async (e: ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    e.target.value = ""; // 允许重复选择同一文件
    if (!file) return;
    let text: string;
    try {
      text = await file.text();
    } catch (err) {
      onToast("error", String(err));
      return;
    }
    setConfirmReq({
      title: "导入连接",
      message:
        "请选择导入方式：\n\n替换现有：清空后导入，原有连接不可恢复。\n合并到现有：保留现有连接，仅导入 ID 不冲突的连接。",
      actions: [
        {
          label: "替换现有",
          danger: true,
          run: () => runImport(text, "replace"),
        },
        { label: "合并到现有", run: () => runImport(text, "merge") },
      ],
    });
  };

  /** 真正执行导入；模式由应用内确认框决定。 */
  const runImport = async (text: string, mode: "merge" | "replace") => {
    try {
      const n = await api.importProfiles(text, mode);
      onToast("info", `已导入 ${n} 条连接`);
      await Promise.all([onRefresh(), loadGroups()]);
    } catch (err) {
      onToast("error", String(err));
    }
  };

  const toggleMore = async () => {
    const next = !moreOpen;
    setMoreOpen(next);
    if (!next) return;
    try {
      setWorkspaces(await api.listWorkspaces());
    } catch (e) {
      onToast("error", String(e));
    }
  };

  const handleSaveWorkspace = () => {
    setPromptCfg({
      title: "保存工作区",
      message: "保存当前标签布局，之后可从「工作区」菜单一键恢复。",
      label: "工作区名称",
      placeholder: "例如：开发环境",
      confirmText: "保存",
      onConfirm: async (raw) => {
        const name = raw.trim();
        if (!name) return;
        try {
          await api.saveWorkspace(name);
          onToast("info", `已保存工作区：${name}`);
          setWorkspaces(await api.listWorkspaces());
        } catch (e) {
          onToast("error", String(e));
        }
      },
    });
  };

  const handleLoadWorkspace = async (name: string) => {
    try {
      await api.loadWorkspace(name);
      setMoreOpen(false);
      onToast("info", "布局已恢复，请重新连接会话");
    } catch (e) {
      onToast("error", String(e));
    }
  };

  useEffect(() => {
    void loadGroups();
    // 仅首次挂载读取；后续分组增删改由下方 handlers 自行刷新。
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    try {
      localStorage.setItem(DENSITY_KEY, density);
    } catch {
      // 隐私模式 / 存储不可用时只影响记忆，不影响当前列表。
    }
  }, [density]);

  // 「更多」菜单点击外部关闭，避免浮层常驻。
  useEffect(() => {
    if (!moreOpen) return;
    const onDown = (e: MouseEvent) => {
      if (!moreRef.current?.contains(e.target as Node)) setMoreOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [moreOpen]);

  const counts = useMemo(
    () => [
      profiles.length,
      profiles.filter((p) => p.fav).length,
      profiles.filter((p) => p.recent).length,
    ],
    [profiles],
  );

  const builtinGroups = [
    { key: "all", name: "全部连接", icon: Grid2X2, count: counts[0] },
    { key: "fav", name: "收藏", icon: Star, count: counts[1] },
    { key: "recent", name: "最近连接", icon: Bolt, count: counts[2] },
  ];

  // 分组 + 搜索先过滤；协议计数基于它，切换协议不会让数字跳成 0。
  const baseFiltered = useMemo(() => {
    const q = search.trim().toLowerCase();
    const customName = groupSel.startsWith("g:") ? groupSel.slice(2) : "";
    return profiles.filter((p) => {
      if (groupSel === "fav" && !p.fav) return false;
      if (groupSel === "recent" && !p.recent) return false;
      if (customName && p.group !== customName) return false;
      if (
        q &&
        !`${p.name} ${p.address} ${p.username} ${p.group ?? ""}`
          .toLowerCase()
          .includes(q)
      )
        return false;
      return true;
    });
  }, [profiles, search, groupSel]);

  const protoCounts = useMemo(() => {
    const map = new Map<string, number>();
    for (const p of baseFiltered) {
      const proto = (p.protocol || "LOCAL").toUpperCase();
      const key = proto === "SMB2" ? "SMB" : proto;
      map.set(key, (map.get(key) ?? 0) + 1);
    }
    return map;
  }, [baseFiltered]);

  const filtered = useMemo(() => {
    const want = ["", "SSH", "RDP", "VNC", "TELNET", "FTP", "SMB", "SERIAL"][protoTab];
    const list = baseFiltered.filter((p) => {
      if (!want) return true;
      const proto = p.protocol.toUpperCase();
      // 兼容后端可能返回 SMB2 的写法。
      return proto === want || (want === "SMB" && proto === "SMB2");
    });
    return [...list].sort((a, b) => {
      if (sortMode === "recent") {
        const diff = (b.lastUsed ?? 0) - (a.lastUsed ?? 0);
        if (diff !== 0) return diff;
      } else if (sortMode === "protocol") {
        const diff = a.protocol.localeCompare(b.protocol);
        if (diff !== 0) return diff;
      }
      return a.name.localeCompare(b.name, "zh-CN");
    });
  }, [baseFiltered, protoTab, sortMode]);

  // 「全部连接」默认按协议分区；用户选择名称 / 最近排序时改用扁平列表，排序结果才直观。
  const grouped = groupSel === "all" && sortMode === "protocol";
  const sections = useMemo(() => {
    const buckets = new Map<string, Profile[]>();
    for (const p of filtered) {
      const key = (p.protocol || "LOCAL").toUpperCase();
      const arr = buckets.get(key) ?? [];
      arr.push(p);
      buckets.set(key, arr);
    }
    const known = PROTO_ORDER.filter((k) => buckets.has(k)).map((k) => ({
      proto: k,
      items: buckets.get(k)!,
    }));
    const extra = Array.from(buckets.keys())
      .filter((k) => !PROTO_ORDER.includes(k))
      .map((k) => ({ proto: k, items: buckets.get(k)! }));
    return [...known, ...extra];
  }, [filtered]);

  // ─── 独立分组管理 ────────────────────────────────────────────────────
  // 后端没有"创建空分组"命令：空分组只存在于前端 localStorage；
  // 有连接的分组由 set_profile_group 打标签后自动出现在 list_groups 中。

  const handleNewGroup = () => {
    setPromptCfg({
      title: "新建分组",
      message: "分组名 1-40 字符；若分组已存在，将直接切换到该分组。",
      label: "分组名称",
      placeholder: "例如：生产环境",
      confirmText: "新建",
      validate: (v) => {
        const n = normalizeGroup(v);
        if (!n) return "分组名不能为空";
        if (v.trim().length > 40) return "分组名不能超过 40 字符";
        return null;
      },
      onConfirm: (raw) => {
        const name = normalizeGroup(raw);
        if (!name) return;
        if (customGroups.includes(name)) {
          onToast("info", `分组「${name}」已存在`);
          setGroupSel(`g:${name}`);
          return;
        }
        const next = [...customGroups, name];
        setCustomGroups(next);
        writeLocalGroups(next);
        setGroupSel(`g:${name}`);
        onToast("info", `已新建分组：${name}`);
      },
    });
  };

  const handleRenameGroup = (oldName: string) => {
    setPromptCfg({
      title: "重命名分组",
      message: "该分组下的连接会同步移动到新分组。",
      label: "新分组名",
      defaultValue: oldName,
      confirmText: "重命名",
      validate: (v) => {
        const n = normalizeGroup(v);
        if (!n) return "分组名不能为空";
        if (v.trim().length > 40) return "分组名不能超过 40 字符";
        if (n === oldName) return "名称未变化";
        if (customGroups.includes(n)) return `分组「${n}」已存在`;
        return null;
      },
      onConfirm: async (raw) => {
        const name = normalizeGroup(raw);
        if (!name || name === oldName) return;
        try {
          for (const p of profiles.filter((x) => x.group === oldName)) {
            await api.setProfileGroup(p.id, name);
          }
          const next = customGroups.map((g) => (g === oldName ? name : g));
          setCustomGroups(next);
          writeLocalGroups(next);
          if (groupSel === `g:${oldName}`) setGroupSel(`g:${name}`);
          await Promise.all([onRefresh(), loadGroups()]);
          onToast("info", `已重命名分组：${oldName} → ${name}`);
        } catch (e) {
          onToast("error", String(e));
        }
      },
    });
  };

  const handleDeleteGroup = (name: string) => {
    setConfirmReq({
      title: "删除分组",
      message: `删除分组「${name}」？该分组下的连接会保留，但会被清除分组标记。`,
      actions: [
        { label: "删除分组", danger: true, run: () => doDeleteGroup(name) },
      ],
    });
  };

  const doDeleteGroup = async (name: string) => {
    try {
      for (const p of profiles.filter((x) => x.group === name)) {
        await api.setProfileGroup(p.id, null);
      }
      const next = customGroups.filter((g) => g !== name);
      setCustomGroups(next);
      writeLocalGroups(next);
      if (groupSel === `g:${name}`) setGroupSel("all");
      await Promise.all([onRefresh(), loadGroups()]);
      onToast("info", `已删除分组：${name}`);
    } catch (e) {
      onToast("error", String(e));
    }
  };

  /** 卡片「设置分组」：点选已有分组，或输入新分组名；留空清除分组。 */
  const handleSetGroup = (p: Profile) => {
    setPromptCfg({
      title: "设置分组",
      message: "选择已有分组，或在下方输入新分组名；留空则清除该连接的分组标记。",
      choices: buildGroupChoices(customGroups, p.group, "不分组（清除分组）"),
      choicesLabel: "选择已有分组",
      label: `「${p.name}」的分组`,
      defaultValue: p.group ?? "",
      placeholder: "输入新分组名（留空清除）",
      confirmText: "保存",
      allowEmpty: true,
      emptyHint: "留空则清除该连接的分组标记",
      onConfirm: async (input) => {
        const raw = input.trim();
        let name: string | null;
        if (!raw) {
          name = null;
        } else if (/^\d+$/.test(raw)) {
          name = customGroups[Number(raw) - 1] ?? null;
          if (!name) {
            onToast("error", "分组序号无效");
            return;
          }
        } else {
          name = raw;
        }
        const normalized = normalizeGroup(name);
        try {
          await api.setProfileGroup(p.id, normalized);
          if (normalized && !customGroups.includes(normalized)) {
            const next = [...customGroups, normalized];
            setCustomGroups(next);
            writeLocalGroups(next);
          }
          await Promise.all([onRefresh(), loadGroups()]);
          onToast(
            "info",
            normalized
              ? `已将「${p.name}」移入分组：${normalized}`
              : `已清除「${p.name}」的分组`,
          );
        } catch (e) {
          onToast("error", String(e));
        }
      },
    });
  };

  const connectingRef = useRef(false);
  const handleConnect = async (p: Profile) => {
    if (connectingRef.current) return;
    if (onConnectStart?.(p) === false) return;
    connectingRef.current = true;
    try {
      await api.connect(p.id);
    } catch (e) {
      connectingRef.current = false;
      onConnectFail?.(p);
      onToast("error", String(e));
    }
  };

  // ─── 右键菜单动作 ───────────────────────────────────────────────────
  // 输入框里的「序号或分组名」→ 真实分组名；undefined 表示序号无效（已提示）。
  const resolveGroupInput = (input: string): string | null | undefined => {
    const raw = input.trim();
    if (!raw) return null;
    if (/^\d+$/.test(raw)) {
      const name = customGroups[Number(raw) - 1];
      if (!name) {
        onToast("error", "分组序号无效");
        return undefined;
      }
      return name;
    }
    return normalizeGroup(raw);
  };

  /** 收藏 / 取消收藏。 */
  const handleToggleFav = async (p: Profile) => {
    try {
      const fav = await api.toggleFav(p.id);
      await onRefresh();
      onToast("info", fav ? `已收藏「${p.name}」` : `已取消收藏「${p.name}」`);
    } catch (e) {
      onToast("error", String(e));
    }
  };

  /**
   * 复制连接：后端在保险库内复制凭证并分配新 id。
   * group 省略（undefined）时沿用原分组；null/"" 表示不分组。
   */
  const handleDuplicate = async (p: Profile, group?: string | null) => {
    try {
      const copy = await api.duplicateProfile(p.id, group);
      await Promise.all([onRefresh(), loadGroups()]);
      onToast("info", `已复制连接：${copy.name}`);
    } catch (e) {
      onToast("error", String(e));
    }
  };

  /** 移动分组（写库 + 刷新分组树）。 */
  const handleGroupChange = async (p: Profile, group: string | null, verb: string) => {
    try {
      await api.setProfileGroup(p.id, group);
      if (group && !customGroups.includes(group)) {
        const next = [...customGroups, group];
        setCustomGroups(next);
        writeLocalGroups(next);
      }
      await Promise.all([onRefresh(), loadGroups()]);
      onToast("info", group ? `已${verb}「${p.name}」到分组：${group}` : `已清除「${p.name}」的分组`);
    } catch (e) {
      onToast("error", String(e));
    }
  };

  /** 删除连接：必须二次确认，凭证随后端删除一并清理。 */
  const handleDeleteProfile = (p: Profile) => {
    setConfirmReq({
      title: "删除连接",
      message: `删除连接「${p.name}」（${p.protocol} ${p.address}）？\n\n该操作不可恢复，保存的凭证也会一并删除。`,
      actions: [
        {
          label: "删除连接",
          danger: true,
          run: async () => {
            await api.deleteProfile(p.id);
            await onRefresh();
            onToast("info", `已删除连接：${p.name}`);
          },
        },
      ],
    });
  };

  /** 输入分组名的弹框（移动到分组 / 复制到分组页的兜底入口）。 */
  const promptGroup = (p: Profile, mode: "move" | "copy") => {
    setPromptCfg({
      title: mode === "move" ? "移动到分组" : "复制到分组",
      message: "选择已有分组，或在下方输入新分组名；留空表示不分组。",
      choices: buildGroupChoices(
        customGroups,
        p.group,
        mode === "move" ? "不分组（清除分组）" : "不分组（副本不分组）",
      ),
      choicesLabel: "选择已有分组",
      label: `「${p.name}」的目标分组`,
      defaultValue: p.group ?? "",
      placeholder: "输入新分组名（留空不分组）",
      confirmText: mode === "move" ? "移动" : "复制",
      allowEmpty: true,
      emptyHint:
        mode === "move" ? "留空则清除该连接的分组标记" : "留空则副本不分组",
      onConfirm: async (input) => {
        const name = resolveGroupInput(input);
        if (name === undefined) return;
        if (mode === "move") await handleGroupChange(p, name, "移动");
        else await handleDuplicate(p, name);
      },
    });
  };

  /** 键盘上下移动：按当前可见顺序（分组视图按分区顺序）聚焦下一行。 */
  const moveFocus = (fromId: string, delta: number) => {
    const ordered = flattenVisibleConnections(filtered, grouped, sections);
    const next = nextFocusConnectionId(ordered.map((p) => p.id), fromId, delta);
    if (!next) return;
    setFocusId(next);
    requestAnimationFrame(() => {
      document.querySelector<HTMLElement>(`[data-profile-id="${next}"]`)?.focus();
    });
  };

  const row = (p: Profile) => (
    <ProfileRow
      key={p.id}
      p={p}
      armed={armedId === p.id}
      density={density}
      focused={focusId === p.id}
      onFocus={() => setFocusId(p.id)}
      onArm={() => setArmedId(armedId === p.id ? "" : p.id)}
      onDisarm={() => setArmedId("")}
      onToast={onToast}
      onRefresh={onRefresh}
      onSetGroup={handleSetGroup}
      onEdit={openEdit}
      onConnect={() => void handleConnect(p)}
      onNavigate={(delta) => moveFocus(p.id, delta)}
      onMenu={(x, y) =>
        setCtxMenu({ x, y, target: { kind: "profile", p }, page: "main" })
      }
    />
  );

  /** 按当前右键目标生成菜单项（二级页用同一个菜单面板，键盘/鼠标行为一致）。 */
  const buildCtxItems = (): ContextMenuEntry[] => {
    if (!ctxMenu) return [];
    const { target, page } = ctxMenu;
    if (target.kind === "blank") {
      return [
        { label: "新建连接", onClick: () => openCreate() },
        { label: "导入连接…", onClick: () => fileInputRef.current?.click() },
        { label: "刷新", onClick: () => void onRefresh() },
      ];
    }
    if (target.kind === "group") {
      return [
        { label: "在此分组新建连接", onClick: () => openCreate(target.name) },
        { label: "重命名分组", onClick: () => handleRenameGroup(target.name) },
        { label: "删除分组", danger: true, onClick: () => handleDeleteGroup(target.name) },
      ];
    }
    const p = target.p;
    if (page !== "main") {
      const verb = page === "move" ? "移动" : "复制";
      const items: ContextMenuEntry[] = [
        {
          label: "← 返回",
          keepOpen: true,
          onClick: () => setCtxMenu({ ...ctxMenu, page: "main" }),
        },
        ...customGroups.map((g): ContextMenuEntry => {
          const current = p.group === g;
          return {
            label: g,
            hint: current ? "当前" : undefined,
            disabled: page === "move" && current,
            reason: page === "move" && current ? "已在其中" : undefined,
            onClick: () => {
              if (page === "move") void handleGroupChange(p, g, verb);
              else void handleDuplicate(p, g);
            },
          };
        }),
        { label: "输入分组名…", onClick: () => promptGroup(p, page) },
        ...(p.group
          ? [
              {
                label: page === "move" ? "移出分组" : "复制到未分组",
                onClick: () =>
                  page === "move"
                    ? void handleGroupChange(p, null, "移动")
                    : void handleDuplicate(p, ""),
              },
            ]
          : []),
      ];
      return items;
    }
    const items: ContextMenuEntry[] = [
      { label: "连接", hint: "Enter", onClick: () => void handleConnect(p) },
      { label: "编辑", hint: "F2", onClick: () => openEdit(p) },
      { label: "复制连接", onClick: () => void handleDuplicate(p) },
      {
        label: p.fav ? "取消收藏" : "收藏",
        onClick: () => void handleToggleFav(p),
      },
      "separator",
      { label: "移动到分组", keepOpen: true, onClick: () => setCtxMenu({ ...ctxMenu, page: "move" }) },
      { label: "复制到分组", keepOpen: true, onClick: () => setCtxMenu({ ...ctxMenu, page: "copy" }) },
      "separator",
      { label: "删除连接", danger: true, onClick: () => handleDeleteProfile(p) },
    ];
    return items;
  };

  const currentGroupName = groupSel.startsWith("g:")
    ? groupSel.slice(2)
    : (builtinGroups.find((g) => g.key === groupSel)?.name ?? "全部连接");

  return (
    <div className="flex min-h-0 flex-1">
      {/* 左侧分组栏 */}
      <aside className="flex w-60 shrink-0 flex-col border-r border-line/80 bg-panel/30">
        <div className="flex-1 overflow-y-auto px-2 pb-2 pt-3">
          <div className="px-2 pb-1 pt-1 text-2xs font-semibold uppercase tracking-[0.14em] text-txt3">
            分组
          </div>
          <div className="flex flex-col gap-0.5">
            {builtinGroups.map((g) => {
              const active = groupSel === g.key;
              return (
                <button
                  key={g.key}
                  onClick={() => setGroupSel(g.key)}
                  className={`relative flex h-8 items-center gap-2 rounded-lg px-2.5 text-left text-xs transition ${
                    active
                      ? "bg-accentdim font-semibold text-accent"
                      : "text-txt2 hover:bg-raised/60 hover:text-txt1"
                  }`}
                >
                  {active && (
                    <span className="absolute left-0 top-1/2 h-4 w-0.5 -translate-y-1/2 rounded-full bg-accent" />
                  )}
                  <g.icon
                    className={`size-3.5 shrink-0 ${
                      active ? "text-accent" : "text-txt3"
                    }`}
                  />
                  <span className="flex-1 truncate">{g.name}</span>
                  <span
                    className={`rounded-full px-1.5 py-px font-mono text-2xs ${
                      active ? "bg-accent/15 text-accent" : "bg-raised/70 text-txt3"
                    }`}
                  >
                    {g.count}
                  </span>
                </button>
              );
            })}
          </div>

          <div className="flex items-center justify-between px-2 pb-1 pt-4">
            <span className="text-2xs font-semibold uppercase tracking-[0.14em] text-txt3">
              独立分组
            </span>
            <button
              onClick={handleNewGroup}
              title="新建分组"
              className="grid size-5 place-items-center rounded text-txt3 hover:bg-raised hover:text-accent"
            >
              <Plus className="size-3" />
            </button>
          </div>
          {customGroups.length === 0 ? (
            <div className="px-2.5 py-1 text-2xs text-txt3">
              暂无独立分组
            </div>
          ) : (
            <div className="flex flex-col gap-0.5">
              {customGroups.map((name) => {
                const active = groupSel === `g:${name}`;
                const cnt = profiles.filter((p) => p.group === name).length;
                return (
                  <div
                    key={name}
                    data-group-row={name}
                    onContextMenu={(e) => {
                      e.preventDefault();
                      e.stopPropagation();
                      setCtxMenu({
                        x: e.clientX,
                        y: e.clientY,
                        target: { kind: "group", name },
                        page: "main",
                      });
                    }}
                    onKeyDown={(e) => {
                      if (e.target !== e.currentTarget) return;
                      if (e.key === "ContextMenu" || (e.shiftKey && e.key === "F10")) {
                        e.preventDefault();
                        const r = e.currentTarget.getBoundingClientRect();
                        setCtxMenu({
                          x: r.left + 24,
                          y: r.top + 24,
                          target: { kind: "group", name },
                          page: "main",
                        });
                      }
                    }}
                    tabIndex={0}
                    className={`group relative flex h-8 items-center rounded-lg pr-1 text-xs transition ${
                      active
                        ? "bg-accentdim font-semibold text-accent"
                        : "text-txt2 hover:bg-raised/60 hover:text-txt1"
                    }`}
                  >
                    {active && (
                      <span className="absolute left-0 top-1/2 h-4 w-0.5 -translate-y-1/2 rounded-full bg-accent" />
                    )}
                    <button
                      onClick={() => setGroupSel(`g:${name}`)}
                      className="flex min-w-0 flex-1 items-center gap-2 py-1 pl-2.5 pr-1 text-left"
                      title={name}
                    >
                      <BrandIcon
                        name="folder"
                        className={`size-3.5 shrink-0 ${active ? "text-accent" : "text-txt3"}`}
                      />
                      <span className="flex-1 truncate">{name}</span>
                      <span
                        className={`rounded-full px-1.5 py-px font-mono text-2xs ${
                          active ? "bg-accent/15 text-accent" : "bg-raised/70 text-txt3"
                        }`}
                      >
                        {cnt}
                      </span>
                    </button>
                    <div className="hidden shrink-0 items-center gap-0.5 group-hover:flex">
                      <button
                        title="重命名分组"
                        onClick={() => handleRenameGroup(name)}
                        className="grid size-5 place-items-center rounded text-txt3 hover:bg-raised hover:text-accent"
                      >
                        <Pencil className="size-3" />
                      </button>
                      <button
                        title="删除分组"
                        onClick={() => handleDeleteGroup(name)}
                        className="grid size-5 place-items-center rounded text-txt3 hover:bg-raised hover:text-danger"
                      >
                        <Trash2 className="size-3" />
                      </button>
                    </div>
                  </div>
                );
              })}
            </div>
          )}
          <button
            onClick={handleNewGroup}
            className="mt-2 flex h-8 w-full items-center justify-center gap-1.5 rounded-lg border border-dashed border-linehi/70 text-2xs text-txt3 transition hover:border-accent/60 hover:bg-accentdim/40 hover:text-accent"
          >
            <FolderPlus className="size-3.5" />
            新建分组
          </button>
        </div>

        <div className="border-t border-line/60 p-2.5">
          <div className="flex items-center gap-2.5 rounded-xl border border-line/60 bg-panel/60 p-2.5">
            <AppLogo className="size-9 shrink-0" />
            <div className="text-2xs leading-relaxed text-txt3">
              本地优先 · 凭证加密
              <br />
              保存于本机，不上传
            </div>
          </div>
        </div>
      </aside>

      {/* 右侧列表区 */}
      <div className="flex min-w-0 flex-1 flex-col">
        <TopBar
          title={
            <span className="flex min-w-0 items-center gap-1.5 text-xs text-txt3">
              连接管理
              <span className="text-txt3/50">/</span>
              <span className="truncate font-semibold text-txt1">
                {currentGroupName}
              </span>
            </span>
          }
        >
          <SettingsButton onClick={onOpenSettings} />
        </TopBar>
        <div className="px-6 pt-4">
          <div className="flex items-start gap-3">
            <div className="min-w-0">
              <div className="flex items-center gap-2.5">
                <h1 className="text-xl font-bold leading-none tracking-tight">连接</h1>
                <span className="rounded-full border border-line/80 bg-raised/70 px-2 py-0.5 text-2xs leading-none text-txt2">
                  {currentGroupName}
                </span>
                {filtered.length > 0 && (
                  <span className="rounded-full border border-line/80 bg-raised/70 px-2 py-0.5 font-mono text-2xs leading-none text-txt2">
                    {filtered.length}
                  </span>
                )}
              </div>
              <p className="pt-1.5 text-2xs leading-none text-txt3">
                点击行连接 · ↑↓ 选择 · Enter 连接 · F2 编辑 · Delete 删除（二次确认）
              </p>
            </div>
            <div className="flex-1" />
            <div ref={moreRef} className="relative flex shrink-0 items-center gap-1.5">
              <button
                title="导入 / 导出 / 工作区"
                onClick={() => void toggleMore()}
                className={`flex h-8 items-center gap-1.5 rounded-lg border px-2.5 text-xs font-medium transition ${
                  moreOpen
                    ? "border-accent/50 bg-accentdim text-accent"
                    : "border-line/80 bg-raised/40 text-txt2 hover:border-linehi hover:bg-raised hover:text-txt1"
                }`}
              >
                <Ellipsis className="size-3.5" />
                更多
                <ChevronDown className="size-3" />
              </button>
              <input
                ref={fileInputRef}
                type="file"
                accept=".json,application/json"
                className="hidden"
                onChange={(e) => void handleImport(e)}
              />
              {moreOpen && (
                <div className="animate-jsh-pop absolute right-0 top-9 z-20 w-64 rounded-xl border border-linehi/70 bg-panel/95 p-2 shadow-2xl backdrop-blur">
                  <button
                    onClick={() => {
                      setMoreOpen(false);
                      void handleExport();
                    }}
                    className="flex h-8 w-full items-center gap-2 rounded-lg px-2 text-xs text-txt2 hover:bg-raised hover:text-accent"
                  >
                    <BrandIcon name="download" className="size-3.5" />
                    导出连接（JSON）
                  </button>
                  <button
                    onClick={() => {
                      setMoreOpen(false);
                      fileInputRef.current?.click();
                    }}
                    className="flex h-8 w-full items-center gap-2 rounded-lg px-2 text-xs text-txt2 hover:bg-raised hover:text-accent"
                  >
                    <BrandIcon name="upload" className="size-3.5" />
                    导入连接…
                  </button>
                  <div className="mt-1 border-t border-line/70 pt-1">
                    <div className="px-2 pb-1 pt-1 text-2xs font-semibold uppercase tracking-[0.12em] text-txt3">
                      工作区
                    </div>
                    <button
                      onClick={() => {
                        setMoreOpen(false);
                        handleSaveWorkspace();
                      }}
                      className="flex h-8 w-full items-center gap-2 rounded-lg px-2 text-xs text-txt2 hover:bg-raised hover:text-accent"
                    >
                      <Save className="size-3.5" />
                      保存当前布局…
                    </button>
                    {workspaces.length === 0 ? (
                      <div className="px-2 py-1.5 text-2xs text-txt3">
                        暂无已保存工作区
                      </div>
                    ) : (
                      workspaces.map((name) => (
                        <button
                          key={name}
                          onClick={() => void handleLoadWorkspace(name)}
                          className="flex h-8 w-full items-center gap-2 rounded-lg px-2 text-xs text-txt2 hover:bg-raised hover:text-accent"
                        >
                          <FolderOpen className="size-3.5 shrink-0" />
                          <span className="truncate">{name}</span>
                        </button>
                      ))
                    )}
                  </div>
                </div>
              )}
            </div>
            <button
              onClick={() => openCreate()}
              className="flex h-8 shrink-0 items-center gap-1.5 rounded-lg bg-accent px-3.5 text-xs font-semibold text-onaccent shadow-[0_4px_14px_-6px_var(--color-accent)] transition hover:brightness-110 active:scale-[0.98]"
            >
              <Plus className="size-3.5" />
              新建连接
            </button>
          </div>

          <div className="flex flex-wrap items-center gap-2 pt-3">
            <div className="flex h-8 min-w-[220px] flex-1 items-center gap-2 rounded-lg border border-line/80 bg-input/70 px-2.5 transition focus-within:border-accent/60">
              <BrandIcon name="search" className="size-3.5 shrink-0 text-txt3" />
              <input
                className="h-full min-w-0 flex-1 bg-transparent text-xs text-txt1 outline-none placeholder:text-txt3"
                placeholder="搜索名称 / 地址 / 用户 / 分组"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
              />
              {search && (
                <button
                  title="清除搜索"
                  onClick={() => setSearch("")}
                  className="grid size-5 shrink-0 place-items-center rounded text-txt3 hover:bg-raised hover:text-txt1"
                >
                  <X className="size-3.5" />
                </button>
              )}
            </div>
            <div className="relative">
              <ArrowUpDown className="pointer-events-none absolute left-2 top-1/2 size-3 -translate-y-1/2 text-txt3" />
              <select
                title="排序方式"
                value={sortMode}
                onChange={(e) => setSortMode(e.target.value as SortMode)}
                className="h-8 appearance-none rounded-lg border border-line/80 bg-raised/40 pl-7 pr-6 text-xs text-txt2 outline-none transition hover:border-linehi hover:text-txt1"
              >
                <option value="protocol">按协议</option>
                <option value="name">按名称</option>
                <option value="recent">最近使用</option>
              </select>
              <ChevronDown className="pointer-events-none absolute right-1.5 top-1/2 size-3 -translate-y-1/2 text-txt3" />
            </div>
            <div className="flex h-8 items-center rounded-lg border border-line/80 bg-raised/40 p-0.5">
              <button
                title="舒适密度"
                onClick={() => setDensity("comfortable")}
                className={`grid size-6 place-items-center rounded-md transition ${
                  density === "comfortable"
                    ? "bg-accentdim text-accent"
                    : "text-txt3 hover:text-txt1"
                }`}
              >
                <Rows3 className="size-3.5" />
              </button>
              <button
                title="紧凑密度"
                onClick={() => setDensity("compact")}
                className={`grid size-6 place-items-center rounded-md transition ${
                  density === "compact"
                    ? "bg-accentdim text-accent"
                    : "text-txt3 hover:text-txt1"
                }`}
              >
                <Rows4 className="size-3.5" />
              </button>
            </div>
          </div>

          <div className="mt-2 flex items-center gap-0.5 overflow-x-auto pb-1">
            {[
              { label: "全部", proto: "" },
              { label: "SSH", proto: "SSH" },
              { label: "RDP", proto: "RDP" },
              { label: "VNC", proto: "VNC" },
              { label: "Telnet", proto: "TELNET" },
              { label: "FTP", proto: "FTP" },
              { label: "SMB", proto: "SMB" },
              { label: "串口", proto: "SERIAL" },
            ].map((t, i) => {
              const Icon = i === 0 ? Grid2X2 : protoIconMeta(t.proto).icon;
              const count = i === 0 ? baseFiltered.length : (protoCounts.get(t.proto) ?? 0);
              return (
                <button
                  key={t.label}
                  onClick={() => setProtoTab(i)}
                  className={`flex h-7 shrink-0 items-center gap-1.5 rounded-lg px-2.5 text-xs transition ${
                    protoTab === i
                      ? "bg-raised font-semibold text-accent shadow-sm"
                      : "text-txt2 hover:bg-raised/50 hover:text-txt1"
                  }`}
                >
                  <Icon className="size-3.5" />
                  {t.label}
                  <span
                    className={`rounded-full px-1.5 py-px font-mono text-2xs ${
                      protoTab === i
                        ? "bg-accent/15 text-accent"
                        : count > 0
                          ? "bg-raised/80 text-txt3"
                          : "text-txt3/50"
                    }`}
                  >
                    {count}
                  </span>
                </button>
              );
            })}
          </div>
        </div>

        <div
          className="min-h-0 flex-1 overflow-y-auto px-6 py-3.5"
          onContextMenu={(e) => {
            // 卡片 / 分组行有自己的菜单；只有空白区域走「新建/导入/刷新」。
            if ((e.target as HTMLElement).closest("[data-profile-id], [data-group-row]")) return;
            e.preventDefault();
            setCtxMenu({
              x: e.clientX,
              y: e.clientY,
              target: { kind: "blank" },
              page: "main",
            });
          }}
        >
          {filtered.length === 0 ? (
            <div className="relative mt-1 grid h-64 place-items-center overflow-hidden rounded-2xl border border-dashed border-linehi/60 bg-panel/40">
              <div
                className="pointer-events-none absolute -top-28 left-1/2 size-72 -translate-x-1/2 rounded-full blur-3xl"
                style={{
                  background:
                    "color-mix(in srgb, var(--color-accent) 10%, transparent)",
                }}
              />
              <div className="relative text-center">
                <div className="pb-3">
                  <Mascot
                    state="welcome"
                    tone={themeLight ? "light" : "dark"}
                    size={96}
                    className="mx-auto drop-shadow-lg"
                  />
                </div>
                <div className="pb-1 text-sm font-semibold">还没有连接</div>
                <div className="pb-5 text-xs text-txt3">
                  新建一个连接，或直接打开本地终端开始操作
                </div>
                <div className="flex items-center justify-center gap-2">
                  <button
                    onClick={() => openCreate()}
                    className="flex h-8 items-center gap-1.5 rounded-lg bg-accent px-3 text-xs font-semibold text-onaccent shadow-[0_4px_14px_-6px_var(--color-accent)] transition hover:brightness-110"
                  >
                    <Plus className="size-3.5" />
                    新建连接
                  </button>
                  <button
                    onClick={() =>
                      void api
                        .newLocalSession()
                        .catch((e) =>
                          onToast("error", `打开本地终端失败：${String(e)}`),
                        )
                    }
                    className="flex h-8 items-center gap-1.5 rounded-lg border border-line/80 bg-raised/40 px-3 text-xs font-medium text-txt2 transition hover:border-linehi hover:bg-raised hover:text-txt1"
                  >
                    <FolderOpen className="size-3.5" />
                    本地终端
                  </button>
                </div>
              </div>
            </div>
          ) : grouped ? (
            <div className="flex flex-col gap-5">
              {sections.map((sec) => {
                const meta = protoIconMeta(sec.proto);
                const Icon = meta.icon;
                const label = PROTO_LABELS[sec.proto] ?? meta.label;
                return (
                  <div key={sec.proto}>
                    <div className="mb-2 flex items-center gap-2">
                      <span
                        className="grid size-5 place-items-center rounded-md"
                        style={{
                          color: meta.color,
                          background: `color-mix(in srgb, ${meta.color} 12%, transparent)`,
                        }}
                      >
                        <Icon className="size-3" />
                      </span>
                      <span className="text-xs font-semibold text-txt1">
                        {label} 区
                      </span>
                      <span className="rounded-full bg-raised/80 px-1.5 py-px font-mono text-2xs text-txt3">
                        {sec.items.length}
                      </span>
                      <div className="h-px flex-1 bg-gradient-to-r from-line to-transparent" />
                    </div>
                    <div className="flex flex-col gap-2">{sec.items.map(row)}</div>
                  </div>
                );
              })}
            </div>
          ) : (
            <div className="flex flex-col gap-2">{filtered.map(row)}</div>
          )}
        </div>
        <div className="flex h-8 shrink-0 items-center gap-2 border-t border-line/60 px-6 text-2xs text-txt3">
          <Shield className="size-3 text-accent/70" />
          <span>本地优先 · 主口令保险库（vault.key 按需解密）</span>
          <div className="flex-1" />
          <span>连接会进入终端工作区</span>
        </div>
      </div>

      {showDialog && (
        <NewConnectionDialog
          // 切换编辑目标时强制重挂载，确保表单初值来自当前 editing。
          key={editing?.id ?? `new-${createKind}-${createGroup ?? ""}`}
          editing={editing ?? undefined}
          initialKind={createKind}
          initialGroup={createGroup ?? undefined}
          groups={customGroups}
          onClose={closeDialog}
          onToast={onToast}
          onConnectStart={onConnectStart}
          onConnectFail={onConnectFail}
          onSaved={async (saved) => {
            closeDialog();
            // 新建后若填写/修改了分组，确保当前分组视图能展示新连接，避免“保存后消失”。
            if (!editing) {
              const nextGroupSel = resolveGroupSelAfterCreate(groupSel, saved.group ?? null);
              if (nextGroupSel !== null) setGroupSel(nextGroupSel);
            }
            await Promise.all([onRefresh(), loadGroups()]);
          }}
        />
      )}
      {promptCfg && (
        <PromptDialog
          open
          title={promptCfg.title}
          message={promptCfg.message}
          choices={promptCfg.choices}
          choicesLabel={promptCfg.choicesLabel}
          label={promptCfg.label}
          placeholder={promptCfg.placeholder}
          defaultValue={promptCfg.defaultValue}
          confirmText={promptCfg.confirmText}
          inputType={promptCfg.inputType}
          allowEmpty={promptCfg.allowEmpty}
          emptyHint={promptCfg.emptyHint}
          validate={promptCfg.validate}
          onConfirm={promptCfg.onConfirm}
          onCancel={() => setPromptCfg(null)}
        />
      )}
      {ctxMenu && (
        <ContextMenu
          // 二级页切换时重挂载：重置键盘选中项并重新钳制位置。
          key={`${ctxMenu.target.kind}-${ctxMenu.page}`}
          x={ctxMenu.x}
          y={ctxMenu.y}
          items={buildCtxItems()}
          onClose={() => setCtxMenu(null)}
        />
      )}
      {confirmReq && (
        <ConfirmDialog
          req={confirmReq}
          onCancel={() => setConfirmReq(null)}
          onError={(msg) => onToast("error", msg)}
        />
      )}
    </div>
  );
}

const inputCls =
  "w-full rounded-lg border border-line/80 bg-input px-2.5 text-xs outline-none transition placeholder:text-txt3 focus:border-accent";

/** 跳板机认证方式（UI 下拉语义值）；保存时转换为 Rust JumpAuth 的 serde 外形。 */
type JumpAuthKind = "agent" | "password" | "privateKey" | "ref";
/** 跳板机表单模型：port 用字符串便于输入与校验，保存时转 number。 */
type JumpHostForm = {
  /** 引用已有 SSH 连接的 profile id；非空时 app 层展开其地址/凭证，忽略手填字段。 */
  profileRef: string;
  host: string;
  port: string;
  username: string;
  authKind: JumpAuthKind;
  password: string;
  keyContent: string;
  keyPassphrase: string;
  keyRef: string;
};
const emptyJumpHost = (): JumpHostForm => ({
  profileRef: "",
  host: "",
  port: "22",
  username: "",
  authKind: "agent",
  password: "",
  keyContent: "",
  keyPassphrase: "",
  keyRef: "",
});

type ConfirmAction = {
  label: string;
  danger?: boolean;
  run: () => void | Promise<void>;
};
type ConfirmRequest = { title: string; message: string; actions: ConfirmAction[] };

/** 轻量应用内确认框：替代 window.confirm，支持任意数量选项（导入 merge/replace）。 */
function ConfirmDialog({
  req,
  onCancel,
  onError,
}: {
  req: ConfirmRequest;
  onCancel: () => void;
  onError?: (message: string) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !busy && !e.defaultPrevented) onCancel();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [busy, onCancel]);

  const runAction = async (action: ConfirmAction) => {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      await action.run();
      onCancel();
    } catch (e) {
      // 失败必须可见：保持弹框并显示原因（同时 toast），不能静默留在原状。
      const msg = String(e);
      setError(msg);
      onError?.(`${action.label}失败：${msg}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      className="fixed inset-0 z-[90] grid place-items-center jsh-overlay"
      onMouseDown={(e) => e.target === e.currentTarget && !busy && onCancel()}
    >
      <div
        className="animate-jsh-pop w-[min(420px,calc(100vw-24px))] rounded-2xl border border-linehi/60 bg-panel/95 p-5 shadow-2xl backdrop-blur"
        onKeyDown={(e) => {
          if (e.key === "Escape" && !busy) {
            e.preventDefault();
            onCancel();
          }
        }}
      >
        <div className="flex items-center pb-3">
          <span className="text-base font-bold text-txt1">{req.title}</span>
          <div className="flex-1" />
          <button
            type="button"
            aria-label="关闭"
            disabled={busy}
            onClick={onCancel}
            className="grid size-7 place-items-center rounded-md text-txt2 hover:bg-raised hover:text-txt1 disabled:opacity-40"
          >
            <X className="size-4" />
          </button>
        </div>
        <div className="whitespace-pre-wrap text-xs leading-relaxed text-txt2">
          {req.message}
        </div>
        {error && (
          <div className="mt-2 rounded-md border border-danger/40 bg-danger/10 px-2.5 py-1.5 text-2xs leading-relaxed text-danger">
            {error}
          </div>
        )}
        <div className="flex flex-wrap justify-end gap-2 pt-4">
          <button
            type="button"
            disabled={busy}
            onClick={onCancel}
            className="h-8 rounded-md border border-line bg-raised px-3 text-xs text-txt2 hover:border-accent hover:text-txt1 disabled:opacity-50"
          >
            取消
          </button>
          {req.actions.map((a) => (
            <button
              key={a.label}
              type="button"
              disabled={busy}
              onClick={() => void runAction(a)}
              className={`flex h-8 items-center gap-1.5 rounded-md px-3 text-xs font-semibold transition disabled:opacity-50 ${
                a.danger
                  ? "bg-danger text-onaccent hover:brightness-110"
                  : "bg-accent text-onaccent hover:brightness-110"
              }`}
            >
              {busy && <Loader2 className="size-3.5 animate-spin" />}
              {a.label}
            </button>
          ))}
        </div>
      </div>
    </div>
  );
}

function ProfileRow({
  p,
  armed,
  density,
  focused,
  onFocus,
  onArm,
  onDisarm,
  onToast,
  onRefresh,
  onSetGroup,
  onEdit,
  onConnect,
  onNavigate,
  onMenu,
}: {
  p: Profile;
  armed: boolean;
  density: ListDensity;
  focused: boolean;
  onFocus: () => void;
  onArm: () => void;
  onDisarm: () => void;
  onToast: Toast;
  onRefresh: () => Promise<void>;
  onSetGroup: (p: Profile) => void;
  onEdit: (p: Profile) => void;
  onConnect: () => void;
  onNavigate: (delta: number) => void;
  /** 打开右键菜单（鼠标坐标或键盘锚点）。 */
  onMenu: (x: number, y: number) => void;
}) {
  const authLabel =
    p.authMethod === "publickey"
      ? `密钥×${p.extraKeys + 1}`
      : p.authMethod === "agent"
        ? "agent"
        : p.authMethod === "nthash"
          ? "NT hash"
          : "密码";
  const meta = protoIconMeta(p.protocol);
  const ProtoIcon = meta.icon;
  return (
    <div
      data-profile-id={p.id}
      role="button"
      tabIndex={0}
      aria-label={`${p.name}，${p.protocol} ${p.address}`}
      onFocus={onFocus}
      onContextMenu={(e) => {
        e.preventDefault();
        e.stopPropagation();
        onMenu(e.clientX, e.clientY);
      }}
      onKeyDown={(e) => {
        // 只处理行本身获得焦点时的键盘；按钮内部的 Enter/Space 保持原生语义。
        if (e.target !== e.currentTarget) return;
        if (e.key === "ArrowDown" || e.key === "ArrowUp") {
          e.preventDefault();
          onNavigate(e.key === "ArrowDown" ? 1 : -1);
        } else if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          onConnect();
        } else if (e.key === "F2") {
          e.preventDefault();
          onEdit(p);
        } else if (e.key === "Delete") {
          e.preventDefault();
          onArm();
        } else if (e.key === "ContextMenu" || (e.shiftKey && e.key === "F10")) {
          // 键盘打开同一右键菜单（Menu 键 / Shift+F10）。
          e.preventDefault();
          const r = e.currentTarget.getBoundingClientRect();
          onMenu(r.left + 24, r.top + 24);
        } else if (e.key === "Escape") {
          onDisarm();
        }
      }}
      className={`group relative flex h-[var(--dens-card-h)] items-center gap-3 rounded-xl border bg-panel/80 px-[var(--dens-pad-x)] transition-all duration-150 outline-none ${
        density === "compact" ? "!h-[52px]" : ""
      } ${
        armed
          ? "border-danger/60 bg-danger/[0.04]"
          : focused
            ? "border-accent/50 ring-1 ring-accent/35"
            : "border-line/80 hover:border-accent/35 hover:bg-panel hover:shadow-[0_10px_30px_-18px_rgba(0,0,0,0.9)]"
      }`}
    >
      {/* 卡片主体（协议图标 + 名称 + 地址）点击即连接；编辑只走 F2 / 铅笔图标，
          避免把“想连一下”误操作成打开编辑框。 */}
      <div
        title="点击连接"
        className="flex min-w-0 flex-1 cursor-pointer items-center gap-3 rounded-lg"
        onClick={onConnect}
      >
        {/* 协议 = 怎么连；OS = 连的是什么系统。两者并列，不互相替代。 */}
        <div
          className="grid size-9 shrink-0 place-items-center rounded-lg border border-white/[0.04]"
          style={{
            color: meta.color,
            backgroundColor: `color-mix(in srgb, ${meta.color} 12%, transparent)`,
          }}
        >
          <ProtoIcon className="size-4" />
        </div>
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-2">
            <span className="truncate text-sm font-semibold text-txt1">{p.name}</span>
            <OsIcon kind={p.osKind} className="size-3.5 shrink-0" />
            {p.privacy && (
              <span
                className="flex shrink-0 items-center gap-1 rounded-md bg-accentdim px-1.5 py-0.5 text-2xs font-medium text-accent ring-1 ring-inset ring-accent/20"
                title="隐私登录：来源脱敏"
              >
                <Shield className="size-2.5" />
                隐私
              </span>
            )}
            {p.legacyAlgorithms && (
              <span
                className="flex shrink-0 items-center gap-1 rounded-md bg-warn/15 px-1.5 py-0.5 text-2xs font-medium text-warn ring-1 ring-inset ring-warn/20"
                title="兼容模式：已启用 SHA1 KEX / CBC / 3DES 等旧算法，仅在老服务器上使用"
              >
                <Bolt className="size-2.5" />
                兼容模式
              </span>
            )}
            {p.domain && (
              <span className="shrink-0 rounded-md border border-line/70 px-1.5 font-mono text-2xs leading-4 text-txt3">
                {p.domain}
              </span>
            )}
            {p.group && (
              <span
                className="flex shrink-0 items-center gap-1 rounded-md bg-raised/80 px-1.5 py-0.5 text-2xs text-txt2"
                title={`分组：${p.group}`}
              >
                <BrandIcon name="folder" className="size-2.5" />
                {p.group}
              </span>
            )}
          </div>
          <div className="flex items-center gap-1.5 pt-0.5 text-2xs text-txt3">
            <span className="truncate font-mono">{p.address}</span>
            <span className="size-[3px] shrink-0 rounded-full bg-txt3/60" />
            <span className="shrink-0">{p.username || "—"}</span>
            <span className="size-[3px] shrink-0 rounded-full bg-txt3/60" />
            <span className="shrink-0">{authLabel}</span>
          </div>
        </div>
      </div>

      {/* 操作区：低频操作悬停显现，收藏/连接常驻。 */}
      <div className="flex shrink-0 items-center gap-1">
        <div className="flex items-center gap-0.5 opacity-0 transition-opacity duration-150 group-hover:opacity-100 group-focus-within:opacity-100">
          <button
            title="编辑连接"
            aria-label="编辑连接"
            className="grid size-7 place-items-center rounded-lg text-txt3 hover:bg-raised hover:text-accent"
            onClick={(e) => {
              e.stopPropagation();
              onEdit(p);
            }}
          >
            <Pencil className="size-[15px]" />
          </button>
          <button
            title="设置分组"
            className="grid size-7 place-items-center rounded-lg text-txt3 hover:bg-raised hover:text-accent"
            onClick={(e) => {
              e.stopPropagation();
              onSetGroup(p);
            }}
          >
            <FolderPlus className="size-[15px]" />
          </button>
          {!armed && (
            <button
              title="删除连接"
              className="grid size-7 place-items-center rounded-lg text-txt3 hover:bg-raised hover:text-danger"
              onClick={(e) => {
                e.stopPropagation();
                onArm();
              }}
            >
              <Trash2 className="size-[15px]" />
            </button>
          )}
        </div>
        <button
          title={p.fav ? "取消收藏" : "收藏"}
          className="grid size-7 place-items-center rounded-lg transition hover:bg-raised"
          onClick={async (e) => {
            e.stopPropagation();
            try {
              await api.toggleFav(p.id);
              await onRefresh();
            } catch (err) {
              onToast("error", String(err));
            }
          }}
        >
          <Star
            className={`size-4 ${
              p.fav ? "fill-warn text-warn" : "text-txt3 group-hover:text-txt2"
            }`}
          />
        </button>
        {armed && (
          <button
            className="h-7 rounded-lg bg-danger/15 px-2 text-2xs font-semibold text-danger ring-1 ring-inset ring-danger/30 transition hover:bg-danger/25"
            onClick={async (e) => {
              e.stopPropagation();
              onDisarm();
              try {
                await api.deleteProfile(p.id);
                await onRefresh();
              } catch (err) {
                onToast("error", String(err));
              }
            }}
          >
            确认删除
          </button>
        )}
        <button
          onClick={(e) => {
            e.stopPropagation();
            onConnect();
          }}
          className="ml-0.5 flex h-8 items-center gap-1.5 rounded-lg bg-accent px-3 text-xs font-semibold text-onaccent shadow-[0_4px_12px_-6px_var(--color-accent)] transition hover:brightness-110 active:scale-[0.98]"
        >
          <BrandIcon name="connection" className="size-3.5" />
          连接
        </button>
      </div>
    </div>
  );
}

/** DTO 的协议字符串 → 表单 kind。
 *  串口(6) 与本地终端(7) 都是 Protocol::Local，靠 extra.serial_port 区分：
 *  把 LOCAL 映射成串口会让编辑本地终端时把它改造成串口连接。 */
const PROTO_KIND: Record<string, number> = {
  SSH: 0,
  RDP: 1,
  VNC: 2,
  TELNET: 3,
  FTP: 4,
  SMB: 5,
  SERIAL: 6,
  LOCAL: 7,
};

/** "host:port" → 表单的 host / port；无端口时 port 留空由协议默认值兜底。 */
function splitAddress(address: string): { host: string; port: string } {
  const raw = (address || "").trim();
  const at = raw.lastIndexOf(":");
  if (at > 0 && /^\d+$/.test(raw.slice(at + 1))) {
    let host = raw.slice(0, at);
    // `[::1]:22` 的展示形式：编辑回填时去掉方括号，主机字段要的是裸地址。
    if (host.startsWith("[") && host.endsWith("]")) host = host.slice(1, -1);
    return { host, port: raw.slice(at + 1) };
  }
  return { host: raw, port: "" };
}

/** DTO 认证描述 → 表单数字（凭证不回传前端，只能按摘要还原选择）。 */
function seedAuthMethod(p: Profile): number {
  if ((p.protocol === "RDP" || p.protocol === "SMB") && p.authMethod === "nthash") return 2;
  if (p.protocol === "SSH") {
    switch (p.authMethod) {
      case "password":
        return 1;
      case "publickey":
        return 2;
      case "agent":
        return 3;
      default:
        return 0;
    }
  }
  return 1;
}

function NewConnectionDialog({
  onClose,
  onSaved,
  onToast,
  onConnectStart,
  onConnectFail,
  editing,
  initialKind = 0,
  initialGroup,
  groups = [],
}: {
  onClose: () => void;
  onSaved: (saved: Profile) => Promise<void>;
  onToast: Toast;
  onConnectStart?: (profile: Profile) => boolean;
  onConnectFail?: (profile: Profile) => void;
  /** 传入即进入编辑模式；只含摘要字段，密码/私钥不回传前端。 */
  editing?: Profile;
  /** 新建时默认选中的协议（0..6，跟随连接页的筛选分类）。 */
  initialKind?: number;
  /** 新建时预填的分组（从分组右键「在此分组新建连接」进入）。 */
  initialGroup?: string;
  /** 已有自定义分组：在会话信息区直接点选，也可继续输入新分组名。 */
  groups?: string[];
}) {
  // 编辑初值只取 DTO 摘要；凭证字段（password / keys / 代理密码）一律留空。
  const seed = editing
    ? {
        kind: PROTO_KIND[editing.protocol] ?? 0,
        name: editing.name,
        group: editing.group ?? "",
        ...splitAddress(editing.address),
        username: editing.username,
        domain: editing.domain,
        authMethod: seedAuthMethod(editing),
        privacyMode: editing.privacy,
        loginCleanup: editing.loginCleanup ?? false,
        legacyAlgorithms: editing.legacyAlgorithms ?? false,
        autoEnableRam: editing.autoEnableRestrictedAdmin ?? false,
        agentAllowed: editing.agentAllowedFingerprints ?? [],
        rdpResolution: editing.rdpResolution ?? "",
        rdpFps: editing.rdpFps ?? null,
        smbWmi: !!editing.smbWmi,
        vncUserAuth: !!editing.vncUsernameAuth,
        vncTlsPolicy: (editing.vncTlsPolicy === "systemRoots"
          ? "systemRoots"
          : "acceptAny") as "acceptAny" | "systemRoots",
        colorDepth: editing.colorDepth ?? 24,
        ftps: !!editing.ftps,
        ftpsAcceptInvalidCerts: !!editing.ftpsAcceptInvalidCerts,
        initCommands: (editing.initCommands ?? []).join("\n"),
        banner: editing.clientBanner ?? "",
        proxyKind: editing.proxy ? (editing.proxy.kind === "http" ? 1 : 0) : -1,
        proxyHost: editing.proxy?.host ?? "",
        proxyPort: editing.proxy ? String(editing.proxy.port) : "",
        proxyUsername: editing.proxy?.username ?? "",
        jumpHostCount: editing.jumpHostCount ?? 0,
        smbShare: editing.smbShare ?? "",
        serialPort:
          editing.serial?.port ??
          (editing.protocol === "SERIAL" ? splitAddress(editing.address).host : ""),
        baudRate: editing.serial?.baudRate ?? 115200,
        dataBits: editing.serial?.dataBits ?? 8,
        stopBits: editing.serial?.stopBits ?? 1,
        parity: (editing.serial?.parity ?? "none") as SerialConfig["parity"],
        flowControl: (editing.serial?.flowControl ?? "none") as SerialConfig["flowControl"],
      }
    : {
        kind: initialKind,
        name: "",
        group: initialGroup ?? "",
        host: "",
        port: "",
        username: "",
        domain: "",
        authMethod: initialKind === 0 ? 0 : 1,
        privacyMode: false,
        loginCleanup: false,
        legacyAlgorithms: false,
        autoEnableRam: false,
        agentAllowed: [] as string[],
        rdpResolution: "",
        rdpFps: null as number | null,
        smbWmi: false,
        vncUserAuth: false,
        vncTlsPolicy: "acceptAny" as "acceptAny" | "systemRoots",
        colorDepth: 24,
        ftps: false,
        ftpsAcceptInvalidCerts: false,
        initCommands: "",
        banner: "",
        proxyKind: -1,
        proxyHost: "",
        proxyPort: "",
        proxyUsername: "",
        jumpHostCount: 0,
        smbShare: "",
        serialPort: "",
        baudRate: 115200,
        dataBits: 8,
        stopBits: 1,
        parity: "none" as SerialConfig["parity"],
        flowControl: "none" as SerialConfig["flowControl"],
      };
  const [kind, setKind] = useState(seed.kind);
  const [name, setName] = useState(seed.name);
  const [group, setGroup] = useState(seed.group);
  const [host, setHost] = useState(seed.host);
  const [port, setPort] = useState(seed.port);
  const [username, setUsername] = useState(seed.username);
  const [password, setPassword] = useState(""); // 凭证不回传：留空 = 不修改
  const [domain, setDomain] = useState(seed.domain);
  const [vncUserAuth, setVncUserAuth] = useState(seed.vncUserAuth);
  const [authMethod, setAuthMethod] = useState(seed.authMethod); // 0 auto 1 password 2 key 3 agent
  const [keys, setKeys] = useState<{ content: string; passphrase: string; certificate: string }[]>(
    [],
  );
  // SSH Agent 身份多选（authMethod=3）：列表来自本机 agent，只保存指纹。
  const [agentIds, setAgentIds] = useState<AgentIdentity[] | null>(null);
  const [agentError, setAgentError] = useState("");
  const [agentSelection, setAgentSelection] = useState<Set<string>>(
    () => new Set(seed.agentAllowed),
  );
  // SSH: 一次性 OTP 与跳板机链（默认折叠，保持表单整洁）。
  const [otp, setOtp] = useState("");
  // OTP / 跳板机链默认展开：跳板是常用能力，收起后用户容易忽略（截图反馈）。
  const [sshAdvancedOpen, setSshAdvancedOpen] = useState(true);
  const [certOpenFor, setCertOpenFor] = useState<number | null>(null);
  const [jumpHosts, setJumpHosts] = useState<JumpHostForm[]>([]);
  // 编辑时跳板秘密不回填：空列表默认保留已保存的链，勾选后才清除。
  const [clearJumpHosts, setClearJumpHosts] = useState(false);
  // 跳板机「引用已有 SSH 连接」下拉候选：对话框打开时加载。
  const [jumpCandidates, setJumpCandidates] = useState<JumpCandidate[]>([]);
  // VNC: TLS 证书校验策略（acceptAny 兼容自签 / systemRoots 严格校验）。
  const [vncTlsPolicy, setVncTlsPolicy] = useState<"acceptAny" | "systemRoots">(
    seed.vncTlsPolicy,
  );
  const [saving, setSaving] = useState(false);
  const [proxyKind, setProxyKind] = useState(seed.proxyKind); // -1 无 0 socks5 1 http
  const [proxyHost, setProxyHost] = useState(seed.proxyHost);
  const [proxyPort, setProxyPort] = useState(seed.proxyPort);
  const [proxyUsername, setProxyUsername] = useState(seed.proxyUsername);
  const [proxyPassword, setProxyPassword] = useState("");
  const [initCommands, setInitCommands] = useState(seed.initCommands);
  const [banner, setBanner] = useState(seed.banner);
  const [privacyMode, setPrivacyMode] = useState(seed.privacyMode);
  // SSH：连接级「登录即清」服务端本次登录记录（优先于全局「会话结束清理」）。
  const [loginCleanup, setLoginCleanup] = useState(seed.loginCleanup);
  const [confirmLoginCleanup, setConfirmLoginCleanup] = useState(false);
  const [legacyAlgorithms, setLegacyAlgorithms] = useState(seed.legacyAlgorithms);
  // RDP NT hash：连接前自动启用受限管理员（持久化在 ProtocolOptions.extra）。
  const [autoEnableRam, setAutoEnableRam] = useState(seed.autoEnableRam);
  // RDP 连接级会话规格：空 = 跟随全局「设置 → 界面 → 图形」。
  const [rdpResolution, setRdpResolution] = useState(seed.rdpResolution);
  const [rdpFps, setRdpFps] = useState<number | null>(seed.rdpFps);
  const [smbWmi, setSmbWmi] = useState(seed.smbWmi);
  // SMB 共享名独立于 domain（domain 是 NTLM 域，不能复用）。
  const [smbShare, setSmbShare] = useState(seed.smbShare);
  const [colorDepth, setColorDepth] = useState(seed.colorDepth);
  const [ftps, setFtps] = useState(seed.ftps);
  const [ftpsAcceptInvalidCerts, setFtpsAcceptInvalidCerts] = useState(
    seed.ftpsAcceptInvalidCerts,
  );
  // ── 串口（kind=6）：DTO 没有独立串口字段，只能从 address 的 host 部分还原 ──
  const [serialPort, setSerialPort] = useState(seed.serialPort);
  const [serialPorts, setSerialPorts] = useState<string[]>([]);
  // 串口通信参数随连接保存（后端 extra），编辑时回显。
  const [baudRate, setBaudRate] = useState(seed.baudRate);
  const [dataBits, setDataBits] = useState(seed.dataBits);
  const [stopBits, setStopBits] = useState(seed.stopBits);
  const [parity, setParity] = useState<SerialConfig["parity"]>(seed.parity);
  const [flowControl, setFlowControl] = useState<SerialConfig["flowControl"]>(
    seed.flowControl,
  );
  // 表单校验：字段级红字 + 保存时汇总提示。
  const [submitAttempted, setSubmitAttempted] = useState(false);
  const [touched, setTouched] = useState<Record<string, boolean>>({});
  const [testingConn, setTestingConn] = useState(false);
  const [testResult, setTestResult] = useState<{
    ok: boolean;
    message: string;
    logs: string[];
  } | null>(null);
  const [testLogOpen, setTestLogOpen] = useState(true);

  /** 表单跳板机 → 提交 DTO：保存与测试连接共用同一份映射，避免测试路径漏传跳板机。 */
  const buildJumpHostInputs = (): JumpHostInput[] =>
    kind === 0
      ? jumpHosts.map((jh): JumpHostInput => ({
          // 引用模式只传 profileRef；后端据此展开地址与真实 credential_ref，
          // 下面手填的 host/port/username/auth 会被展开结果覆盖。
          profileRef: jh.profileRef.trim() || undefined,
          host: jh.host.trim(),
          port: Number(jh.port.trim() || "22"),
          username: jh.username.trim(),
          auth:
            jh.authKind === "password"
              ? { Password: jh.password }
              : jh.authKind === "privateKey"
                ? {
                    PrivateKey: {
                      content: jh.keyContent,
                      passphrase: jh.keyPassphrase.trim() || null,
                    },
                  }
                : jh.authKind === "ref"
                  ? { Ref: jh.keyRef.trim() }
                  : "Agent",
          // 跳板机自身的代理当前 UI 不暴露；null → serde Option::None。
          proxy: null,
        }))
      : [];

  /** 表单代理 → 提交 DTO（保存与测试连接共用）。 */
  const buildProxyInput = (): NewConnection["proxy"] => {
    if (kind !== 0 || proxyKind < 0 || !proxyHost.trim()) return null;
    return {
      kind: proxyKind === 1 ? "http" : "socks5",
      host: proxyHost.trim(),
      port: proxyPort.trim() || (proxyKind === 1 ? "8080" : "1080"),
      username: proxyUsername,
      password: proxyPassword,
    };
  };

  const runTestConnection = async () => {
    setTestingConn(true);
    setTestResult(null);
    setTestLogOpen(true);
    try {
      const firstKey = keys.find((k) => k.content.trim().length > 0);
      const resolvedAuthMethod =
        kind === 0
          ? authMethod === 3
            ? "agent"
            : authMethod === 2 || (authMethod === 0 && Boolean(firstKey))
              ? "key"
              : "password"
          : (kind === 1 || kind === 5) && authMethod === 2
            ? "ntHash"
            : "password";
      const proxyInput = buildProxyInput();
      const res = await api.testConnection({
        kind,
        profileId: editing?.id,
        host: host.trim(),
        port: Number(port) || 0,
        username: username.trim(),
        password,
        authMethod: resolvedAuthMethod,
        keyContent: firstKey?.content,
        passphrase: firstKey?.passphrase,
        domain: domain.trim(),
        smbShare: smbShare.trim(),
        vncUsernameAuth: vncUserAuth,
        vncTlsPolicy,
        legacyAlgorithms,
        proxy: proxyInput,
        disableProxy: !proxyInput,
        jumpHosts: buildJumpHostInputs(),
        clearJumpHosts: kind === 0 ? clearJumpHosts : false,
        ftps,
        ftpsAcceptInvalidCerts,
        serialPort: serialPort.trim(),
      });
      setTestResult({
        ok: res.ok,
        message: res.message,
        logs: res.logs ?? [],
      });
    } catch (e) {
      setTestResult({
        ok: false,
        message: String(e),
        logs: [`[异常] ${String(e)}`],
      });
    } finally {
      setTestingConn(false);
    }
  };

  // 索引与 kind 对齐：6 串口、7 本地终端均无端口。
  const defaultPorts = ["22", "3389", "5900", "23", "21", "445", "", ""];
  const protoNames = ["SSH", "RDP", "VNC", "Telnet", "FTP", "SMB", "串口"];

  // ── 左侧分区导航（锚点 + 滚动联动）──
  // 菜单显示条件与右侧内容共用同一组判断，避免两处不一致。
  const isSSH = kind === 0;
  // SSH 无协议专属字段；本地终端(7)也没有。其余协议在「协议设置」有内容。
  const showProto = kind !== 0 && kind !== 7;
  const showAdvanced = isSSH; // 其它协议的字段已全部归入「协议设置」，高级仅 SSH 有
  const navSections = [
    { key: "core", label: "连接核心", Icon: Plug, show: true },
    { key: "auth", label: "认证", Icon: KeyRound, show: true },
    { key: "proto", label: "协议设置", Icon: Grid2X2, show: showProto },
    { key: "net", label: "跳板与代理", Icon: Network, show: isSSH },
    { key: "session", label: "会话信息", Icon: Folder, show: true },
    { key: "advanced", label: "高级", Icon: Shield, show: showAdvanced },
  ].filter((s) => s.show);
  const sectionKeys = navSections.map((s) => s.key);
  const [activeSection, setActiveSection] = useState("core");
  const scrollRef = useRef<HTMLDivElement>(null);
  const scrollRafRef = useRef(0);
  // 点击菜单后的高亮锁定期：平滑滚动期间禁止 handleScroll 改写高亮，避免相邻分区误判。
  const navLockRef = useRef(0);

  // 协议切换后若当前高亮分区已不存在，回落到第一个可见分区。
  useEffect(() => {
    if (!sectionKeys.includes(activeSection)) setActiveSection(sectionKeys[0]);
  }, [activeSection, showProto, isSSH, showAdvanced]);

  // Agent 身份列表：只在 SSH + Agent 认证时读取一次（切换协议/认证方式会重新读取）。
  // 已保存的指纹若已不在 agent 中，自动回落为“全部”，避免静默锁死登录。
  useEffect(() => {
    if (kind !== 0 || authMethod !== 3) return;
    let cancelled = false;
    setAgentError("");
    api
      .listAgentIdentities()
      .then((ids) => {
        if (cancelled) return;
        setAgentIds(ids);
        setAgentSelection((cur) => {
          const available = new Set(ids.map((i) => i.fingerprint));
          const kept = [...cur].filter((fp) => available.has(fp));
          return kept.length > 0
            ? new Set(kept)
            : new Set(ids.map((i) => i.fingerprint));
        });
      })
      .catch((e) => {
        if (cancelled) return;
        setAgentIds([]);
        setAgentError(String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [kind, authMethod]);

  /** 点击菜单：滚动定位到对应分区，并立即高亮该项。 */
  const scrollToSection = (key: string) => {
    navLockRef.current = Date.now() + 600; // 锁定 600ms，覆盖平滑滚动动画
    setActiveSection(key);
    scrollRef.current
      ?.querySelector(`#section-${key}`)
      ?.scrollIntoView({ behavior: "smooth", block: "start" });
  };

  /** 右侧滚动时反向联动菜单：只遍历当前实际存在的分区，缺失项不参与判定。 */
  const handleScroll = () => {
    if (Date.now() < navLockRef.current) return; // 点击菜单后的锁定期内不改高亮
    if (scrollRafRef.current) return; // rAF 节流：每帧最多判定一次
    scrollRafRef.current = requestAnimationFrame(() => {
      scrollRafRef.current = 0;
      const c = scrollRef.current;
      if (!c) return;
      const containerTop = c.getBoundingClientRect().top;
      // 判定线取容器高度的 35%：分区顶部进入视口上部即视为"当前分区"。
      // 原先用固定 24px，导致内容不足时最后几个分区顶部永远越不过判定线、
      // 滚到底菜单也不跟随。
      const line = c.clientHeight * 0.35;
      let next = sectionKeys[0];
      for (const key of sectionKeys) {
        const el = c.querySelector(`#section-${key}`);
        if (el && el.getBoundingClientRect().top - containerTop <= line) next = key;
      }
      // 触底时强制高亮最后一项：内容不够长时最后分区顶部可能始终在判定线下方。
      // 点击菜单后的 navLock 已保护平滑滚动期间不被此处误判。
      if (c.scrollTop + c.clientHeight >= c.scrollHeight - 4) {
        next = sectionKeys[sectionKeys.length - 1];
      }
      setActiveSection(next);
    });
  };

  useEffect(
    () => () => {
      if (scrollRafRef.current) cancelAnimationFrame(scrollRafRef.current);
    },
    [],
  );

  type FormField =
    | "host"
    | "port"
    | "group"
    | "username"
    | "ntHash"
    | "privateKey"
    | "proxyHost"
    | "proxyPort"
    | "serial"
    | `certificate-${number}`
    | `jumpHost-${number}-host`
    | `jumpHost-${number}-port`
    | `jumpHost-${number}-username`
    | `jumpHost-${number}-auth`;
  const touch = (key: FormField) => setTouched((t) => ({ ...t, [key]: true }));

  /** 统一校验：RDP/SMB NT hash、主机/端口、分组名、私钥格式、代理端口。 */
  const validate = (): Partial<Record<FormField, string>> => {
    const e: Partial<Record<FormField, string>> = {};
    if (group.trim().length > 40) e.group = "分组名不能超过 40 字符";
    if (kind === 6) {
      if (!serialPort) e.serial = "请选择串口端口";
    } else if (kind !== 7) {
      // 本地终端没有主机/端口。
      if (!host.trim()) e.host = "主机不能为空";
      const effectivePort = port.trim() || defaultPorts[kind];
      if (
        !/^\d+$/.test(effectivePort) ||
        Number(effectivePort) < 1 ||
        Number(effectivePort) > 65535
      ) {
        e.port = "端口须为 1-65535 的数字";
      }
    }
    // 编辑模式凭证不回传：NT hash 留空表示保留原凭证，不校验格式。
    if ((kind === 1 || kind === 5) && authMethod === 2 && !(editing && !password.trim())) {
      if (!username.trim()) e.username = "NT hash 登录需要用户名";
      const normalized = password
        .trim()
        .replace(/^\$NTLM\$:/i, "")
        .replace(/^0x/i, "")
        .replace(/[\s:_-]/g, "");
      if (!/^[0-9a-f]{32}$/i.test(normalized)) {
        e.ntHash = "NT hash 必须为 32 位十六进制（16 字节）";
      }
    }
    if (kind === 0 && (authMethod === 0 || authMethod === 2)) {
      const badKey = keys.find(
        (k) =>
          k.content.trim() &&
          !/^-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----/.test(k.content.trim()),
      );
      if (badKey) {
        e.privateKey = "私钥须以 -----BEGIN ... PRIVATE KEY----- 开头";
      }
      keys.forEach((k, i) => {
        const cert = (k.certificate ?? "").trim();
        if (cert && !cert.includes("cert-v01@openssh.com")) {
          e[`certificate-${i}`] =
            "证书须为 OpenSSH 用户证书（-cert.pub，全文含 cert-v01@openssh.com）";
        }
      });
    }
    if (kind === 0) {
      jumpHosts.forEach((jh, i) => {
        // 引用模式：host/port/username/auth 由后端从被引 SSH profile 展开，无需手填校验。
        if (jh.profileRef.trim()) return;
        if (!jh.host.trim()) e[`jumpHost-${i}-host`] = "跳板机主机不能为空";
        const effectiveJumpPort = jh.port.trim() || "22";
        if (
          !/^\d+$/.test(effectiveJumpPort) ||
          Number(effectiveJumpPort) < 1 ||
          Number(effectiveJumpPort) > 65535
        ) {
          e[`jumpHost-${i}-port`] = "端口须为 1-65535 的数字";
        }
        if (!jh.username.trim()) e[`jumpHost-${i}-username`] = "跳板机用户名不能为空";
        if (jh.authKind === "password" && !jh.password) {
          e[`jumpHost-${i}-auth`] = "请填写跳板机密码";
        } else if (jh.authKind === "privateKey") {
          if (!jh.keyContent.trim()) {
            e[`jumpHost-${i}-auth`] = "请填写或粘贴跳板机私钥";
          } else if (!/^-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----/.test(jh.keyContent.trim())) {
            e[`jumpHost-${i}-auth`] = "私钥须以 -----BEGIN ... PRIVATE KEY----- 开头";
          }
        } else if (jh.authKind === "ref" && !jh.keyRef.trim()) {
          e[`jumpHost-${i}-auth`] = "请填写凭证引用键（keyring key）";
        }
      });
    }
    if (kind === 0 && proxyKind >= 0) {
      if (!proxyHost.trim()) e.proxyHost = "代理主机不能为空";
      const proxyEffectivePort =
        proxyPort.trim() || (proxyKind === 1 ? "8080" : "1080");
      if (
        !/^\d+$/.test(proxyEffectivePort) ||
        Number(proxyEffectivePort) < 1 ||
        Number(proxyEffectivePort) > 65535
      ) {
        e.proxyPort = "代理端口须为 1-65535 的数字";
      }
    }
    return e;
  };
  const errors = validate();
  const errFor = (key: FormField): string | undefined =>
    submitAttempted || touched[key] ? errors[key] : undefined;

  // Esc 关闭；saving 时所有关闭入口（遮罩 / X / 取消 / Esc）都锁定。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !saving && !e.defaultPrevented) onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [saving, onClose]);

  const refreshSerialPorts = () => {
    void api.listSerialPorts().then(setSerialPorts).catch(() => setSerialPorts([]));
  };
  useEffect(refreshSerialPorts, []);

  // 对话框挂载即刷新 SSH profile 列表；加载失败时下拉只保留「手动填写」项。
  useEffect(() => {
    let alive = true;
    void api
      .listJumpCandidates()
      .then((list) => {
        if (alive) setJumpCandidates(list);
      })
      .catch(() => {
        if (alive) setJumpCandidates([]);
      });
    return () => {
      alive = false;
    };
  }, []);

  /** 从文件读取私钥或用户证书（-cert.pub）全文；浏览器预览模式同样可用。 */
  const pickKeyFile = (idx: number, field: "content" | "certificate" = "content") => {
    const input = document.createElement("input");
    input.type = "file";
    input.onchange = () => {
      const file = input.files?.[0];
      if (!file) return;
      const reader = new FileReader();
      reader.onload = () => {
        const text = String(reader.result ?? "");
        setKeys((ks) =>
          ks.map((k, i) => (i === idx ? { ...k, [field]: text } : k)),
        );
        if (field === "content" && !name) setName(file.name.replace(/\.(pem|key|ppk)$/, ""));
      };
      reader.readAsText(file);
    };
    input.click();
  };

  /** 跳板机上移/下移（越界不生效），顺序即 client → 跳板1 → … → 目标。 */
  const moveJump = (i: number, delta: number) => {
    setJumpHosts((js) => {
      const target = i + delta;
      if (target < 0 || target >= js.length) return js;
      const next = [...js];
      const tmp = next[i];
      next[i] = next[target];
      next[target] = tmp;
      return next;
    });
  };

  const save = async () => {
    const found = validate();
    const messages = Object.values(found);
    if (messages.length > 0) {
      setSubmitAttempted(true);
      onToast("error", `请修正表单：${messages.join("；")}`);
      return;
    }
    // RDP 与 SMB 均支持 NT hash（pass-the-hash），两者共用同一套校验。
    const hashMode = (kind === 1 || kind === 5) && authMethod === 2;
    setSaving(true);
    try {
      const g = normalizeGroup(group);
      const conn: NewConnection = {
        name:
          name.trim() ||
          (kind === 6
            ? serialPort.trim() || "串口设备"
            : kind === 7
              ? "本地终端"
              : host.trim() || "localhost"),
        kind,
        // 串口的端口就是 profile 的 host：后端据此写 serial_port 标记。
        // 本地终端保持空 host（不把表单展示用的 127.0.0.1 写进 profile）。
        host: kind === 6 ? serialPort : kind === 7 ? "" : host,
        port: kind === 6 ? "0" : port || defaultPorts[kind],
        username,
        password,
        domain,
        vncUsernameAuth: kind === 2 && vncUserAuth,
        // RDP/SMB: 1 密码 / 2 NT hash；SSH: 0..3 原样；其余协议统一密码。
        authMethod:
          kind === 1 || kind === 5
            ? hashMode ? 2 : 1
            : kind === 0 ? authMethod : 1,
        keys:
          kind === 0
            ? keys
                .filter((k) => k.content.trim())
                .map((k) => ({
                  content: k.content,
                  passphrase: k.passphrase,
                  certificate: k.certificate ?? "",
                }))
            : [],
        proxy: buildProxyInput(),
        initCommands:
          kind === 0
            ? initCommands.split("\n").map((l) => l.trim()).filter(Boolean)
            : [],
        clientBanner: kind === 0 ? banner.trim() : "",
        privacyMode: kind === 0 && privacyMode,
        loginCleanup: kind === 0 && loginCleanup,
        legacyAlgorithms: kind === 0 && legacyAlgorithms,
        // JumpAuth 必须按 Rust externally tagged 枚举外形构造：
        // Agent → "Agent"；Password → { Password }；PrivateKey → { PrivateKey }；Ref → { Ref }。
        jumpHosts: buildJumpHostInputs(),
        // 跳板秘密不回填：空列表默认保留已保存的链，勾选“清除”后才删除。
        clearJumpHosts: kind === 0 ? clearJumpHosts : false,
        vncTlsPolicy: kind === 2 ? vncTlsPolicy : "acceptAny",
        // Agent 身份：全选（或未拿到列表时保留原值）存空串 = 全部；部分选择存逗号分隔指纹。
        // 非 Agent 认证时保留原值（不清除隐藏配置），只有切换协议才清空。
        agentAllowedFingerprints:
          kind === 0
            ? authMethod === 3
              ? agentIds && agentIds.length > 0
                ? agentSelection.size >= agentIds.length
                  ? ""
                  : [...agentSelection].join(",")
                : seed.agentAllowed.join(",")
              : seed.agentAllowed.join(",")
            : "",
        colorDepth: kind === 1 ? colorDepth : 24,
        autoEnableRestrictedAdmin: kind === 1 && hashMode && autoEnableRam,
        rdpResolution: kind === 1 ? rdpResolution : "",
        rdpFps: kind === 1 ? rdpFps : null,
        smbWmi: kind === 5 && smbWmi,
        smbShare: kind === 5 ? smbShare : "",
        ftps: kind === 4 && ftps,
        ftpsAcceptInvalidCerts: kind === 4 && ftps && ftpsAcceptInvalidCerts,
        serial:
          kind === 6
            ? {
                name,
                port: serialPort,
                baudRate,
                dataBits,
                stopBits,
                parity,
                flowControl,
              }
            : undefined,
        group: g,
      };
      // 编辑模式只保存、不自动连接；密码留空由后端保留原凭证。
      const saved = editing
        ? await api.updateProfile(editing.id, conn)
        : await api.createProfile(conn);
      if (g) {
        const groups = readLocalGroups();
        if (!groups.includes(g)) writeLocalGroups([...groups, g]);
      }
      onToast("info", `${editing ? "已更新" : "已保存"}连接: ${saved.name}`);
      // 新建连接：点击保存并连接后立即进入连接中工作区，避免刷新列表期间无反馈。
      if (editing) {
        await onSaved(saved);
        return;
      }
      if (onConnectStart?.(saved) === false) return;
      // 连接不依赖分组和列表刷新。刷新失败也不应中断已保存的连接。
      void onSaved(saved).catch((e) => onToast("error", String(e)));
      // 新建：保存并连接。串口走 connect_serial，其余协议（含本地终端）走通用 connect。
      try {
        if (kind === 6) {
          await api.connectSerial({
            name: saved.name,
            port: serialPort,
            baudRate,
            dataBits,
            stopBits,
            parity,
            flowControl,
          });
        } else {
          // OTP 设置时机：紧邻 connect 之前（不要放在 createProfile 之前）。
          // SSH 握手异步进行，KI 分支读取 JSH_SSH_OTP 后立即
          // 清除，因此紧贴连接调用可最大限度缩短进程级变量的驻留窗口；连接按钮（列表页）
          // 不设置 OTP，因为该变量语义是「仅本次连接使用，用完即清」。
          if (kind === 0 && otp.trim()) {
            await api.setSshOtp(otp.trim());
          }
          await api.connect(saved.id);
        }
      } catch (e) {
        onConnectFail?.(saved);
        throw e;
      }
    } catch (e) {
      onToast("error", String(e));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="fixed inset-0 z-40 grid place-items-center jsh-overlay">
      <div
        tabIndex={-1}
        className="animate-jsh-pop flex h-[min(680px,88vh)] w-[min(720px,calc(100vw-24px))] flex-col overflow-hidden rounded-2xl border border-linehi/60 bg-panel/95 shadow-2xl outline-none backdrop-blur"
        onKeyDown={(e) => {
          if (e.key === "Escape" && !saving) {
            e.preventDefault();
            onClose();
          }
        }}
      >
        {/* ── 固定头部 ── */}
        <div className="flex shrink-0 items-center gap-2.5 border-b border-line/70 px-5 py-3">
          <span className="grid size-8 shrink-0 place-items-center rounded-lg bg-accentdim text-accent">
            <BrandIcon name="connection" className="size-4" />
          </span>
          <div className="min-w-0">
            <div className="text-md font-bold leading-tight">
              {editing ? "编辑连接" : "新建连接"}
            </div>
            <div className="truncate text-2xs text-txt3">
              {editing
                ? "修改连接配置并保存；密码留空表示不修改"
                : "配置连接信息，保存后可立即建立会话"}
            </div>
          </div>
          <div className="flex-1" />
          <button
            aria-label="关闭"
            disabled={saving}
            className="grid size-7 place-items-center rounded-md text-txt2 hover:bg-raised hover:text-txt1 disabled:opacity-40"
            onClick={onClose}
          >
            <X className="size-4" />
          </button>
        </div>

        {/* ── header / body / footer 三段式；body = 协议固定区 + 单栏滚动内容 ── */}
        <div className="flex min-h-0 flex-1 flex-col">
          {/* 协议选择：图标网格（固定，不随下方内容滚动） */}
          <div className="shrink-0 px-5 pt-4">
            <div className="flex items-center pb-1.5">
              <span className="text-2xs text-txt2">协议</span>
              <div className="flex-1" />
              <span className="text-2xs text-txt3">
                切换协议将重置认证方式与默认端口
              </span>
            </div>
            <div className="grid grid-cols-7 gap-1">
              {protoNames.map((label, i) => {
                const Icon = protoIconMeta(
                  label === "串口" ? "SERIAL" : label.toUpperCase(),
                ).icon;
                return (
                  <button
                    key={label}
                    onClick={() => {
                      if (kind !== i) {
                        setKind(i);
                        // authMethod 在 SSH/RDP 语义不同（SSH 2=私钥，RDP 2=NT hash），
                        // 切换协议必须重置，否则会静默误选并错误校验。
                        setAuthMethod(i === 0 ? 0 : 1);
                        setPassword("");
                        setActiveSection("core");
                        scrollRef.current?.scrollTo({ top: 0 });
                      }
                      setPort(defaultPorts[i]);
                    }}
                    className={`flex h-14 flex-col items-center justify-center gap-1 rounded-lg border text-2xs transition ${
                      kind === i
                        ? "border-accent/60 bg-accentdim font-semibold text-accent shadow-sm"
                        : "border-line/70 bg-raised/30 text-txt2 hover:border-linehi hover:bg-raised hover:text-txt1"
                    }`}
                  >
                    <Icon className="size-4" />
                    {label}
                  </button>
                );
              })}
            </div>
          </div>

          {/* ── 两栏：左侧固定分区菜单 + 右侧单栏滚动内容 ── */}
          <div className="flex min-h-0 flex-1">
            <nav
              aria-label="分区导航"
              className="flex w-[132px] shrink-0 flex-col border-r border-line/60 bg-raised/10 px-2 py-1.5"
            >
              <div className="px-2 pb-1.5 text-2xs text-txt3">分区导航</div>
              {navSections.map(({ key, label, Icon }) => (
                <button
                  key={key}
                  type="button"
                  onClick={() => scrollToSection(key)}
                  className={`relative mb-0.5 flex w-full items-center gap-2 rounded-md px-2 py-2 text-left text-xs transition ${
                    activeSection === key
                      ? "bg-accentdim font-semibold text-accent"
                      : "text-txt2 hover:bg-raised hover:text-txt1"
                  }`}
                >
                  {activeSection === key && (
                    <span className="absolute left-0 top-1/2 h-4 w-0.5 -translate-y-1/2 rounded-r bg-accent" />
                  )}
                  <Icon className="size-3.5 shrink-0" />
                  <span className="truncate">{label}</span>
                </button>
              ))}
            </nav>

            <div
              ref={scrollRef}
              onScroll={handleScroll}
              className="min-h-0 flex-1 overflow-y-auto px-5 pb-2 pt-1"
            >
            {/* ① 连接核心：主机 / 端口 / 用户名，首屏最纯粹 */}
            <SectionTitle id="section-core">连接核心</SectionTitle>
            <SectionPane>
              {kind !== 6 && kind !== 7 ? (
                <>
                  <div className="flex gap-2.5 pt-1">
                    <div className="min-w-0 flex-1">
                      <Label tight>主机</Label>
                      <Field
                        placeholder="192.168.1.10"
                        value={host}
                        onChange={setHost}
                        error={errFor("host")}
                        onBlur={() => touch("host")}
                      />
                    </div>
                    <div className="w-24">
                      <Label tight>端口</Label>
                      <Field
                        placeholder={defaultPorts[kind]}
                        value={port}
                        onChange={setPort}
                        error={errFor("port")}
                        onBlur={() => touch("port")}
                      />
                    </div>
                  </div>
                  <Label tight>用户名</Label>
                  <Field
                    placeholder="root"
                    value={username}
                    onChange={setUsername}
                    error={errFor("username")}
                    onBlur={() => touch("username")}
                  />
                </>
              ) : (
                <div className="pt-1 text-2xs leading-relaxed text-txt3">
                  {kind === 6
                    ? "串口直连无需主机与用户名，端口及通信参数请在「协议设置」中配置。"
                    : "本地终端使用系统默认 shell，无需主机、端口或认证配置。"}
                </div>
              )}
            </SectionPane>

            {/* ② 认证：认证方式切换与对应凭证 */}
            <SectionTitle id="section-auth" className="pt-3">认证</SectionTitle>
            <SectionPane>
            {editing && (
              <div className="mb-2 rounded-md border border-line bg-raised/40 px-2.5 py-1.5 text-2xs leading-relaxed text-txt3">
                凭证不会回传前端：密码留空表示不修改（私钥同样留空保留原凭证）。
              </div>
            )}
            {/* 认证方式与凭证：按协议与 mode 动态显示 */}
            {kind !== 6 && kind !== 7 && (
              <>
              {/* SSH：自动 / 密码 / 私钥 / Agent */}
              {kind === 0 && (
                <>
                  <Label tight>认证方式</Label>
                  <Segmented
                    options={[
                      { label: "自动", icon: KeyRound, value: 0 },
                      { label: "密码", icon: LockKeyhole, value: 1 },
                      { label: "私钥", icon: FileKey2, value: 2 },
                      { label: "Agent", icon: KeyRound, value: 3 },
                    ]}
                    value={authMethod}
                    onChange={(next) => {
                      setAuthMethod(next);
                      setCertOpenFor(null);
                      if (next === 2) {
                        setKeys((ks) =>
                          ks.length === 0
                            ? [{ content: "", passphrase: "", certificate: "" }]
                            : ks,
                        );
                      } else {
                        // 离开「私钥」模式时清掉未填写的空白占位项，避免切回「自动」后子面板仍展开残留。
                        setKeys((ks) =>
                          ks.filter(
                            (k) =>
                              k.content.trim().length > 0 ||
                              k.passphrase.trim().length > 0 ||
                              (k.certificate ?? "").trim().length > 0,
                          ),
                        );
                      }
                    }}
                  />
                  {authMethod === 0 && (
                    <div className="pt-1.5 text-2xs leading-relaxed text-txt3">
                      按服务端 advertised methods 协商：私钥 → Agent → 密码 →
                      keyboard-interactive。
                    </div>
                  )}
                  {(authMethod === 0 || authMethod === 1) && (
                    <>
                      <Label tight>密码</Label>
                      <Field
                        placeholder="明文仅加密存入凭证后端，不落盘"
                        value={password}
                        onChange={setPassword}
                        password
                      />
                    </>
                  )}
                  {(authMethod === 0 || authMethod === 2) && (
                    <>
                      <div className="flex items-center pt-2.5">
                        <span className="text-2xs text-txt2">
                          私钥（OpenSSH / PEM，按序协商）
                          {keys.length > 1 ? ` · 已添加 ${keys.length} 把` : ""}
                        </span>
                        <Hint text="支持多把私钥按添加顺序自动协商；每把密钥可附加 OpenSSH 用户证书（-cert.pub）。" />
                      </div>
                      <div className="flex flex-col gap-2 pt-1">
                        {keys.map((k, i) => (
                          <div key={i} className="rounded-md border border-line bg-input p-2">
                            <div className="flex items-center gap-1.5 pb-1.5">
                              <FileKey2 className="size-3.5 text-accent" />
                              <span className="text-2xs text-txt2">
                                密钥 {i + 1}
                                {k.content ? ` · ${k.content.split("\n")[0].slice(0, 40)}…` : ""}
                              </span>
                              <div className="flex-1" />
                              <button
                                className="text-2xs text-accent hover:underline"
                                onClick={() => pickKeyFile(i)}
                              >
                                选择文件
                              </button>
                              <button
                                className="text-2xs text-txt3 hover:text-danger"
                                onClick={() => {
                                  setCertOpenFor(null);
                                  setKeys((ks) => ks.filter((_, j) => j !== i));
                                }}
                              >
                                移除
                              </button>
                            </div>
                            <textarea
                              placeholder="-----BEGIN OPENSSH PRIVATE KEY-----（粘贴或选择文件）"
                              value={k.content}
                              onChange={(e) =>
                                setKeys((ks) =>
                                  ks.map((x, j) => (j === i ? { ...x, content: e.target.value } : x)),
                                )
                              }
                              className="h-16 w-full resize-none rounded bg-termbg p-1.5 font-mono text-2xs text-onterm outline-none placeholder:text-txt3"
                            />
                            <FieldError text={errFor("privateKey")} />
                            <PasswordInput
                              wrapperClassName="mt-1.5"
                              placeholder="私钥口令（可选）"
                              value={k.passphrase}
                              onChange={(next) =>
                                setKeys((ks) =>
                                  ks.map((x, j) => (j === i ? { ...x, passphrase: next } : x)),
                                )
                              }
                              inputClassName="h-7 w-full rounded border border-line bg-input px-2 text-xs outline-none placeholder:text-txt3 focus:border-accent"
                            />
                            <button
                              type="button"
                              className="mt-1.5 flex items-center gap-1 text-2xs text-txt3 hover:text-accent"
                              onClick={() => setCertOpenFor(certOpenFor === i ? null : i)}
                            >
                              {certOpenFor === i ? (
                                <ChevronDown className="size-3" />
                              ) : (
                                <ChevronRight className="size-3" />
                              )}
                              证书文件（-cert.pub，可选）
                              {k.certificate?.trim() ? " · 已填写" : ""}
                            </button>
                            {certOpenFor === i && (
                              <div className="pt-1">
                                <div className="flex items-center pb-1">
                                  <span className="text-2xs text-txt3">
                                    OpenSSH 用户证书全文（粘贴或选择文件）
                                  </span>
                                  <div className="flex-1" />
                                  <button
                                    type="button"
                                    className="text-2xs text-accent hover:underline"
                                    onClick={() => pickKeyFile(i, "certificate")}
                                  >
                                    选择证书文件
                                  </button>
                                </div>
                                <textarea
                                  placeholder="ssh-ed25519-cert-v01@openssh.com AAAA..."
                                  value={k.certificate ?? ""}
                                  onChange={(e) =>
                                    setKeys((ks) =>
                                      ks.map((x, j) =>
                                        j === i ? { ...x, certificate: e.target.value } : x,
                                      ),
                                    )
                                  }
                                  onBlur={() => touch(`certificate-${i}`)}
                                  className="h-14 w-full resize-none rounded bg-termbg p-1.5 font-mono text-2xs text-onterm outline-none placeholder:text-txt3"
                                />
                                <FieldError text={errFor(`certificate-${i}`)} />
                                <div className="pt-0.5 text-2xs leading-relaxed text-txt3">
                                  留空则退化为裸公钥认证；填写后按 OpenSSH 证书身份认证。
                                </div>
                              </div>
                            )}
                          </div>
                        ))}
                        <button
                          className="flex h-7 items-center justify-center gap-1 rounded-md border border-dashed border-linehi text-xs text-txt2 hover:border-accent hover:text-accent"
                          onClick={() => {
                            setCertOpenFor(null);
                            setKeys((ks) => [...ks, { content: "", passphrase: "", certificate: "" }]);
                          }}
                        >
                          <Plus className="size-3.5" />
                          添加私钥
                        </button>
                      </div>
                    </>
                  )}
                  {authMethod === 3 && (
                    <>
                      <div className="mt-2.5 flex items-center gap-2 rounded-md border border-line bg-input px-2.5 py-2 text-2xs text-txt2">
                        <KeyRound className="size-3.5 shrink-0 text-accent" />
                        使用本机 ssh-agent 中的身份，无需在客户端保存私钥。
                      </div>
                      <div className="mt-2 rounded-md border border-line bg-input px-2.5 py-2">
                        <div className="flex items-center gap-2 pb-1.5">
                          <span className="text-2xs font-medium text-txt2">
                            Agent 身份（默认全部）
                          </span>
                          {agentIds && agentIds.length > 0 && (
                            <>
                              <button
                                type="button"
                                className="text-2xs text-accent hover:underline"
                                onClick={() =>
                                  setAgentSelection(new Set(agentIds.map((i) => i.fingerprint)))
                                }
                              >
                                全选
                              </button>
                              <button
                                type="button"
                                className="text-2xs text-txt3 hover:underline"
                                onClick={() => setAgentSelection(new Set())}
                              >
                                全不选
                              </button>
                            </>
                          )}
                          <span className="flex-1" />
                          <span className="text-2xs text-txt3">
                            {agentIds === null
                              ? "读取中…"
                              : agentSelection.size === 0
                                ? "未选择 = 全部"
                                : `已选 ${agentSelection.size} / ${agentIds.length}`}
                          </span>
                        </div>
                        {agentError ? (
                          <div className="text-2xs leading-relaxed text-warn">
                            无法读取 ssh-agent 身份：{agentError}
                            <span className="block text-txt3">
                              不影响其它认证方式；保存后 Agent 认证会尝试全部身份。
                            </span>
                          </div>
                        ) : agentIds === null ? (
                          <div className="text-2xs text-txt3">正在连接 ssh-agent…</div>
                        ) : agentIds.length === 0 ? (
                          <div className="text-2xs text-txt3">
                            ssh-agent 中没有身份（可用 ssh-add 添加，或改用私钥认证）。
                          </div>
                        ) : (
                          <div className="flex max-h-40 flex-col gap-1 overflow-y-auto">
                            {agentIds.map((id) => (
                              <label
                                key={id.fingerprint}
                                className="flex cursor-pointer items-start gap-2 rounded px-1 py-0.5 text-2xs hover:bg-raised/60"
                                title={id.fingerprint}
                              >
                                <input
                                  type="checkbox"
                                  className="mt-0.5 accent-accent"
                                  checked={agentSelection.has(id.fingerprint)}
                                  onChange={(e) =>
                                    setAgentSelection((cur) => {
                                      const next = new Set(cur);
                                      if (e.target.checked) next.add(id.fingerprint);
                                      else next.delete(id.fingerprint);
                                      return next;
                                    })
                                  }
                                />
                                <span className="min-w-0 flex-1">
                                  <span className="block truncate font-mono text-txt1">
                                    {id.fingerprint}
                                  </span>
                                  <span className="block truncate text-txt3">
                                    {id.algorithm}
                                    {id.certificate ? " · 证书" : ""}
                                    {id.comment ? ` · ${id.comment}` : ""}
                                  </span>
                                </span>
                              </label>
                            ))}
                          </div>
                        )}
                      </div>
                    </>
                  )}
                </>
              )}

              {/* RDP / SMB：密码或 NT hash */}
              {(kind === 1 || kind === 5) && (
                <>
                  <Label tight>认证方式</Label>
                  <Segmented
                    options={[
                      { label: "密码", icon: LockKeyhole, value: 1 },
                      { label: "NT hash", icon: FileKey2, value: 2 },
                    ]}
                    value={authMethod === 2 ? 2 : 1}
                    onChange={(v) => setAuthMethod(v)}
                  />
                  <Label tight>
                    {authMethod === 2
                      ? "NT hash（32 位十六进制，支持 $NTLM$: 前缀）"
                      : kind === 1
                        ? "密码"
                        : "密码（SMB2/3 认证）"}
                    {kind === 5 && (
                      <Hint text="SMB 支持 pass-the-hash：NT hash 直接参与 NTLMv2 认证，无需明文密码。连接后显示文件面板，可浏览/读写共享文件。" />
                    )}
                  </Label>
                  <Field
                    placeholder={
                      authMethod === 2
                        ? "32ed87bdb5fdc5e9cba88547376818d4"
                        : "明文仅加密存入凭证后端，不落盘"
                    }
                    value={password}
                    onChange={setPassword}
                    password={authMethod !== 2}
                    mono={authMethod === 2}
                    error={errFor("ntHash")}
                    onBlur={() => touch("ntHash")}
                  />
                  {authMethod === 2 && (
                    <div className="pt-1.5 text-2xs leading-relaxed text-txt3">
                      通过 NLA/NTLM 直接使用 NT hash 认证（pass-the-hash），不发送明文密码；目标需启用 NLA。
                    </div>
                  )}
                  {kind === 1 && authMethod === 2 && (
                    <div className="mt-2 rounded-md border border-line bg-input px-2.5 py-2">
                      <label className="flex cursor-pointer items-center gap-2 text-2xs font-medium text-txt2">
                        <input
                          type="checkbox"
                          className="accent-accent"
                          checked={autoEnableRam}
                          onChange={(e) => setAutoEnableRam(e.target.checked)}
                        />
                        连接前自动启用受限管理员（直接修改目标注册表）
                      </label>
                      <div className="pt-1.5 text-2xs leading-relaxed text-txt3">
                        前置条件：目标 445 可达、Remote Registry 服务运行、当前账号为本地管理员。
                        动作经 SMB/MS-RRP 写入并回读验证，会记入本机 commands.log（SERVER-CHANGE）；
                        失败会中止本次 RDP 连接，可取消勾选后重试。
                      </div>
                    </div>
                  )}
                </>
              )}

              {/* VNC：仅密码 */}
              {kind === 2 && (
                <>
                  <Label tight>VNC 密码</Label>
                  <Field
                    placeholder="VNC Auth / VeNCrypt Plain 密码"
                    value={password}
                    onChange={setPassword}
                    password
                  />
                </>
              )}

              {/* FTP：登录密码 */}
              {kind === 4 && (
                <>
                  <Label tight>密码（FTP 登录用）</Label>
                  <Field
                    placeholder="明文仅加密存入凭证后端，不落盘"
                    value={password}
                    onChange={setPassword}
                    password
                  />
                </>
              )}

              {/* Telnet：可选密码 */}
              {kind === 3 && (
                <>
                  <Label tight>密码（可选）</Label>
                  <Field
                    placeholder="Telnet 为明文协议，请勿使用重要凭证"
                    value={password}
                    onChange={setPassword}
                    password
                  />
                </>
              )}
              </>
            )}
              {kind === 6 && (
                <div className="pt-1 text-2xs leading-relaxed text-txt3">
                  串口直连不涉及认证凭证。
                </div>
              )}
            </SectionPane>

            {/* ③ 协议设置：仅放各协议专属字段 */}
            {showProto && (
              <>
                <SectionTitle id="section-proto" className="pt-3">协议设置</SectionTitle>
                <SectionPane>
                  {kind === 6 ? (
                    <>
                  <Label tight>端口</Label>
                  <div className="flex gap-2">
                    <select
                      className={`${inputCls} h-8 min-w-0 flex-1`}
                      value={serialPort}
                      onChange={(e) => setSerialPort(e.target.value)}
                    >
                      <option value="">选择串口…</option>
                      {serialPorts.map((p) => (
                        <option key={p} value={p}>
                          {p}
                        </option>
                      ))}
                    </select>
                    <button
                      title="刷新端口列表"
                      onClick={refreshSerialPorts}
                      className="grid size-8 shrink-0 place-items-center rounded-md border border-line bg-raised text-txt2 hover:border-accent hover:text-accent"
                    >
                      <BrandIcon name="refresh" className="size-3.5" />
                    </button>
                  </div>
                  <FieldError text={errFor("serial")} />
                  <div className="grid grid-cols-2 gap-x-2.5 gap-y-1 pt-1">
                    <div>
                      <Label tight>波特率</Label>
                      <select
                        className={`${inputCls} h-8`}
                        value={baudRate}
                        onChange={(e) => setBaudRate(Number(e.target.value))}
                      >
                        {[9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600].map(
                          (b) => (
                            <option key={b} value={b}>
                              {b}
                            </option>
                          ),
                        )}
                      </select>
                    </div>
                    <div>
                      <Label tight>数据位</Label>
                      <select
                        className={`${inputCls} h-8`}
                        value={dataBits}
                        onChange={(e) => setDataBits(Number(e.target.value))}
                      >
                        {[5, 6, 7, 8].map((n) => (
                          <option key={n} value={n}>
                            {n}
                          </option>
                        ))}
                      </select>
                    </div>
                    <div>
                      <Label tight>停止位</Label>
                      <select
                        className={`${inputCls} h-8`}
                        value={stopBits}
                        onChange={(e) => setStopBits(Number(e.target.value))}
                      >
                        {[1, 1.5, 2].map((n) => (
                          <option key={n} value={n}>
                            {n}
                          </option>
                        ))}
                      </select>
                    </div>
                    <div>
                      <Label tight>校验位</Label>
                      <select
                        className={`${inputCls} h-8`}
                        value={parity}
                        onChange={(e) => setParity(e.target.value as SerialConfig["parity"])}
                      >
                        <option value="none">None（无）</option>
                        <option value="even">Even（偶）</option>
                        <option value="odd">Odd（奇）</option>
                      </select>
                    </div>
                    <div className="col-span-2">
                      <Label tight>流控</Label>
                      <select
                        className={`${inputCls} h-8`}
                        value={flowControl}
                        onChange={(e) =>
                          setFlowControl(e.target.value as SerialConfig["flowControl"])
                        }
                      >
                        <option value="none">None（无）</option>
                        <option value="software">Software（XON/XOFF）</option>
                        <option value="hardware">Hardware（RTS/CTS）</option>
                      </select>
                    </div>
                  </div>
                  <div className="pt-1.5 text-2xs leading-relaxed text-txt3">
                    串口直连使用本机设备（如 COM3 / /dev/ttyUSB0），参数需与目标设备一致。
                  </div>
                    </>
                  ) : (
                    <>
                      {/* 协议专属参数：RDP 域名 / VNC 认证 / FTPS / SMB 共享名 */}
                      {/* RDP 域名（本地账号留空） */}
                      {kind === 1 && (
                        <>
                          <Label tight>域名（本地账号留空）</Label>
                          <Field placeholder="CORP" value={domain} onChange={setDomain} />
                        </>
                      )}
                      {/* VNC 用户名认证（TLS 策略也在本分区） */}
                      {kind === 2 && (
                        <label className="flex cursor-pointer items-center gap-2 pt-2.5 text-2xs text-txt2">
                          <input
                            type="checkbox"
                            checked={vncUserAuth}
                            onChange={(e) => setVncUserAuth(e.target.checked)}
                            className="accent-accent"
                          />
                          <span>用户名 + 密码认证（VeNCrypt Plain）</span>
                          <Hint text="不勾选时仅使用密码 VNC Auth；勾选后使用上方通用用户名与 VNC 密码进行 VeNCrypt Plain 认证。" />
                        </label>
                      )}
                      {/* FTP：FTPS 开关（证书信任选项也在本分区） */}
                      {kind === 4 && (
                        <label className="flex cursor-pointer items-center gap-2 pt-2.5 text-2xs text-txt2">
                          <input
                            type="checkbox"
                            checked={ftps}
                            onChange={(e) => {
                              setFtps(e.target.checked);
                              if (!e.target.checked) setFtpsAcceptInvalidCerts(false);
                            }}
                            className="accent-accent"
                          />
                          <span>FTPS（显式 TLS：AUTH TLS + PBSZ 0 + PROT P）</span>
                          <Hint text="默认不勾选为明文 FTP；勾选后启用显式 TLS（AUTH TLS + PROT P），下方会出现「信任自签 / 无效证书」选项（仅测试用）。" />
                        </label>
                      )}
                      {/* SMB 共享名与 WMI 终端开关（NT hash 见「认证」分区） */}
                      {kind === 5 && (
                        <>
                          <Label tight>共享名（可选）</Label>
                          <Field
                            placeholder="Users（留空自动选择第一个可用共享）"
                            value={smbShare}
                            onChange={setSmbShare}
                          />
                          <label className="flex cursor-pointer items-center gap-2 pt-1.5 text-2xs text-txt2">
                            <input
                              type="checkbox"
                              className="accent-accent"
                              checked={smbWmi}
                              onChange={(e) => setSmbWmi(e.target.checked)}
                            />
                            <span>启用 WMI 终端页面</span>
                            <Hint text="常规 SMB 连接默认仅居中显示文件浏览/编辑界面，不打开空白终端；勾选后在右侧同时打开 WMI 终端页面。" />
                          </label>
                        </>
                      )}
                      {/* VNC TLS 策略 */}
                      {kind === 2 && (
                        <div>
                          <Label tight>TLS 证书校验</Label>
                          <div className="flex items-center gap-1">
                            <select
                              className={`${inputCls} h-8 min-w-0 flex-1`}
                              value={vncTlsPolicy}
                              onChange={(e) =>
                                setVncTlsPolicy(e.target.value as "acceptAny" | "systemRoots")
                              }
                            >
                              <option value="acceptAny">接受任意（默认，兼容自签）</option>
                              <option value="systemRoots">系统根校验（证书链 + 主机名）</option>
                            </select>
                            <Hint text="「接受任意」可连接自签 TLS 的 VNC 服务，但无法抵御中间人攻击；生产环境建议选择「系统根校验」，此时服务端证书须受系统信任且与主机名匹配。" />
                          </div>
                        </div>
                      )}
                      {/* FTPS 证书信任 */}
                      {kind === 4 && ftps && (
                        <label className="flex cursor-pointer items-center gap-2 pt-1 text-2xs text-txt2">
                          <input
                            type="checkbox"
                            className="accent-accent"
                            checked={ftpsAcceptInvalidCerts}
                            onChange={(e) => setFtpsAcceptInvalidCerts(e.target.checked)}
                          />
                          <span>信任自签 / 无效证书（仅测试用）</span>
                          <Hint text="默认严格校验证书链与主机名；勾选后跳过证书校验，存在中间人攻击风险。" />
                        </label>
                      )}
                      {/* RDP 色彩模式 */}
                      {kind === 1 && (
                        <>
                          <Label tight>色彩模式</Label>
                          <Segmented
                            options={[
                              { label: "8 位", value: 8 },
                              { label: "16 位", value: 16 },
                              { label: "24 位", value: 24 },
                              { label: "32 位", value: 32 },
                            ]}
                            value={colorDepth}
                            onChange={(v) => setColorDepth(v)}
                          />
                          {/* RDP 会话规格：连接级覆盖；空 = 跟随全局设置。 */}
                          <div className="flex items-center gap-1 pt-2">
                            <Label tight>会话规格</Label>
                            <Hint text="仅本连接生效：分辨率在连接/重连时协商，帧率上限对画面上屏即时生效。「跟随窗口」依赖服务端 DisplayControl，不支持时保持连接尺寸并等比缩放。留空 = 跟随设置 → 界面 → 图形。" />
                          </div>
                          <div className="flex gap-2">
                            <select
                              className={`${inputCls} h-8 min-w-0 flex-1`}
                              value={rdpResolution}
                              onChange={(e) => setRdpResolution(e.target.value)}
                            >
                              <option value="">分辨率：跟随全局</option>
                              <option value="1280x720">1280×720</option>
                              <option value="1600x900">1600×900</option>
                              <option value="1920x1080">1920×1080</option>
                              <option value="window">跟随窗口</option>
                            </select>
                            <select
                              className={`${inputCls} h-8 !w-36 shrink-0`}
                              value={rdpFps ?? ""}
                              onChange={(e) =>
                                setRdpFps(e.target.value ? Number(e.target.value) : null)
                              }
                            >
                              <option value="">帧率：跟随全局</option>
                              <option value="30">30 fps</option>
                              <option value="60">60 fps</option>
                            </select>
                          </div>
                        </>
                      )}
                      {kind === 3 && (
                        <div className="pt-1 text-2xs leading-relaxed text-txt3">
                          Telnet 无协议专属参数；连接地址与凭证请在「连接核心」「认证」中配置。
                        </div>
                      )}
                    </>
                  )}
                </SectionPane>
              </>
            )}

            {/* ④ 跳板与代理：SSH 的连接路径 */}
            {isSSH && (
              <>
                <SectionTitle id="section-net" className="pt-3">跳板与代理</SectionTitle>
                <SectionPane>
                  <div className="flex items-center">
                    <span className="text-2xs text-txt2">代理</span>
                    <Hint text="隐私登录：启用代理后，服务端只记录代理出口 IP，不暴露客户端真实地址。" />
                  </div>
                  <div className="pt-1">
                    <Segmented
                      options={[
                        { label: "直连", value: -1 },
                        { label: "SOCKS5", value: 0 },
                        { label: "HTTP", value: 1 },
                      ]}
                      value={proxyKind}
                      onChange={setProxyKind}
                    />
                  </div>
                  {proxyKind >= 0 && (
                    <div className="mt-2 flex flex-col gap-1.5 rounded-md border border-line bg-input p-2.5">
                      <div className="flex gap-2">
                        <input
                          className={`${inputCls} h-7 min-w-0 flex-1`}
                          placeholder="代理主机（如 127.0.0.1）"
                          value={proxyHost}
                          onChange={(e) => setProxyHost(e.target.value)}
                          onBlur={() => touch("proxyHost")}
                        />
                        <input
                          className={`${inputCls} h-7 !w-24 shrink-0 font-mono`}
                          placeholder={proxyKind === 1 ? "8080" : "1080"}
                          value={proxyPort}
                          onChange={(e) => setProxyPort(e.target.value)}
                          onBlur={() => touch("proxyPort")}
                        />
                      </div>
                      <FieldError text={errFor("proxyHost") ?? errFor("proxyPort")} />
                      <div className="grid grid-cols-2 gap-2">
                        <input
                          className={`${inputCls} h-7`}
                          placeholder="代理用户名（可选）"
                          autoComplete="off"
                          value={proxyUsername}
                          onChange={(e) => setProxyUsername(e.target.value)}
                        />
                        <PasswordInput
                          inputClassName={`${inputCls} h-7`}
                          placeholder="代理密码（可选）"
                          value={proxyPassword}
                          onChange={setProxyPassword}
                        />
                      </div>
                      <div className="text-2xs text-txt3">
                        代理凭据仅存入凭证后端，不落明文。
                      </div>
                    </div>
                  )}
                  {/* OTP 与跳板机链同属连接路径，按需展开 */}
                  <button
                    type="button"
                    onClick={() => setSshAdvancedOpen((v) => !v)}
                    className="mt-3 flex h-8 w-full items-center gap-1.5 rounded-md border border-line bg-raised px-2.5 text-xs text-txt2 hover:border-accent hover:text-accent"
                  >
                    {sshAdvancedOpen ? (
                      <ChevronDown className="size-3.5" />
                    ) : (
                      <ChevronRight className="size-3.5" />
                    )}
                    OTP / 跳板机链（可选）
                    {(otp.trim() || jumpHosts.length > 0) && (
                      <span className="ml-auto font-mono text-2xs text-accent">
                        {[otp.trim() ? "OTP" : "", jumpHosts.length ? `${jumpHosts.length} 跳` : ""]
                          .filter(Boolean)
                          .join(" · ")}
                      </span>
                    )}
                  </button>
                  {sshAdvancedOpen && (
                    <div className="flex flex-col pt-1">
                      <Label tight>一次性 OTP（多因素认证，可选）</Label>
                      <Field
                        placeholder="仅用于本次键盘交互认证，留空则不用"
                        value={otp}
                        onChange={setOtp}
                      />
                      <div className="pt-1 text-2xs leading-relaxed text-txt3">
                        仅「保存并连接」时生效，服务端读取一次后立即清除。
                      </div>

                      <div className="flex items-center pt-3">
                        <span className="text-2xs text-txt2">跳板机链（可选）</span>
                        <div className="flex-1" />
                        <button
                          type="button"
                          className="flex items-center gap-1 text-2xs text-accent hover:underline"
                          onClick={() => setJumpHosts((js) => [...js, emptyJumpHost()])}
                        >
                          <Plus className="size-3" />
                          添加跳板机
                        </button>
                        <Hint text="按顺序 client → 跳板1 → … → 目标，可用上下箭头调整顺序。" />
                      </div>
                      {editing && seed.jumpHostCount > 0 && jumpHosts.length === 0 && (
                        <label className="mt-1 flex items-center gap-2 text-2xs text-txt2">
                          <input
                            type="checkbox"
                            className="accent-accent"
                            checked={clearJumpHosts}
                            onChange={(e) => setClearJumpHosts(e.target.checked)}
                          />
                          清除已保存的 {seed.jumpHostCount} 级跳板机链（跳板秘密不回填；不勾选保持
                          不变）
                        </label>
                      )}
                      {jumpHosts.map((jh, i) => (
                        <div key={i} className="mt-1.5 rounded-md border border-line bg-input p-2">
                          <div className="flex items-center gap-1 pb-1.5">
                            <span className="text-2xs text-txt2">跳板 {i + 1}</span>
                            <div className="flex-1" />
                            <button
                              type="button"
                              title="上移"
                              disabled={i === 0}
                              onClick={() => moveJump(i, -1)}
                              className="grid size-6 place-items-center rounded text-txt3 hover:bg-raised hover:text-accent disabled:opacity-30"
                            >
                              <ArrowUp className="size-3.5" />
                            </button>
                            <button
                              type="button"
                              title="下移"
                              disabled={i === jumpHosts.length - 1}
                              onClick={() => moveJump(i, 1)}
                              className="grid size-6 place-items-center rounded text-txt3 hover:bg-raised hover:text-accent disabled:opacity-30"
                            >
                              <ArrowDown className="size-3.5" />
                            </button>
                            <button
                              type="button"
                              title="移除该跳板机"
                              onClick={() => setJumpHosts((js) => js.filter((_, j) => j !== i))}
                              className="grid size-6 place-items-center rounded text-txt3 hover:bg-raised hover:text-danger"
                            >
                              <Trash2 className="size-3.5" />
                            </button>
                          </div>
                          {/* Termius Host Chaining：引用已保存的 SSH 连接作为跳板 */}
                          <div className="flex items-center gap-1.5 pb-1.5">
                            <span className="shrink-0 text-2xs text-txt3">引用 SSH 连接</span>
                            <select
                              className={`${inputCls} h-7`}
                              value={jh.profileRef}
                              onChange={(e) => {
                                const id = e.target.value;
                                setJumpHosts((js) =>
                                  js.map((x, j) =>
                                    j === i
                                      ? {
                                          ...x,
                                          profileRef: id,
                                          // 引用模式下凭证来自被引连接；keyRef 复用现有 ref
                                          // 校验路径，后端保存时会用真实 credential_ref 覆盖。
                                          authKind: id ? "ref" : "agent",
                                          keyRef: id,
                                        }
                                      : x,
                                  ),
                                );
                              }}
                            >
                              <option value="">不引用（手动填写）</option>
                              {jumpCandidates.map((c) => (
                                <option key={c.id} value={c.id}>
                                  {c.name} — {c.address}
                                  {c.username ? ` (${c.username})` : ""}
                                </option>
                              ))}
                            </select>
                          </div>
                          {jh.profileRef.trim() ? (
                            <div className="rounded border border-dashed border-line px-2 py-1.5 text-2xs text-txt2">
                              来自：
                              <span className="text-accent">
                                {jumpCandidates.find((x) => x.id === jh.profileRef.trim())?.name ??
                                  jh.profileRef}
                              </span>{" "}
                              <span className="font-mono">
                                {jumpCandidates.find((x) => x.id === jh.profileRef.trim())?.address ?? ""}
                              </span>
                              {jumpCandidates.find((x) => x.id === jh.profileRef.trim())?.username
                                ? ` · ${jumpCandidates.find((x) => x.id === jh.profileRef.trim())?.username}`
                                : ""}
                              <div className="mt-0.5 text-2xs text-txt3">
                                地址、用户名与凭证均取自该连接，无需手填；凭证随其更新。
                              </div>
                            </div>
                          ) : (
                            <>
                              <div className="flex gap-1.5">
                                <div className="min-w-0 flex-1">
                                  <input
                                    className={`${inputCls} h-7`}
                                    placeholder="跳板机主机"
                                    value={jh.host}
                                    onChange={(e) =>
                                      setJumpHosts((js) =>
                                        js.map((x, j) => (j === i ? { ...x, host: e.target.value } : x)),
                                      )
                                    }
                                    onBlur={() => touch(`jumpHost-${i}-host`)}
                                  />
                                  <FieldError text={errFor(`jumpHost-${i}-host`)} />
                                </div>
                                <div className="w-20 shrink-0">
                                  <input
                                    className={`${inputCls} h-7 font-mono`}
                                    placeholder="22"
                                    value={jh.port}
                                    onChange={(e) =>
                                      setJumpHosts((js) =>
                                        js.map((x, j) => (j === i ? { ...x, port: e.target.value } : x)),
                                      )
                                    }
                                    onBlur={() => touch(`jumpHost-${i}-port`)}
                                  />
                                  <FieldError text={errFor(`jumpHost-${i}-port`)} />
                                </div>
                                <div className="min-w-0 flex-1">
                                  <input
                                    className={`${inputCls} h-7`}
                                    placeholder="用户名"
                                    value={jh.username}
                                    onChange={(e) =>
                                      setJumpHosts((js) =>
                                        js.map((x, j) => (j === i ? { ...x, username: e.target.value } : x)),
                                      )
                                    }
                                    onBlur={() => touch(`jumpHost-${i}-username`)}
                                  />
                                  <FieldError text={errFor(`jumpHost-${i}-username`)} />
                                </div>
                              </div>
                              <select
                                className={`${inputCls} mt-1.5 h-7`}
                                value={jh.authKind}
                                onChange={(e) =>
                                  setJumpHosts((js) =>
                                    js.map((x, j) =>
                                      j === i ? { ...x, authKind: e.target.value as JumpAuthKind } : x,
                                    ),
                                  )
                                }
                              >
                                <option value="agent">Agent（ssh-agent）</option>
                                <option value="password">密码</option>
                                <option value="privateKey">私钥</option>
                                <option value="ref">引用凭证（keyring key）</option>
                              </select>
                              {jh.authKind === "password" && (
                                <PasswordInput
                                  wrapperClassName="mt-1.5"
                                  inputClassName={`${inputCls} h-7`}
                                  placeholder="跳板机密码"
                                  value={jh.password}
                                  onChange={(next) =>
                                    setJumpHosts((js) =>
                                      js.map((x, j) => (j === i ? { ...x, password: next } : x)),
                                    )
                                  }
                                />
                              )}
                              {jh.authKind === "privateKey" && (
                                <>
                                  <textarea
                                    className="mt-1.5 h-14 w-full resize-none rounded bg-termbg p-1.5 font-mono text-2xs text-onterm outline-none placeholder:text-txt3"
                                    placeholder="-----BEGIN OPENSSH PRIVATE KEY-----"
                                    value={jh.keyContent}
                                    onChange={(e) =>
                                      setJumpHosts((js) =>
                                        js.map((x, j) =>
                                          j === i ? { ...x, keyContent: e.target.value } : x,
                                        ),
                                      )
                                    }
                                  />
                                  <PasswordInput
                                    wrapperClassName="mt-1.5"
                                    inputClassName={`${inputCls} h-7`}
                                    placeholder="私钥口令（可选）"
                                    value={jh.keyPassphrase}
                                    onChange={(next) =>
                                      setJumpHosts((js) =>
                                        js.map((x, j) =>
                                          j === i ? { ...x, keyPassphrase: next } : x,
                                        ),
                                      )
                                    }
                                  />
                                </>
                              )}
                              {jh.authKind === "ref" && (
                                <input
                                  className={`${inputCls} mt-1.5 h-7 font-mono`}
                                  placeholder="凭证引用键，例如 jokershell:jump:1"
                                  value={jh.keyRef}
                                  onChange={(e) =>
                                    setJumpHosts((js) =>
                                      js.map((x, j) => (j === i ? { ...x, keyRef: e.target.value } : x)),
                                    )
                                  }
                                />
                              )}
                              <FieldError text={errFor(`jumpHost-${i}-auth`)} />
                            </>
                          )}
                        </div>
                      ))}
                    </div>
                  )}
                </SectionPane>
              </>
            )}

            {/* ⑤ 会话信息：名称与分组，靠后放置，不占黄金位置 */}
            <SectionTitle id="section-session" className="pt-3">会话信息</SectionTitle>
            <SectionPane>
              <Label tight>名称（可选，留空默认以 IP / 主机命名）</Label>
              <Field
                placeholder={
                  kind === 6
                    ? serialPort.trim()
                      ? `留空默认使用 ${serialPort.trim()}`
                      : "留空默认以串口设备名命名"
                    : host.trim()
                      ? `留空默认使用 ${host.trim()}`
                      : "留空默认以 IP / 主机地址命名"
                }
                value={name}
                onChange={setName}
              />
              <Label tight>分组（可选）</Label>
              {(() => {
                const choices = buildGroupChoices(groups, group, "不分组");
                if (choices.length === 0) return null;
                return (
                  <div className="mb-2 flex max-h-28 flex-wrap gap-1.5 overflow-y-auto">
                    {choices.map((c) => {
                      const active = group === c.value;
                      return (
                        <button
                          key={c.value || "__none"}
                          type="button"
                          onClick={() => setGroup(c.value)}
                          className={`rounded-full border px-2.5 py-1 text-2xs transition ${
                            active
                              ? "border-accent/60 bg-accentdim font-semibold text-accent"
                              : "border-line/80 bg-raised/40 text-txt2 hover:border-linehi hover:bg-raised hover:text-txt1"
                          }`}
                        >
                          {c.label}
                        </button>
                      );
                    })}
                  </div>
                );
              })()}
              <Field
                placeholder="例如：生产环境（最多 40 字符）"
                value={group}
                onChange={setGroup}
                error={errFor("group")}
                onBlur={() => touch("group")}
              />
            </SectionPane>

            {/* ⑥ 高级：最后一组，SSH 的隐私 / 兼容 / 标识 / 初始化命令 */}
            {showAdvanced && (
              <>
                <SectionTitle id="section-advanced" className="pt-3">高级</SectionTitle>
                <SectionPane>
                  <div className="flex flex-col gap-2">
                    <label className="flex cursor-pointer items-center gap-2 text-2xs text-txt2">
                      <input
                        type="checkbox"
                        className="accent-accent"
                        checked={privacyMode}
                        onChange={(e) => setPrivacyMode(e.target.checked)}
                      />
                      <AlertTriangle
                        className="size-3.5 shrink-0 text-warn"
                        aria-label="高敏操作提示"
                      />
                      <span>隐私登录（SSH）</span>
                      <Hint text="隐私登录只处理客户端可枚举面：关闭远端 shell/REPL 历史、隐私模式下随机化 SSH 标识并强制关闭 agent forwarding、本地审计来源脱敏。它不修改目标服务端日志；如需擦除本次登录记录，可勾选旁边的「登录即清」，或在设置 →『会话结束清理』开启总开关与『服务端自动清理』（仅按本会话指纹清理，需目标 root 或 sudo -n）。" />
                    </label>
                    <label className="flex cursor-pointer items-center gap-2 text-2xs text-txt2">
                      <input
                        type="checkbox"
                        className="accent-accent"
                        checked={loginCleanup}
                        onChange={(e) => {
                          if (e.target.checked) {
                            setConfirmLoginCleanup(true);
                          } else {
                            setLoginCleanup(false);
                          }
                        }}
                      />
                      <AlertTriangle
                        className="size-3.5 shrink-0 text-warn"
                        aria-label="会影响服务端记录"
                      />
                      <span>登录即清服务端本次登录记录</span>
                      <Hint text="认证成功后按本会话指纹（用户 × 源 IP × pts）擦除 utmp/wtmp/btmp/lastlog/auth 中本次登录条目，正常关闭时再幂等清理一次；需要目标 root 或 sudo -n（NOPASSWD），不满足自动跳过；勾选后本机审计日志将强制记录本次会话的登录时间、登录 IP 与退出时间。" />
                    </label>
                    <label className="flex cursor-pointer items-center gap-2 text-2xs text-txt2">
                      <input
                        type="checkbox"
                        className="accent-accent"
                        checked={legacyAlgorithms}
                        onChange={(e) => setLegacyAlgorithms(e.target.checked)}
                      />
                      <span>兼容老服务器（SHA1 / CBC / 3DES 等旧算法）</span>
                      <Hint text="旧算法（SHA1 KEX / CBC / 3DES）不安全，可能遭受降级攻击。仅在目标服务器不支持现代算法时勾选；勾选后 SSH 算法协商会追加这些旧算法，默认不开启。" />
                    </label>
                  </div>
                  <Label tight>客户端标识（可选，降低 SSH 指纹）</Label>
                  <Field placeholder="SSH-2.0-OpenSSH_9.6" value={banner} onChange={setBanner} mono />
                  <Label tight>初始化命令（连接后逐行执行）</Label>
                  <textarea
                    className={`${inputCls} h-16 resize-none font-mono`}
                    placeholder={"cd /srv/app\nsource .venv/bin/activate"}
                    value={initCommands}
                    onChange={(e) => setInitCommands(e.target.value)}
                  />
                </SectionPane>
              </>
            )}
            </div>
          </div>
        </div>

        {/* ── 测试连接凭据认证日志面板（支持展开/收起） ── */}
        {(testingConn || (testResult && testResult.logs.length > 0)) && (
          <div className="shrink-0 border-t border-line/70 bg-input/90 px-5 py-2">
            <div className="flex items-center justify-between gap-2">
              <div className="flex min-w-0 items-center gap-2 text-2xs">
                {testingConn ? (
                  <Loader2 className="size-3 shrink-0 animate-spin text-accent" />
                ) : (
                  <span
                    className={`size-2 shrink-0 rounded-full ${
                      testResult?.ok ? "bg-ok" : "bg-danger"
                    }`}
                  />
                )}
                <span
                  className={`truncate font-medium ${
                    testingConn
                      ? "text-txt2"
                      : testResult?.ok
                        ? "text-ok"
                        : "text-danger"
                  }`}
                >
                  {testingConn
                    ? "正在执行协议握手与凭据认证…"
                    : testResult?.message}
                </span>
              </div>
              {!testingConn && testResult && (
                <div className="flex shrink-0 items-center gap-2">
                  <button
                    type="button"
                    onClick={() => setTestLogOpen((v) => !v)}
                    className="text-2xs text-txt3 transition hover:text-accent"
                  >
                    {testLogOpen ? "收起日志" : `展开日志 (${testResult.logs.length})`}
                  </button>
                  <button
                    type="button"
                    onClick={() => setTestResult(null)}
                    className="text-2xs text-txt3 transition hover:text-txt1"
                  >
                    关闭
                  </button>
                </div>
              )}
            </div>
            {testLogOpen && testResult && testResult.logs.length > 0 && (
              <div className="mt-1.5 max-h-28 overflow-y-auto rounded-lg border border-line/60 bg-bg/90 px-2.5 py-1.5 font-mono text-[11px] leading-relaxed text-txt2">
                {testResult.logs.map((line, i) => (
                  <div
                    key={i}
                    className={
                      line.includes("失败") || line.includes("超时") || line.includes("为空")
                        ? "text-danger"
                        : line.includes("通过") || line.includes("成功") || line.includes("就绪")
                          ? "text-ok"
                          : "text-txt2"
                    }
                  >
                    {line}
                  </div>
                ))}
              </div>
            )}
          </div>
        )}
        {/* ── 固定底部操作栏（不随内容滚动） ── */}
        <div className="flex shrink-0 items-center gap-2.5 border-t border-line/70 px-5 py-3">
          <button
            type="button"
            disabled={saving || testingConn}
            onClick={onClose}
            className="h-8 shrink-0 rounded-lg border border-line/80 bg-raised/60 px-3.5 text-xs font-semibold text-txt2 transition hover:bg-raised hover:text-txt1 disabled:opacity-50"
          >
            取消
          </button>
          <button
            type="button"
            disabled={saving || testingConn}
            onClick={() => void runTestConnection()}
            className="flex h-8 shrink-0 items-center gap-1.5 rounded-lg border border-linehi/80 bg-raised/70 px-3 text-xs font-semibold text-txt1 transition hover:border-accent hover:text-accent disabled:opacity-50"
          >
            {testingConn ? (
              <>
                <Loader2 className="size-3.5 animate-spin" />
                认证测试中…
              </>
            ) : (
              <>
                <Plug className="size-3.5" />
                测试连接
              </>
            )}
          </button>
          <div className="flex-1" />
          <button
            type="button"
            disabled={saving || testingConn}
            onClick={save}
            className="flex h-8 shrink-0 items-center gap-1.5 rounded-lg bg-accent px-3.5 text-xs font-semibold text-onaccent shadow-[0_4px_12px_-6px_var(--color-accent)] transition hover:brightness-110 disabled:opacity-60"
          >
            {saving ? (
              <>
                <Loader2 className="size-3.5 animate-spin" />
                {editing ? "保存中…" : "保存并连接中…"}
              </>
            ) : (
              <>
                {editing ? "保存" : "保存并连接"}
                {!editing && <ChevronRight className="size-3.5" />}
              </>
            )}
          </button>
        </div>
      </div>

      {confirmLoginCleanup && (
        <div
          className="fixed inset-0 z-[95] grid place-items-center bg-black/55 p-4 backdrop-blur-xs"
          onClick={() => setConfirmLoginCleanup(false)}
        >
          <div
            className="animate-jsh-pop jsh-glass-card w-[min(460px,92vw)] overflow-hidden rounded-2xl border border-warn/50 bg-panel/98 shadow-2xl"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center gap-2.5 border-b border-line bg-warn/10 px-5 py-3.5">
              <AlertTriangle className="size-5 shrink-0 text-warn" />
              <div className="min-w-0">
                <div className="text-sm font-semibold text-txt1">
                  确认开启「登录即清服务端本次登录记录」？
                </div>
                <div className="text-2xs text-txt3">此选项会直接修改目标服务器上的登录审计记录</div>
              </div>
            </div>
            <div className="space-y-3 px-5 py-4 text-xs leading-relaxed text-txt2">
              <div className="rounded-lg border border-warn/30 bg-warn/8 px-3.5 py-2.5">
                <div className="font-semibold text-warn">1. 会直接影响服务端记录</div>
                <p className="mt-1 text-2xs text-txt2">
                  开启后，每次认证成功及关闭会话时将自动修改远端服务器的登录审计文件（
                  <code className="font-mono">utmp / wtmp / btmp / lastlog / auth.log</code>
                  ）。请确保仅在<strong className="text-txt1">已获明确授权</strong>的环境中使用。
                </p>
              </div>
              <div className="rounded-lg border border-accent/30 bg-accent/8 px-3.5 py-2.5">
                <div className="font-semibold text-accent">2. 本地审计日志将强制自动留痕</div>
                <p className="mt-1 text-2xs text-txt2">
                  勾选开启后，无论全局审计开关或隐私模式是否启用，
                  <strong className="text-txt1">
                    本机审计日志都会自动记录本次会话的登录时间、登录 IP 与退出时间
                  </strong>
                  （且不会被会话结束清理移除），以便合规核查与对账。
                </p>
              </div>
            </div>
            <div className="flex items-center justify-end gap-2 border-t border-line bg-raised/60 px-5 py-3">
              <button
                type="button"
                className="h-8 rounded-lg border border-line bg-panel px-3.5 text-xs font-medium text-txt2 hover:bg-raised hover:text-txt1"
                onClick={() => setConfirmLoginCleanup(false)}
              >
                取消
              </button>
              <button
                type="button"
                className="flex h-8 items-center gap-1.5 rounded-lg bg-warn px-3.5 text-xs font-semibold text-black transition hover:brightness-110"
                onClick={() => {
                  setLoginCleanup(true);
                  setConfirmLoginCleanup(false);
                }}
              >
                <AlertTriangle className="size-3.5" />
                已知晓影响，确认开启
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

/** 分区内容面板：普通分组容器，承载一组相关字段（单栏滚动，无菜单切换）。 */
function SectionPane({ children }: { children: React.ReactNode }) {
  return (
    <section className="rounded-xl border border-line/70 bg-panel/70 px-4 py-3.5">
      {children}
    </section>
  );
}

/** 分区小标题：左侧强调条 + 文字；id 作为左侧菜单的滚动锚点。 */
function SectionTitle({
  children,
  className = "",
  id,
}: {
  children: React.ReactNode;
  className?: string;
  id?: string;
}) {
  return (
    <div id={id} className={`flex items-center gap-2 pb-2 ${className}`}>
      <span className="h-3 w-[3px] rounded-full bg-accent" />
      <span className="text-2xs font-semibold tracking-wide text-txt2">{children}</span>
    </div>
  );
}

/** 标题旁的 `?` 图标：完整说明放 title tooltip，避免长文字占据表单空间。 */
function Hint({ text }: { text: string }) {
  return (
    <span
      title={text}
      className="ml-1 inline-flex shrink-0 cursor-help align-middle text-txt3 transition hover:text-accent"
    >
      <CircleHelp className="size-3.5" />
    </span>
  );
}

function Label({ children, tight }: { children: React.ReactNode; tight?: boolean }) {
  return (
    <div className={`pb-1 text-2xs text-txt2 ${tight ? "pt-2" : "pt-3"}`}>
      {children}
    </div>
  );
}

/** 带明文/隐藏切换的密码输入框：供非 Field 样式的内联密码项复用。 */
function PasswordInput({
  placeholder,
  value,
  onChange,
  inputClassName,
  wrapperClassName = "",
}: {
  placeholder: string;
  value: string;
  onChange: (v: string) => void;
  inputClassName: string;
  wrapperClassName?: string;
}) {
  const [revealed, setRevealed] = useState(false);
  return (
    <div className={`relative ${wrapperClassName}`}>
      <input
        type={revealed ? "text" : "password"}
        autoComplete="new-password"
        placeholder={placeholder}
        value={value}
        onChange={(e) => onChange(e.target.value)}
        className={`${inputClassName} pr-8`}
      />
      <button
        type="button"
        tabIndex={-1}
        title={revealed ? "隐藏密码" : "显示密码"}
        aria-label={revealed ? "隐藏密码" : "显示密码"}
        onMouseDown={(e) => e.preventDefault()}
        onClick={() => setRevealed((v) => !v)}
        className="absolute right-1.5 top-1/2 grid size-6 -translate-y-1/2 place-items-center rounded text-txt3 transition hover:bg-raised hover:text-txt1"
      >
        {revealed ? <EyeOff className="size-3.5" /> : <Eye className="size-3.5" />}
      </button>
    </div>
  );
}

function Field({
  placeholder,
  value,
  onChange,
  password,
  mono,
  error,
  onBlur,
}: {
  placeholder: string;
  value: string;
  onChange: (v: string) => void;
  password?: boolean;
  mono?: boolean;
  error?: string;
  onBlur?: () => void;
}) {
  const [revealed, setRevealed] = useState(false);
  const input = (
    <input
      type={password && !revealed ? "password" : "text"}
      placeholder={placeholder}
      value={value}
      onChange={(e) => onChange(e.target.value)}
      onBlur={onBlur}
      className={`h-8 w-full rounded-lg border bg-input px-2.5 text-xs outline-none transition placeholder:text-txt3 ${
        error ? "border-danger focus:border-danger" : "border-line/80 focus:border-accent"
      } ${mono ? "font-mono" : ""} ${password ? "pr-9" : ""}`}
    />
  );
  return (
    <>
      {password ? (
        <div className="relative">
          {input}
          <button
            type="button"
            tabIndex={-1}
            title={revealed ? "隐藏密码" : "显示密码"}
            aria-label={revealed ? "隐藏密码" : "显示密码"}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => setRevealed((v) => !v)}
            className="absolute right-2 top-1/2 grid size-6 -translate-y-1/2 place-items-center rounded text-txt3 transition hover:bg-raised hover:text-txt1"
          >
            {revealed ? <EyeOff className="size-3.5" /> : <Eye className="size-3.5" />}
          </button>
        </div>
      ) : (
        input
      )}
      <FieldError text={error} />
    </>
  );
}

/** 字段级错误提示（红色小字，紧凑间距）。 */
function FieldError({ text }: { text?: string }) {
  if (!text) return null;
  return <div className="pt-1 text-2xs leading-snug text-danger">{text}</div>;
}

function Segmented({
  options,
  value,
  onChange,
}: {
  options: { label: string; icon?: React.ComponentType<{ className?: string }>; value: number }[];
  value: number;
  onChange: (v: number) => void;
}) {
  return (
    <div className="flex items-center gap-0.5 rounded-lg border border-line/70 bg-input/40 p-0.5">
      {options.map((o) => (
        <button
          key={o.value}
          onClick={() => onChange(o.value)}
          className={`flex h-7 items-center gap-1 rounded-md px-2.5 text-xs transition ${
            value === o.value
              ? "bg-raised font-semibold text-accent shadow-sm"
              : "text-txt2 hover:bg-raised/50 hover:text-txt1"
          }`}
        >
          {o.icon && <o.icon className="size-3.5" />}
          {o.label}
        </button>
      ))}
    </div>
  );
}
