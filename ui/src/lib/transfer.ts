/**
 * 统一传输中心的共享类型与纯逻辑。
 *
 * 这里不依赖 React / Tauri，Node 可直接导入测试（`node --test ui/tests/transfer.test.ts`）。
 */

/** 任务状态（与后端 TransferRecord.state 一致）。 */
export type TransferState =
  | "queued"
  | "running"
  | "paused"
  | "completed"
  | "failed"
  | "cancelled";

/** 传输任务视图：事件与 list_transfers 快照的统一形状。 */
export interface TransferTaskView {
  id: number;
  sessionId?: number;
  protocol: string;
  direction: string;
  name: string;
  local?: string;
  remote?: string;
  state: string;
  done: number;
  total: number;
  offset: number;
  resumable: boolean;
  error?: string | null;
  speed: number;
  eta?: number | null;
  updatedAt: number;
}

/** 后端 "transfer" 事件的载荷（旧字段与新字段并存）。 */
export interface TransferEventPayload {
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
}

/** 传输面板可执行的操作。 */
export type TransferAction = "pause" | "resume" | "cancel" | "retry" | "clear";

/** 终态：不会再变化，进入历史分组。 */
export function isTerminal(state: string): boolean {
  return state === "completed" || state === "failed" || state === "cancelled";
}

/** 面板分组：进行中 / 已暂停 / 历史。 */
export function transferGroup(state: string): "active" | "paused" | "finished" {
  if (state === "paused") return "paused";
  if (isTerminal(state)) return "finished";
  return "active";
}

/** 状态中文标签。 */
export function transferStateLabel(state: string): string {
  switch (state) {
    case "queued":
      return "排队中";
    case "running":
      return "传输中";
    case "paused":
      return "已暂停";
    case "completed":
      return "已完成";
    case "failed":
      return "失败";
    case "cancelled":
      return "已取消";
    default:
      return state || "未知";
  }
}

/** 方向/协议短标签，例如「SFTP ↑」。 */
export function transferKindLabel(protocol: string, direction: string): string {
  const proto = (protocol || "").toUpperCase() || "?";
  const arrow = direction === "upload" ? "↑" : direction === "download" ? "↓" : "";
  return arrow ? `${proto} ${arrow}` : proto;
}

/** 进度百分比（0–100 整数；total 未知时为 0）。 */
export function transferPercent(done: number, total: number): number {
  if (!Number.isFinite(total) || total <= 0) return 0;
  const pct = (Math.max(0, done) / total) * 100;
  return Math.max(0, Math.min(100, Math.round(pct)));
}

/** 字节数 → 简短可读文本（B / KB / MB / GB / TB）。 */
export function formatBytes(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = n;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  // 字节数不带小数；其余保留一位。
  return unit === 0 ? `${Math.round(value)} B` : `${value.toFixed(1)} ${units[unit]}`;
}

/** 速度（字节/秒）→ 文本；未知返回空串。 */
export function formatSpeed(bps: number | null | undefined): string {
  if (!bps || !Number.isFinite(bps) || bps <= 0) return "";
  return `${formatBytes(bps)}/s`;
}

/** 剩余秒数 → 「12s」「3m 05s」「1h 02m」；未知返回空串。 */
export function formatEta(sec: number | null | undefined): string {
  if (sec == null || !Number.isFinite(sec) || sec < 0) return "";
  const s = Math.round(sec);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const rs = s % 60;
  if (m < 60) return `${m}m ${String(rs).padStart(2, "0")}s`;
  const h = Math.floor(m / 60);
  return `${h}h ${String(m % 60).padStart(2, "0")}m`;
}

/** 状态栏/行内一行摘要：`45% · 1.2 MB/s · 剩余 12s`。 */
export function summarizeTransfer(
  t: Pick<TransferTaskView, "state" | "done" | "total" | "speed" | "eta">,
): string {
  const parts: string[] = [transferStateLabel(t.state)];
  if (t.total > 0 || t.done > 0) {
    parts.push(`${transferPercent(t.done, t.total)}%`);
    parts.push(`${formatBytes(t.done)}/${formatBytes(t.total)}`);
  }
  const speed = formatSpeed(t.speed);
  if (speed) parts.push(speed);
  const eta = formatEta(t.eta);
  if (eta) parts.push(`剩余 ${eta}`);
  return parts.join(" · ");
}

/**
 * 把一条 transfer 事件并入任务表。
 *
 * - 终态任务保留在历史里（不删除），由「清空已完成」显式清理；
 * - 进度单调：事件乱序/回退时不覆盖更大的 done；
 * - 旧事件没有 taskId 时原样返回（调用方继续走 transferText）。
 */
export function mergeTransferEvent(
  tasks: Map<number, TransferTaskView>,
  ev: TransferEventPayload,
  now = Date.now(),
): Map<number, TransferTaskView> {
  if (typeof ev.taskId !== "number") return tasks;
  const id = ev.taskId;
  const prev = tasks.get(id);
  // 重新排队（重试/恢复）意味着新一轮开始：接受更小的 done（不可续传会从头）。
  const restarted = ev.state === "queued";
  const next: TransferTaskView = {
    id,
    sessionId: prev?.sessionId,
    protocol: ev.protocol ?? prev?.protocol ?? "",
    direction: ev.direction ?? prev?.direction ?? "",
    name: ev.name ?? prev?.name ?? `任务 ${id}`,
    local: prev?.local,
    remote: prev?.remote,
    state: ev.state ?? prev?.state ?? "running",
    done: restarted
      ? (ev.done ?? 0)
      : Math.max(prev?.done ?? 0, ev.done ?? 0),
    total: Math.max(prev?.total ?? 0, ev.total ?? 0),
    offset: ev.offset ?? prev?.offset ?? 0,
    resumable: ev.resumable ?? prev?.resumable ?? false,
    error: ev.error ?? (restarted ? null : prev?.error ?? null),
    speed: ev.speed !== undefined ? ev.speed : prev?.speed ?? 0,
    eta: ev.eta !== undefined ? ev.eta : prev?.eta ?? null,
    updatedAt: now,
  };
  // 终态时把 done 归一到 total（后端也做，这里兜底旧事件）。
  if (next.state === "completed" && next.total > 0) next.done = next.total;
  if (next.state !== "running" && next.state !== "queued") next.speed = 0;
  const out = new Map(tasks);
  out.set(id, next);
  return out;
}

/** list_transfers 快照 → 任务表（后到的快照覆盖旧记录，历史保留）。 */
export function mergeTransferRecords(
  tasks: Map<number, TransferTaskView>,
  records: TransferTaskView[],
): Map<number, TransferTaskView> {
  const out = new Map(tasks);
  for (const r of records) {
    const prev = out.get(r.id);
    // 慢到的 list_transfers 快照不能把已完成的任务改回 running：
    // 同一任务以 updatedAt 更新的一方为准（快照缺时间戳时才接受）。
    if (prev && (prev.updatedAt ?? 0) > (r.updatedAt ?? 0)) continue;
    out.set(r.id, {
      ...r,
      updatedAt: r.updatedAt ?? Date.now(),
    });
  }
  return out;
}
