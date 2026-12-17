// 嵌套分屏窗格树的纯逻辑（不依赖 React/DOM，便于 Node 单元测试）。

export type PaneDirection = "horizontal" | "vertical";

export type PaneNode =
  | { kind: "leaf"; id: string; sessionId: number | null }
  | {
      kind: "split";
      id: string;
      direction: PaneDirection;
      ratio: number;
      first: PaneNode;
      second: PaneNode;
    };

let paneSeq = 0;
const nextId = () => `pane-${++paneSeq}`;

export function makeLeaf(sessionId: number | null): PaneNode {
  return { kind: "leaf", id: nextId(), sessionId };
}

export function findPane(node: PaneNode, id: string): PaneNode | null {
  if (node.id === id) return node;
  if (node.kind === "split") {
    return findPane(node.first, id) ?? findPane(node.second, id);
  }
  return null;
}

export function firstLeafId(node: PaneNode): string {
  if (node.kind === "leaf") return node.id;
  return firstLeafId(node.first);
}

export function allLeaves(node: PaneNode, out: PaneNode[] = []): PaneNode[] {
  if (node.kind === "leaf") out.push(node);
  else {
    allLeaves(node.first, out);
    allLeaves(node.second, out);
  }
  return out;
}

/**
 * 把某个叶子拆成两个：原叶保留，新叶默认为空窗格。
 * 不能复制原会话 sid：同一个 sid 同时挂载两个终端实例会争抢 PTY 尺寸。
 */
export function splitLeaf(
  node: PaneNode,
  leafId: string,
  direction: PaneDirection,
): PaneNode {
  if (node.kind === "leaf") {
    if (node.id !== leafId) return node;
    return {
      kind: "split",
      id: nextId(),
      direction,
      ratio: 0.5,
      first: node,
      second: makeLeaf(null),
    };
  }
  if (findPane(node.first, leafId)) {
    return { ...node, first: splitLeaf(node.first, leafId, direction) };
  }
  return { ...node, second: splitLeaf(node.second, leafId, direction) };
}

/** 关闭叶子：在 split 中用兄弟节点顶替；关掉最后一个叶子时返回 null。 */
export function closeLeaf(node: PaneNode, leafId: string): PaneNode | null {
  if (node.kind === "leaf") return node.id === leafId ? null : node;
  const first = closeLeaf(node.first, leafId);
  const second = closeLeaf(node.second, leafId);
  if (first && second) return { ...node, first, second };
  return first ?? second;
}

export function setLeafSession(
  node: PaneNode,
  leafId: string,
  sessionId: number | null,
): PaneNode {
  if (node.kind === "leaf") {
    return node.id === leafId ? { ...node, sessionId } : node;
  }
  return {
    ...node,
    first: setLeafSession(node.first, leafId, sessionId),
    second: setLeafSession(node.second, leafId, sessionId),
  };
}

export function setSplitRatio(
  node: PaneNode,
  splitId: string,
  ratio: number,
): PaneNode {
  if (node.kind === "leaf") return node;
  if (node.id === splitId) return { ...node, ratio };
  return {
    ...node,
    first: setSplitRatio(node.first, splitId, ratio),
    second: setSplitRatio(node.second, splitId, ratio),
  };
}

/** 会话被关闭时，把 Pane 置空（保留布局），而不是让悬空的 sid 继续渲染。 */
export function pruneSessions(node: PaneNode, valid: Set<number>): PaneNode {
  if (node.kind === "leaf") {
    return node.sessionId != null && !valid.has(node.sessionId)
      ? { ...node, sessionId: null }
      : node;
  }
  return {
    ...node,
    first: pruneSessions(node.first, valid),
    second: pruneSessions(node.second, valid),
  };
}

export function hasSplit(node: PaneNode): boolean {
  // 根是叶子时整棵树只可能有一个窗格；根是 split 即存在分屏。
  return node.kind === "split";
}

export function countLeaves(node: PaneNode): number {
  return allLeaves(node).length;
}

/**
 * 按几何方向查找相邻窗格：把树按 ratio 展开成归一化矩形，
 * 取该方向上「主轴距离 + 0.5×垂直偏移」最小的叶子中心。
 */
export function findPaneInDirection(
  tree: PaneNode,
  fromId: string,
  dir: "left" | "right" | "up" | "down",
): string | null {
  const centers: { id: string; x: number; y: number }[] = [];
  const walk = (node: PaneNode, x: number, y: number, w: number, h: number) => {
    if (node.kind === "leaf") {
      centers.push({ id: node.id, x: x + w / 2, y: y + h / 2 });
      return;
    }
    if (node.direction === "horizontal") {
      walk(node.first, x, y, w * node.ratio, h);
      walk(node.second, x + w * node.ratio, y, w * (1 - node.ratio), h);
    } else {
      walk(node.first, x, y, w, h * node.ratio);
      walk(node.second, x, y + h * node.ratio, w, h * (1 - node.ratio));
    }
  };
  walk(tree, 0, 0, 1, 1);
  const from = centers.find((c) => c.id === fromId);
  if (!from) return null;
  let best: { id: string; score: number } | null = null;
  for (const c of centers) {
    if (c.id === fromId) continue;
    const dx = c.x - from.x;
    const dy = c.y - from.y;
    const along =
      dir === "left" ? -dx : dir === "right" ? dx : dir === "up" ? -dy : dy;
    if (along <= 0.01) continue; // 不在目标方向
    const across = dir === "left" || dir === "right" ? Math.abs(dy) : Math.abs(dx);
    const score = along + across * 0.5;
    if (!best || score < best.score) best = { id: c.id, score };
  }
  return best?.id ?? null;
}

/**
 * 叶子所属标签是否当前可见 + 是否当前聚焦窗格。
 * 叶子内可以显示另一个会话（sid），但 visible/active 必须由所属标签决定，
 * 不能用叶子会话 sid 是否等于 activeSid 来判断。
 */
export function resolveLeafTabState(
  ownerTabSid: number,
  activeTabSid: number,
  paneId: string,
  activePaneId: string | null,
): { tabVisible: boolean; active: boolean } {
  const tabVisible = ownerTabSid === activeTabSid;
  return { tabVisible, active: tabVisible && paneId === activePaneId };
}

export interface LeafFileContextProps<TEntry> {
  activeSid: number;
  cwd: string;
  sftpKind: number;
  fileEntries: TEntry[];
  cwdBySid?: Record<number, string>;
  sftpKinds?: Record<number, number>;
  fileEntriesBySid?: Record<number, TEntry[]>;
}

/**
 * 文件类分屏叶子必须使用该叶子会话自己的 cwd / sftp 状态 / 文件列表，
 * 不能复用当前活动标签的 props。
 */
export function resolveLeafFileContext<TEntry>(
  sid: number,
  props: LeafFileContextProps<TEntry>,
): { cwd: string; sftpKind: number; fileEntries: TEntry[] } {
  const isActive = sid === props.activeSid;
  const cwd =
    props.cwdBySid && Object.prototype.hasOwnProperty.call(props.cwdBySid, sid)
      ? props.cwdBySid[sid]
      : isActive
        ? props.cwd
        : "~";
  const sftpKind =
    props.sftpKinds && Object.prototype.hasOwnProperty.call(props.sftpKinds, sid)
      ? props.sftpKinds[sid]
      : isActive
        ? props.sftpKind
        : 0;
  const fileEntries =
    props.fileEntriesBySid &&
    Object.prototype.hasOwnProperty.call(props.fileEntriesBySid, sid)
      ? props.fileEntriesBySid[sid]
      : isActive
        ? props.fileEntries
        : [];
  return { cwd, sftpKind, fileEntries };
}

// ─── 分屏布局持久化模板 ─────────────────────────────────────────────────

export type PaneTemplate =
  | { kind: "leaf" }
  | {
      kind: "split";
      direction: PaneDirection;
      ratio: number;
      first: PaneTemplate;
      second: PaneTemplate;
    };

export function toPaneTemplate(node: PaneNode): PaneTemplate {
  if (node.kind === "leaf") return { kind: "leaf" };
  return {
    kind: "split",
    direction: node.direction,
    ratio: node.ratio,
    first: toPaneTemplate(node.first),
    second: toPaneTemplate(node.second),
  };
}

/** 由模板重建窗格树：第一个叶子绑定 primary，其余叶子留空。 */
export function fromPaneTemplate(tpl: PaneTemplate, primary: number): PaneNode {
  let assigned = false;
  const build = (t: PaneTemplate): PaneNode => {
    if (t.kind === "leaf") {
      const sessionId = assigned ? null : primary;
      assigned = true;
      return { kind: "leaf", id: nextId(), sessionId };
    }
    return {
      kind: "split",
      id: nextId(),
      direction: t.direction,
      ratio: t.ratio,
      first: build(t.first),
      second: build(t.second),
    };
  };
  return build(tpl);
}

const PANE_LAYOUT_KEY = "jokershell.paneLayout.v1";

function readPaneLayouts(): Record<string, PaneTemplate> {
  try {
    if (typeof localStorage === "undefined") return {};
    const raw = localStorage.getItem(PANE_LAYOUT_KEY);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return {};
    const byProfile = (parsed as { byProfile?: unknown }).byProfile;
    if (!byProfile || typeof byProfile !== "object") return {};
    return byProfile as Record<string, PaneTemplate>;
  } catch {
    return {};
  }
}

function writePaneLayouts(byProfile: Record<string, PaneTemplate>): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(
      PANE_LAYOUT_KEY,
      JSON.stringify({ version: 1, byProfile }),
    );
  } catch {
    // 隐私模式 / 配额不足时静默降级为仅内存状态。
  }
}

export function savePaneTemplate(profileId: string, tree: PaneNode): void {
  if (!profileId) return;
  const all = readPaneLayouts();
  all[profileId] = toPaneTemplate(tree);
  writePaneLayouts(all);
}

/** 递归校验模板：拒绝损坏结构 / 非有限比例，比例钳制到 0.05–0.95，最多 8 层防止病态嵌套。 */
function sanitizePaneTemplate(t: unknown, depth = 0): PaneTemplate | null {
  if (!t || typeof t !== "object" || depth > 8) return null;
  const node = t as Record<string, unknown>;
  if (node.kind === "leaf") return { kind: "leaf" };
  if (node.kind !== "split") return null;
  const direction = node.direction;
  if (direction !== "horizontal" && direction !== "vertical") return null;
  const ratio = Number(node.ratio);
  const first = sanitizePaneTemplate(node.first, depth + 1);
  const second = sanitizePaneTemplate(node.second, depth + 1);
  if (!first || !second) return null;
  return {
    kind: "split",
    direction,
    ratio: Number.isFinite(ratio) ? Math.min(0.95, Math.max(0.05, ratio)) : 0.5,
    first,
    second,
  };
}

export function loadPaneTemplate(profileId: string): PaneTemplate | null {
  if (!profileId) return null;
  return sanitizePaneTemplate(readPaneLayouts()[profileId]);
}
