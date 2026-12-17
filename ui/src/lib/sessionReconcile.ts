// App resync 会话校对纯逻辑：保留断线保活/重连中/刚新建宽限标签，清理幽灵标签。

import type { SessionInfo } from "./bridge";

export interface ResyncReconcileContext {
  now: number;
  hidden: Set<number>;
  reconnecting: Set<number>;
  preservedDisconnected: Set<number>;
  addedAt: Map<number, number>;
  freshWindowMs?: number;
}

export interface ResyncReconcileResult {
  sessions: SessionInfo[];
  activeSid: number | null;
}

export function reconcileSessionsOnResync(
  current: SessionInfo[],
  snapshot: SessionInfo[],
  activeSid: number | null,
  ctx: ResyncReconcileContext,
): ResyncReconcileResult {
  const freshWindowMs = ctx.freshWindowMs ?? 1000;
  const visible = snapshot.filter((s) => !ctx.hidden.has(s.sid));
  const inSnapshot = new Set(visible.map((s) => s.sid));
  const keptLocal = current.filter(
    (s) =>
      !inSnapshot.has(s.sid) &&
      !ctx.hidden.has(s.sid) &&
      (ctx.reconnecting.has(s.sid) ||
        ctx.preservedDisconnected.has(s.sid) ||
        (ctx.addedAt.get(s.sid) ?? 0) > ctx.now - freshWindowMs),
  );
  const sessions = [...visible, ...keptLocal];
  let nextActive = activeSid;
  if (activeSid != null) {
    const keepActive =
      ctx.reconnecting.has(activeSid) ||
      ctx.preservedDisconnected.has(activeSid) ||
      sessions.some((s) => s.sid === activeSid);
    if (!keepActive) nextActive = sessions[0]?.sid ?? activeSid;
  } else {
    nextActive = sessions[0]?.sid ?? null;
  }
  return { sessions, activeSid: nextActive };
}
