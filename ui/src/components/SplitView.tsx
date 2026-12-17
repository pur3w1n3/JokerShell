// Tabby 风格嵌套分屏：纯前端 pane 树 + 可拖拽分隔条。
// 不依赖后端布局持久化；关闭窗格只改变布局，不关闭后端会话。

import { useCallback, useEffect, useRef, type ReactNode } from "react";
import { Columns2, Rows2, X } from "lucide-react";
import type { SessionInfo } from "../lib/bridge";
import {
  hasSplit,
  type PaneDirection,
  type PaneNode,
} from "../lib/paneTree";
export {
  makeLeaf,
  findPane,
  firstLeafId,
  allLeaves,
  splitLeaf,
  closeLeaf,
  setLeafSession,
  setSplitRatio,
  pruneSessions,
  countLeaves,
  findPaneInDirection,
  resolveLeafTabState,
  resolveLeafFileContext,
  toPaneTemplate,
  fromPaneTemplate,
  savePaneTemplate,
  loadPaneTemplate,
} from "../lib/paneTree";
export type {
  PaneDirection,
  PaneNode,
  PaneTemplate,
  LeafFileContextProps,
} from "../lib/paneTree";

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
