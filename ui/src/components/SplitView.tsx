// Tabby 风格嵌套分屏：纯前端 pane 树 + 可拖拽分隔条。
// 不依赖后端布局持久化；关闭窗格只改变布局，不关闭后端会话。

import { useCallback, useEffect, useRef, type ReactNode } from "react";
import { Columns2, Rows2, X } from "lucide-react";
import type { SessionInfo } from "../lib/bridge";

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

function allLeaves(node: PaneNode, out: PaneNode[] = []): PaneNode[] {
  if (node.kind === "leaf") out.push(node);
  else {
    allLeaves(node.first, out);
    allLeaves(node.second, out);
  }
  return out;
}

/** 把某个叶子拆成两个：原叶保留，新叶复制其会话（可随后在头部下拉框改选）。 */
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
      second: makeLeaf(node.sessionId),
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

/** 会话被关闭时，把Pane 置空（保留布局），而不是让悬空的 sid 继续渲染。 */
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

export function SplitView({
  tree,
  sessions,
  activePaneId,
  onFocusPane,
  onSplitPane,
  onClosePane,
  onRatioChange,
  onAssignSession,
  renderLeaf,
}: {
  tree: PaneNode;
  sessions: SessionInfo[];
  activePaneId: string | null;
  onFocusPane: (paneId: string, sid: number | null) => void;
  onSplitPane: (paneId: string, direction: PaneDirection) => void;
  onClosePane: (paneId: string) => void;
  onRatioChange: (splitId: string, ratio: number) => void;
  onAssignSession: (paneId: string, sid: number | null) => void;
  renderLeaf: (sid: number | null, paneId: string) => ReactNode;
}) {
  const isSplit = hasSplit(tree);
  return (
    <div className="flex min-h-0 min-w-0 flex-1 overflow-hidden">
      <PaneNodeView
        node={tree}
        isSplit={isSplit}
        sessions={sessions}
        activePaneId={activePaneId}
        onFocusPane={onFocusPane}
        onSplitPane={onSplitPane}
        onClosePane={onClosePane}
        onRatioChange={onRatioChange}
        onAssignSession={onAssignSession}
        renderLeaf={renderLeaf}
      />
    </div>
  );
}

function PaneNodeView({
  node,
  isSplit,
  sessions,
  activePaneId,
  onFocusPane,
  onSplitPane,
  onClosePane,
  onRatioChange,
  onAssignSession,
  renderLeaf,
}: {
  node: PaneNode;
  isSplit: boolean;
  sessions: SessionInfo[];
  activePaneId: string | null;
  onFocusPane: (paneId: string, sid: number | null) => void;
  onSplitPane: (paneId: string, direction: PaneDirection) => void;
  onClosePane: (paneId: string) => void;
  onRatioChange: (splitId: string, ratio: number) => void;
  onAssignSession: (paneId: string, sid: number | null) => void;
  renderLeaf: (sid: number | null, paneId: string) => ReactNode;
}) {
  if (node.kind === "leaf") {
    const active = node.id === activePaneId;
    const session = sessions.find((s) => s.sid === node.sessionId);
    return (
      <div
        className={`relative flex min-h-0 min-w-0 flex-1 flex-col ${
          isSplit && active ? "ring-1 ring-inset ring-accent/55" : ""
        }`}
        onMouseDown={() => onFocusPane(node.id, node.sessionId)}
      >
        {/* 仅在分屏模式下显示窗格头：单窗格时分屏入口已在主顶栏，避免双层标题栏堆叠 */}
        {isSplit && (
          <div
            className={`flex h-7 shrink-0 items-center gap-1 border-b px-2 ${
              active ? "border-accent/40 bg-raised/70" : "border-line/70 bg-panel/60"
            }`}
          >
            <span
              className={`size-1.5 shrink-0 rounded-full ${
                active ? "bg-accent" : "bg-txt3/40"
              }`}
            />
            <select
              value={node.sessionId ?? ""}
              onChange={(e) =>
                onAssignSession(
                  node.id,
                  e.target.value ? Number(e.target.value) : null,
                )
              }
              onMouseDown={(e) => e.stopPropagation()}
              className="h-5 min-w-0 max-w-[180px] flex-1 rounded-md border border-line/70 bg-input/80 px-1.5 text-2xs text-txt2 outline-none focus:border-accent"
              title="切换本窗格显示的会话"
            >
              <option value="">— 空窗格 —</option>
              {sessions.map((s) => (
                <option key={s.sid} value={s.sid}>
                  {s.proto} · {s.name}
                </option>
              ))}
            </select>
            <div className="flex-1" />
            <button
              title="水平拆分（左右）"
              className="grid size-5 shrink-0 place-items-center rounded text-txt3 hover:bg-raised hover:text-txt1"
              onMouseDown={(e) => e.stopPropagation()}
              onClick={() => onSplitPane(node.id, "horizontal")}
            >
              <Columns2 className="size-3.5" />
            </button>
            <button
              title="垂直拆分（上下）"
              className="grid size-5 shrink-0 place-items-center rounded text-txt3 hover:bg-raised hover:text-txt1"
              onMouseDown={(e) => e.stopPropagation()}
              onClick={() => onSplitPane(node.id, "vertical")}
            >
              <Rows2 className="size-3.5" />
            </button>
            <button
              title="关闭窗格（不关闭会话）"
              className="grid size-5 shrink-0 place-items-center rounded text-txt3 hover:bg-raised hover:text-danger"
              onMouseDown={(e) => e.stopPropagation()}
              onClick={() => onClosePane(node.id)}
            >
              <X className="size-3" />
            </button>
          </div>
        )}
        <div className="flex min-h-0 min-w-0 flex-1 flex-col">
          {session ? (
            renderLeaf(session.sid, node.id)
          ) : (
            <div className="grid h-full place-items-center px-4 text-center text-2xs text-txt3">
              空窗格：用上方标签或左上角下拉框选择会话
            </div>
          )}
        </div>
      </div>
    );
  }

  const horizontal = node.direction === "horizontal";
  return (
    <div className={`flex min-h-0 min-w-0 flex-1 ${horizontal ? "flex-row" : "flex-col"}`}>
      <div
        className="flex min-h-0 min-w-0"
        style={{ flex: `0 0 ${node.ratio * 100}%` }}
      >
        <PaneNodeView
          node={node.first}
          isSplit={isSplit}
          sessions={sessions}
          activePaneId={activePaneId}
          onFocusPane={onFocusPane}
          onSplitPane={onSplitPane}
          onClosePane={onClosePane}
          onRatioChange={onRatioChange}
          onAssignSession={onAssignSession}
          renderLeaf={renderLeaf}
        />
      </div>
      <Divider
        direction={node.direction}
        onRatio={(r) => onRatioChange(node.id, r)}
      />
      <div className="flex min-h-0 min-w-0 flex-1">
        <PaneNodeView
          node={node.second}
          isSplit={isSplit}
          sessions={sessions}
          activePaneId={activePaneId}
          onFocusPane={onFocusPane}
          onSplitPane={onSplitPane}
          onClosePane={onClosePane}
          onRatioChange={onRatioChange}
          onAssignSession={onAssignSession}
          renderLeaf={renderLeaf}
        />
      </div>
    </div>
  );
}

function Divider({
  direction,
  onRatio,
}: {
  direction: PaneDirection;
  onRatio: (ratio: number) => void;
}) {
  const dragging = useRef(false);
  const rectRef = useRef<DOMRect | null>(null);
  const horizontal = direction === "horizontal";

  // 拖拽结束（含取消 / 卸载）时必须恢复 userSelect，否则整页文字无法再选中。
  const endDrag = useCallback(() => {
    if (!dragging.current) return;
    dragging.current = false;
    rectRef.current = null;
    document.body.style.userSelect = "";
  }, []);
  useEffect(() => () => endDrag(), [endDrag]);

  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    e.preventDefault();
    const parent = e.currentTarget.parentElement;
    if (!parent) return;
    rectRef.current = parent.getBoundingClientRect();
    dragging.current = true;
    document.body.style.userSelect = "none";
    // 捕获指针：拖拽期间即使越过分隔条边界，move/up/cancel 仍落在本元素上，
    // 且不需要在 window 上注册全局监听（避免卸载时残留）。
    e.currentTarget.setPointerCapture(e.pointerId);
  };

  const onPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    if (!dragging.current) return;
    const rect = rectRef.current;
    if (!rect) return;
    const raw = horizontal
      ? (e.clientX - rect.left) / rect.width
      : (e.clientY - rect.top) / rect.height;
    onRatio(Math.min(0.85, Math.max(0.15, raw)));
  };

  return (
    <div
      role="separator"
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={endDrag}
      onPointerCancel={endDrag}
      onLostPointerCapture={endDrag}
      className={`shrink-0 bg-line transition-colors hover:bg-accent ${
        horizontal ? "w-1 cursor-col-resize" : "h-1 cursor-row-resize"
      }`}
    />
  );
}

// 供 Workspace 判断是否需要显示“重置布局”按钮。
export function countLeaves(node: PaneNode): number {
  return allLeaves(node).length;
}

/**
 * 按几何方向查找相邻窗格：把树按 ratio 展开成归一化矩形，
 * 取该方向上「主轴距离 + 0.5×垂直偏移」最小的叶子中心。
 * 比按叶子顺序取上/下一个更符合视觉位置（嵌套分屏时尤其明显）。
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

// ─── 分屏布局持久化模板 ─────────────────────────────────────────────────
// 后端现有的布局持久化通道（LayoutNode / SetLayout / save_workspace）只记录
// 运行期 TabId 的叶子结构，TabId 不跨重启，无法表达前端窗格 → 会话的映射。
// 且会话本身重启后不会自动恢复，所以这里用 localStorage 保存「按连接 profile」
// 的结构模板：用户再次连接同一 profile 时恢复分屏形状与比例，第一个窗格绑定
// 新会话，其余窗格留空待手动指派。取舍在最终报告中说明。

/** 只保留结构与比例的窗格模板（不含运行期会话 id / 窗格 id）。 */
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
