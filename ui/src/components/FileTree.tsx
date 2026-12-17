import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type DragEvent,
  type MouseEvent,
} from "react";
import {
  AlertTriangle,
  ChevronDown,
  ChevronRight,
  Download,
  Loader2,
  MoreHorizontal,
  RotateCw,
} from "lucide-react";
import { FileTypeIcon } from "../lib/fileIcon";
import { resolveTreeTarget } from "../lib/filePath";
import { isCurrentTreeLoad } from "../lib/fileTreeLoad";
import { api, onEvent } from "../lib/bridge";
import type { FileItem } from "../App";

/**
 * 文件面板「目录树模式」。
 *
 * 设计要点：
 * - 每个目录节点按需懒加载；展开状态用 Set<string> 管理。
 * - 子节点缓存 / 加载中 / 错误标记用 ref 保存，避免异步回调中的闭包陈旧问题。
 * - SFTP 的 listDir 返回 requestId（Promise<number>），结果通过 file:entries 事件投递。
 *   事件携带同一 requestId，按 id 精确归属到对应请求路径；串行队列 + 5s 超时兜底
 *   仅用于控制并发和避免一直转圈，迟到/无 id 的事件不会写进其他节点。
 * - 本地 / FTP 命令直接返回数据，无需事件。
 * - 深度上限 8 层、每目录最多 200 个子节点，防止无限展开。
 * - 右键菜单、编辑器打开、拖拽 payload 全部回传给 FilePanel 处理，
 *   使用节点的完整路径而非面板当前目录。
 */

export type FileNode = {
  /** 唯一键：等于该节点在对应协议下的完整路径（虚拟根节点除外）。 */
  key: string;
  name: string;
  isDir: boolean;
  size: number;
  /** 该节点在所有文件操作（打开 / 重命名 / 下载 / 拖拽…）中使用的完整路径。 */
  fullPath: string;
  /** 本地 / FTP 条目自带的真实路径（若有）。 */
  nativePath?: string;
  /** 父目录的完整路径（用于在其下新建目录）。 */
  parentPath: string;
  depth: number;
};

type DragData = { mime: string; data: string };

type FileTreeProps = {
  sid: number;
  mode: "sftp" | "local" | "ftp" | "smb";
  /** 虚拟根路径：sftp="/"，local="@drives"，ftp=""。 */
  rootPath: string;
  /** 变更后强制重新加载所有已展开节点（文件操作刷新用）。 */
  refreshToken: number;
  /** 递增时折叠所有已展开子目录（仅保留根节点展开）。 */
  collapseToken?: number;
  /** 搜索过滤关键词（不区分大小写，匹配已加载节点并保留祖先路径）。 */
  filterQuery?: string;
  /** 是否显示以 `.` 开头的隐藏文件/目录（默认 true）。 */
  showHidden?: boolean;
  /** 排序维度：目录始终置顶。 */
  sortKey?: "name" | "size";
  sortDir?: "asc" | "desc";
  onOpen: (node: FileNode) => void;
  onDownload?: (node: FileNode) => void;
  onContextMenu: (
    ev: MouseEvent,
    node: FileNode | null,
    parentPath: string,
  ) => void;
  onDragPayload: (node: FileNode) => DragData | null;
  onNodeCount: (n: number) => void;
  onNotice: (text: string) => void;
  /** 选中/聚焦节点变化：targetDir 是工具栏新建/上传应作用到的目录。 */
  onSelectionChange: (node: FileNode, targetDir: string) => void;
  /** 外部/内部拖拽悬停时的目标目录 key（用于高亮与自动展开反馈）。 */
  dropHoverDir?: string | null;
  /** 将远端文件直接拖出应用窗口释放时触发下载。 */
  onDragOutWindow?: (node: FileNode) => void;
};

const MAX_DEPTH = 8;
const MAX_CHILDREN = 200;

const ROOT_LABEL: Record<FileTreeProps["mode"], string> = {
  sftp: "/",
  local: "此电脑",
  ftp: "/",
  smb: "/",
};

function joinPosix(parent: string, name: string) {
  if (!parent || parent === "/") return `/${name}`;
  return `${parent.replace(/\/+$/, "")}/${name}`;
}

function fmtSize(size: number) {
  if (size >= 1073741824) return `${(size / 1073741824).toFixed(1)}G`;
  if (size >= 1048576) return `${(size / 1048576).toFixed(1)}M`;
  if (size >= 1024) return `${(size / 1024).toFixed(0)}K`;
  return `${size}B`;
}

function sortNodes(
  nodes: FileNode[],
  sortKey: "name" | "size",
  sortDir: "asc" | "desc",
): FileNode[] {
  const factor = sortDir === "asc" ? 1 : -1;
  return [...nodes].sort((a, b) => {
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
}

type SftpJob = {
  path: string;
  key: string;
  depth: number;
  timer?: number;
  /** 后端 list_dir 返回的关联 id；file:entries 事件必须携带同一 id 才能归属该 job。 */
  requestId?: number;
};

export default function FileTree({
  sid,
  mode,
  rootPath,
  refreshToken,
  collapseToken = 0,
  filterQuery = "",
  showHidden = true,
  sortKey = "name",
  sortDir = "asc",
  onOpen,
  onDownload,
  onContextMenu,
  onDragPayload,
  onNodeCount,
  onNotice,
  onSelectionChange,
  dropHoverDir = null,
  onDragOutWindow,
}: FileTreeProps) {
  const [, forceRender] = useState(0);
  const rerender = useCallback(() => forceRender((n) => n + 1), []);

  const [expanded, setExpanded] = useState<Set<string>>(() => new Set([rootPath]));
  // refreshToken effect 在挂载时注册一次；用 ref 镜像 expanded，避免闭包陈旧
  // 导致文件操作后只重载初始展开的目录。
  const expandedRef = useRef<Set<string>>(new Set([rootPath]));
  const setExpandedBoth = useCallback((next: Set<string>) => {
    expandedRef.current = next;
    setExpanded(next);
  }, []);
  const [dragKey, setDragKey] = useState<string | null>(null);
  // 当前聚焦/选中节点：工具栏操作以它为目标，而不是平铺视图遗留的 path。
  const [selectedKey, setSelectedKey] = useState(rootPath);
  const selectedKeyRef = useRef(rootPath);
  const onSelectionChangeRef = useRef(onSelectionChange);
  onSelectionChangeRef.current = onSelectionChange;

  // 缓存用 ref + 强制刷新，避免异步回调依赖陈旧 state。
  const childrenRef = useRef<Map<string, FileNode[]>>(new Map());
  const loadingRef = useRef<Set<string>>(new Set());
  const errorsRef = useRef<Map<string, string>>(new Map());
  const nodesRef = useRef<Map<string, FileNode>>(new Map());
  const depthRef = useRef<Map<string, number>>(new Map([[rootPath, 0]]));
  const rootCwdRef = useRef(""); // FTP 根目录的真实 cwd

  const sidRef = useRef(sid);
  sidRef.current = sid;
  const modeRef = useRef(mode);
  modeRef.current = mode;
  const rootPathRef = useRef(rootPath);
  rootPathRef.current = rootPath;
  // 会话/协议/根路径切换时递增：旧 loadChildren 的异步结果据此丢弃。
  const treeGenerationRef = useRef(0);
  const onNodeCountRef = useRef(onNodeCount);
  onNodeCountRef.current = onNodeCount;
  const onNoticeRef = useRef(onNotice);
  onNoticeRef.current = onNotice;

  // ── SFTP 串行队列：保证 file:entries 事件与请求路径一一对应 ────────────
  const sftpQueueRef = useRef<SftpJob[]>([]);
  const sftpActiveRef = useRef<SftpJob | null>(null);
  const sftpReadyRef = useRef(false);
  /** 事件可能早于 listDir 的 Promise resolve 到达，先按 requestId 暂存。 */
  const pendingEntriesRef = useRef<Map<number, FileItem[]>>(new Map());
  const pumpRef = useRef<() => void>(() => {});
  const finishRef = useRef<(job: SftpJob, entries: FileItem[] | null) => void>(
    () => {},
  );

  const selectNode = useCallback((node: FileNode, targetDir?: string) => {
    selectedKeyRef.current = node.key;
    setSelectedKey(node.key);
    onSelectionChangeRef.current(node, targetDir ?? resolveTreeTarget(node));
  }, []);

  const pushCount = useCallback(() => {
    let total = 1; // 虚拟根节点
    childrenRef.current.forEach((arr) => {
      total += arr.length;
    });
    onNodeCountRef.current(total);
  }, []);

  const setChildrenFor = useCallback(
    (key: string, nodes: FileNode[]) => {
      childrenRef.current.set(key, nodes);
      for (const n of nodes) {
        nodesRef.current.set(n.key, n);
        depthRef.current.set(n.key, n.depth);
      }
      loadingRef.current.delete(key);
      errorsRef.current.delete(key);
      pushCount();
      rerender();
    },
    [pushCount, rerender],
  );

  const setErrorFor = useCallback(
    (key: string, msg: string) => {
      errorsRef.current.set(key, msg);
      loadingRef.current.delete(key);
      rerender();
    },
    [rerender],
  );

  finishRef.current = (job, entries) => {
    if (sftpActiveRef.current !== job) return;
    if (job.timer !== undefined) window.clearTimeout(job.timer);
    if (job.requestId !== undefined) pendingEntriesRef.current.delete(job.requestId);
    sftpActiveRef.current = null;
    if (entries) {
      const parentDepth = depthRef.current.get(job.key) ?? 0;
      setChildrenFor(
        job.key,
        entries.slice(0, MAX_CHILDREN).map((e) => {
          const fullPath = joinPosix(job.path, e.name);
          return {
            key: fullPath,
            name: e.name,
            isDir: e.isDir,
            size: e.size,
            fullPath,
            parentPath: job.path,
            depth: parentDepth + 1,
          };
        }),
      );
    } else {
      setErrorFor(job.key, "加载失败或超时");
    }
    pumpRef.current();
  };

  pumpRef.current = () => {
    if (modeRef.current !== "sftp" || !sftpReadyRef.current) return;
    if (sftpActiveRef.current) return;
    const job = sftpQueueRef.current.shift();
    if (!job) return;
    sftpActiveRef.current = job;
    loadingRef.current.add(job.key);
    errorsRef.current.delete(job.key);
    rerender();
    job.timer = window.setTimeout(() => finishRef.current(job, null), 5000);
    void api
      .listDir(sidRef.current, job.path)
      .then((rid) => {
        if (sftpActiveRef.current !== job) return;
        job.requestId = rid;
        // 若事件先于 Promise resolve 到达，此时补消费；迟到的“已超时 job”事件
        // 因 rid 不匹配任何在途 job，只会进暂存并被上限淘汰，不会写错目录。
        const pending = pendingEntriesRef.current.get(rid);
        if (pending !== undefined) {
          pendingEntriesRef.current.delete(rid);
          finishRef.current(job, pending);
        }
      })
      .catch(() => finishRef.current(job, null));
  };

  // SFTP：订阅 file:entries。必须在发起首次 listDir 之前就绪。
  useEffect(() => {
    if (mode !== "sftp") {
      sftpReadyRef.current = false;
      return;
    }
    let alive = true;
    sftpReadyRef.current = false;
    let un: (() => void) | null = null;
    void onEvent(
      "file:entries",
      (payload: { requestId?: number; entries?: FileItem[] }) => {
        if (!alive) return;
        const rid = payload.requestId;
        // 没有关联 id 的事件无法安全归属（可能是终端 cd 触发的更新或超时请求的迟到响应），
        // 由 App 的全局 file:entries 处理列表展示，这里不写入任何树节点。
        if (rid == null) return;
        const job = sftpActiveRef.current;
        if (job && job.requestId === rid) {
          finishRef.current(job, payload.entries ?? []);
          return;
        }
        const pending = pendingEntriesRef.current;
        pending.set(rid, payload.entries ?? []);
        if (pending.size > 32) {
          const oldest = pending.keys().next().value;
          if (oldest !== undefined) pending.delete(oldest);
        }
      },
    )
      .then((fn) => {
        un = fn;
        if (!alive) {
          fn();
          return;
        }
        sftpReadyRef.current = true;
        pumpRef.current();
      })
      .catch(() => {});
    return () => {
      alive = false;
      sftpReadyRef.current = false;
      un?.();
      const job = sftpActiveRef.current;
      if (job?.timer !== undefined) window.clearTimeout(job.timer);
      sftpActiveRef.current = null;
      sftpQueueRef.current = [];
      pendingEntriesRef.current.clear();
    };
  }, [mode, sid]);

  const loadChildren = useCallback(
    async (
      key: string,
      fullPath: string,
      depth: number,
      _parentPath: string,
      force = false,
    ) => {
      if (depth >= MAX_DEPTH) return;
      if (!force && childrenRef.current.has(key)) return;
      if (loadingRef.current.has(key)) return;
      const m = modeRef.current;
      const capturedContext = {
        generation: treeGenerationRef.current,
        sid: sidRef.current,
        mode: m,
        rootPath: rootPathRef.current,
      };
      const stillCurrent = () =>
        isCurrentTreeLoad(capturedContext, {
          generation: treeGenerationRef.current,
          sid: sidRef.current,
          mode: modeRef.current,
          rootPath: rootPathRef.current,
        });

      if (m === "sftp") {
        childrenRef.current.delete(key);
        errorsRef.current.delete(key);
        sftpQueueRef.current.push({ path: fullPath, key, depth });
        pumpRef.current();
        return;
      }

      loadingRef.current.add(key);
      errorsRef.current.delete(key);
      rerender();
      try {
        let nodes: FileNode[] = [];
        if (m === "local") {
          const items: FileItem[] =
            key === rootPath
              ? await api.listLocalDrives()
              : await api.readLocalDir(fullPath);
          if (!stillCurrent()) return;
          nodes = items.slice(0, MAX_CHILDREN).map((e) => {
            const native = (e as FileItem & { path?: string }).path;
            const fp = native || `${fullPath.replace(/[\\/]$/, "")}\\${e.name}`;
            return {
              key: fp,
              name: e.name,
              isDir: e.isDir,
              size: e.size,
              fullPath: fp,
              nativePath: native,
              parentPath: fullPath,
              depth: depth + 1,
            };
          });
        } else if (m === "smb") {
          const listing = await api.smbListDir(sidRef.current, fullPath);
          if (!stillCurrent()) return;
          const effectiveParent = key === rootPath ? "" : fullPath;
          nodes = listing.entries.slice(0, MAX_CHILDREN).map((e) => ({
            key: e.path || joinPosix(effectiveParent, e.name),
            name: e.name,
            isDir: e.isDir,
            size: e.size,
            fullPath: e.path || joinPosix(effectiveParent, e.name),
            nativePath: e.path,
            parentPath: effectiveParent,
            depth: depth + 1,
          }));
        } else {
          const listing = await api.ftpListDir(sidRef.current, fullPath);
          if (!stillCurrent()) return;
          if (key === rootPath) rootCwdRef.current = listing.cwd;
          const effectiveParent =
            key === rootPath
              ? listing.cwd || rootCwdRef.current || ""
              : fullPath;
          nodes = listing.entries.slice(0, MAX_CHILDREN).map((e) => {
            const fp = e.path || joinPosix(effectiveParent, e.name);
            return {
              key: fp,
              name: e.name,
              isDir: e.isDir,
              size: e.size,
              fullPath: fp,
              nativePath: e.path,
              parentPath: effectiveParent,
              depth: depth + 1,
            };
          });
        }
        setChildrenFor(key, nodes);
        // 根节点加载完成后同步工具栏目标：FTP 必须用真实 cwd，不能拿平铺视图的旧 path。
        if (key === rootPath && selectedKeyRef.current === rootPath) {
          const root = nodesRef.current.get(rootPath);
          if (root) {
            selectNode(
              root,
              m === "ftp" ? rootCwdRef.current || "" : m === "smb" ? "" : rootPath,
            );
          }
        }
      } catch (e) {
        if (!stillCurrent()) return;
        setErrorFor(key, String(e));
        const label = m === "ftp" ? "FTP" : m === "smb" ? "SMB" : "本地";
        onNoticeRef.current(`${label} 列目录失败：${String(e)}`);
      }
    },
    [rootPath, rerender, setChildrenFor, setErrorFor, selectNode],
  );

  // 会话 / 模式切换：清空缓存并重新加载根节点。
  useEffect(() => {
    treeGenerationRef.current += 1;
    childrenRef.current = new Map();
    loadingRef.current = new Set();
    errorsRef.current = new Map();
    nodesRef.current = new Map();
    depthRef.current = new Map([[rootPath, 0]]);
    sftpQueueRef.current = [];
    pendingEntriesRef.current.clear();
    const active = sftpActiveRef.current;
    if (active?.timer !== undefined) window.clearTimeout(active.timer);
    sftpActiveRef.current = null;
    rootCwdRef.current = "";
    nodesRef.current.set(rootPath, {
      key: rootPath,
      name: ROOT_LABEL[mode],
      isDir: true,
      size: 0,
      fullPath: mode === "ftp" || mode === "smb" ? "" : rootPath,
      parentPath: "",
      depth: 0,
    });
    selectedKeyRef.current = rootPath;
    setSelectedKey(rootPath);
    setExpandedBoth(new Set([rootPath]));
    pushCount();
    rerender();
    void loadChildren(rootPath, mode === "ftp" || mode === "smb" ? "" : rootPath, 0, "", true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sid, mode, rootPath]);

  // 文件操作后刷新：重载所有已展开目录，保持展开状态。
  // FTP 共用单条控制连接，按顺序逐个刷新避免多个节点同时转圈互相抢锁。
  const firstRefreshRef = useRef(true);
  useEffect(() => {
    if (firstRefreshRef.current) {
      firstRefreshRef.current = false;
      return;
    }
    const keys = Array.from(expandedRef.current);
    if (modeRef.current === "ftp") {
      let cancelled = false;
      void (async () => {
        for (const key of keys) {
          if (cancelled) return;
          const node = nodesRef.current.get(key);
          if (!node) continue;
          const effectivePath =
            key === rootPath && rootCwdRef.current
              ? rootCwdRef.current
              : node.fullPath;
          await loadChildren(key, effectivePath, node.depth, node.parentPath, true);
        }
      })();
      return () => {
        cancelled = true;
      };
    }
    keys.forEach((key) => {
      const node = nodesRef.current.get(key);
      if (!node) return;
      void loadChildren(key, node.fullPath, node.depth, node.parentPath, true);
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refreshToken]);

  // 全部折叠：仅保留根节点展开。
  const firstCollapseRef = useRef(true);
  useEffect(() => {
    if (firstCollapseRef.current) {
      firstCollapseRef.current = false;
      return;
    }
    setExpandedBoth(new Set([rootPath]));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [collapseToken]);

  // 拖拽悬停在折叠文件夹上 550ms 后自动展开，方便用户选择深层目标目录。
  useEffect(() => {
    const onAutoExpand = (ev: Event) => {
      const detail = (ev as CustomEvent<{ sid?: number; key?: string }>).detail;
      if (!detail || detail.sid !== sid || !detail.key) return;
      const node = nodesRef.current.get(detail.key);
      if (!node || !node.isDir || node.depth >= MAX_DEPTH) return;
      if (!expandedRef.current.has(node.key)) {
        const next = new Set(expandedRef.current);
        next.add(node.key);
        setExpandedBoth(next);
        void loadChildren(node.key, node.fullPath, node.depth, node.parentPath);
      }
    };
    window.addEventListener("jsh:tree-expand", onAutoExpand);
    return () => window.removeEventListener("jsh:tree-expand", onAutoExpand);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sid, loadChildren]);

  /** 节点操作目标：根节点用真实 cwd（FTP），其余目录用自身、文件用父目录。 */
  const targetForNode = (node: FileNode) => {
    if (node.key !== rootPath) return resolveTreeTarget(node);
    if (mode === "ftp") return rootCwdRef.current || "";
    if (mode === "smb") return "";
    return rootPath;
  };

  const toggle = (node: FileNode) => {
    if (!node.isDir || node.depth >= MAX_DEPTH) return;
    const willExpand = !expandedRef.current.has(node.key);
    const next = new Set(expandedRef.current);
    if (willExpand) next.add(node.key);
    else next.delete(node.key);
    setExpandedBoth(next);
    if (willExpand) {
      void loadChildren(node.key, node.fullPath, node.depth, node.parentPath);
    }
  };

  const normalizedQuery = filterQuery.trim().toLowerCase();
  const nodeMatchesTree = (node: FileNode): boolean => {
    if (node.key === rootPath) return true;
    if (!showHidden && node.name.startsWith(".")) return false;
    if (!normalizedQuery) return true;
    if (node.name.toLowerCase().includes(normalizedQuery)) return true;
    const kids = childrenRef.current.get(node.key);
    if (!kids) return false;
    return kids.some(nodeMatchesTree);
  };

  const openMenuForNode = (ev: MouseEvent, node: FileNode) => {
    ev.preventDefault();
    ev.stopPropagation();
    const isRoot = node.key === rootPath;
    // 根节点（尤其 FTP）用真实 cwd 作为父路径，且传 null 避免对虚拟根提供重命名/删除。
    const p = isRoot
      ? mode === "ftp"
        ? rootCwdRef.current || ""
        : mode === "smb"
          ? ""
          : rootPath
      : node.parentPath;
    selectNode(node, targetForNode(node));
    onContextMenu(ev, isRoot ? null : node, p);
  };

  const renderNode = (node: FileNode) => {
    if (!nodeMatchesTree(node)) return null;
    const isRoot = node.key === rootPath;
    const isExpanded = expanded.has(node.key);
    const isLoading = loadingRef.current.has(node.key);
    const err = errorsRef.current.get(node.key);
    const rawKids = childrenRef.current.get(node.key);
    const kids = rawKids ? sortNodes(rawKids, sortKey, sortDir) : undefined;
    const visibleKids = kids ? kids.filter(nodeMatchesTree) : undefined;
    const canExpand = node.isDir && node.depth < MAX_DEPTH;
    const isSelected = selectedKey === node.key;
    const dropDir = node.isDir ? targetForNode(node) : undefined;
    const isDropHovered =
      !!dropHoverDir && node.isDir && (dropHoverDir === node.key || dropHoverDir === dropDir);
    const indentPx = 8 + node.depth * 14;

    return (
      <div key={node.key}>
        <div
          data-file-row="1"
          data-drop-dir={dropDir}
          data-drop-key={node.isDir ? node.key : undefined}
          draggable={!isRoot}
          className={`group relative mx-1 flex h-[var(--dens-file-row)] items-center gap-1 rounded-md pr-1.5 transition-colors select-none ${
            isDropHovered
              ? "bg-accentdim/85 text-accent ring-1 ring-inset ring-accent"
              : isSelected
                ? "bg-accentdim/75 text-accent ring-1 ring-inset ring-accent/25"
                : "hover:bg-raised/65"
          } ${dragKey === node.key ? "opacity-40" : ""}`}
          style={{ paddingLeft: indentPx }}
          title={`${node.name}${node.isDir ? " · 点击展开/折叠 · 可拖入上传" : " · 双击在内置编辑器打开 · 拖出即可下载"}`}
          onClick={() => {
            selectNode(node, targetForNode(node));
            if (node.isDir) toggle(node);
          }}
          onDragStart={(ev: DragEvent<HTMLDivElement>) => {
            if (isRoot) {
              ev.preventDefault();
              return;
            }
            setDragKey(node.key);
            ev.dataTransfer.effectAllowed = "copy";
            const d = onDragPayload(node);
            if (d) ev.dataTransfer.setData(d.mime, d.data);
          }}
          onDragEnd={(ev: DragEvent<HTMLDivElement>) => {
            setDragKey(null);
            if (isRoot || !onDragOutWindow) return;
            const outside =
              ev.clientX <= 0 ||
              ev.clientY <= 0 ||
              ev.clientX >= window.innerWidth ||
              ev.clientY >= window.innerHeight;
            if (outside && ev.dataTransfer.dropEffect === "none") {
              onDragOutWindow(node);
            }
          }}
          onDoubleClick={(ev) => {
            ev.stopPropagation();
            if (!node.isDir) onOpen(node);
          }}
          onContextMenu={(ev: MouseEvent) => openMenuForNode(ev, node)}
        >
          {/* 垂直层级缩进引导线 */}
          {node.depth > 0 &&
            Array.from({ length: node.depth }, (_, level) => (
              <span
                key={level}
                aria-hidden="true"
                className="pointer-events-none absolute top-0 bottom-0 w-px bg-line/45"
                style={{ left: 15 + level * 14 }}
              />
            ))}
          <button
            type="button"
            tabIndex={-1}
            className="grid size-4 shrink-0 place-items-center rounded text-txt3 transition-colors hover:text-txt1"
            onClick={(ev) => {
              ev.stopPropagation();
              selectNode(node, targetForNode(node));
              toggle(node);
            }}
          >
            {isLoading ? (
              <Loader2 className="size-3 animate-spin text-accent" />
            ) : err ? (
              <AlertTriangle className="size-3 text-danger" />
            ) : canExpand ? (
              isExpanded ? (
                <ChevronDown className="size-3" />
              ) : (
                <ChevronRight className="size-3" />
              )
            ) : null}
          </button>
          <div className="flex min-w-0 flex-1 items-center gap-1.5 text-left">
            <FileTypeIcon
              name={node.name}
              isDir={node.isDir}
              open={isExpanded}
              className="size-3.5 shrink-0"
            />
            <span
              className={`truncate text-xs ${
                isSelected
                  ? "font-medium text-accent"
                  : node.isDir
                    ? "font-medium text-txt1"
                    : "text-txt2"
              }`}
            >
              {node.name}
            </span>
          </div>
          {!node.isDir && node.size > 0 && (
            <span className="shrink-0 font-mono text-2xs tabular-nums text-txt3 group-hover:hidden">
              {fmtSize(node.size)}
            </span>
          )}
          {/* 悬停快捷操作：下载 / 更多菜单 */}
          <div className="hidden shrink-0 items-center gap-0.5 group-hover:flex">
            {mode !== "local" && !node.isDir && onDownload && (
              <button
                type="button"
                className="grid size-5 place-items-center rounded text-txt3 transition-colors hover:bg-panel/80 hover:text-accent"
                title="下载到本地"
                onClick={(ev) => {
                  ev.stopPropagation();
                  onDownload(node);
                }}
              >
                <Download className="size-3" />
              </button>
            )}
            <button
              type="button"
              className="grid size-5 place-items-center rounded text-txt3 transition-colors hover:bg-panel/80 hover:text-txt1"
              title="更多操作（右键菜单）"
              onClick={(ev) => openMenuForNode(ev, node)}
            >
              <MoreHorizontal className="size-3" />
            </button>
          </div>
        </div>
        {isExpanded && err && !isLoading && (
          <div
            className="mx-1 flex items-center gap-1.5 py-1 pr-2 text-2xs text-danger/90"
            style={{ paddingLeft: 26 + (node.depth + 1) * 14 }}
          >
            <span className="min-w-0 flex-1 truncate" title={err}>
              加载失败：{err}
            </span>
            <button
              type="button"
              className="inline-flex shrink-0 items-center gap-0.5 rounded bg-danger/12 px-1.5 py-0.5 text-2xs font-medium text-danger transition hover:bg-danger/20"
              onClick={() => {
                const effectivePath =
                  isRoot && mode === "ftp" && rootCwdRef.current
                    ? rootCwdRef.current
                    : node.fullPath;
                void loadChildren(
                  node.key,
                  effectivePath,
                  node.depth,
                  node.parentPath,
                  true,
                );
              }}
            >
              <RotateCw className="size-2.5" />
              重试
            </button>
          </div>
        )}
        {isExpanded && !err && !isLoading && visibleKids && visibleKids.length === 0 && (
          <div
            className="py-1 pr-2 text-2xs italic text-txt3/75 select-none"
            style={{ paddingLeft: 26 + (node.depth + 1) * 14 }}
          >
            {normalizedQuery ? "无匹配项" : "空目录"}
          </div>
        )}
        {isExpanded && visibleKids && visibleKids.map(renderNode)}
      </div>
    );
  };

  const rootNode: FileNode = {
    key: rootPath,
    name: ROOT_LABEL[mode],
    isDir: true,
    size: 0,
    fullPath: mode === "ftp" || mode === "smb" ? "" : rootPath,
    parentPath: "",
    depth: 0,
  };
  const rootParent =
    mode === "ftp"
      ? rootCwdRef.current || ""
      : mode === "local"
        ? rootPath
        : mode === "smb"
          ? ""
          : "/";

  return (
    <div
      data-file-tree="1"
      className="min-h-0 flex-1 overflow-y-auto py-1"
      onContextMenu={(ev) => {
        if ((ev.target as HTMLElement).closest("[data-file-row]")) return;
        onContextMenu(ev, null, rootParent);
      }}
    >
      {renderNode(rootNode)}
    </div>
  );
}
