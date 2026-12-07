import { useState } from "react";
import { Copy, Pause, Play, RotateCcw, X } from "lucide-react";
import {
  formatBytes,
  formatEta,
  formatSpeed,
  isTerminal,
  transferGroup,
  transferKindLabel,
  transferPercent,
  transferStateLabel,
  type TransferAction,
  type TransferTaskView,
} from "../lib/transfer";

interface TransfersPanelProps {
  tasks: TransferTaskView[];
  onAction: (action: TransferAction, id?: number) => void;
  onRefresh?: () => void;
}

/** 进度条颜色按状态区分，和终端/文件面板的语义色一致。 */
function barClass(state: string): string {
  switch (state) {
    case "paused":
      return "bg-warn";
    case "completed":
      return "bg-ok";
    case "failed":
      return "bg-danger";
    case "cancelled":
      return "bg-txt3";
    default:
      return "bg-accent";
  }
}

function TransferRow({
  task,
  onAction,
}: {
  task: TransferTaskView;
  onAction: TransferActionHandler;
}) {
  const [copied, setCopied] = useState(false);
  const pct = transferPercent(task.done, task.total);
  const speed = formatSpeed(task.speed);
  const eta = formatEta(task.eta);
  const canPause = task.state === "running" || task.state === "queued";
  const canResume = task.state === "paused";
  const canCancel = !isTerminal(task.state);
  const canRetry = task.state === "failed" || task.state === "cancelled";

  const copyError = () => {
    if (!task.error) return;
    void navigator.clipboard.writeText(task.error).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    });
  };

  return (
    <div className="rounded-lg border border-line/60 bg-panel/70 px-2 py-1.5">
      <div className="flex items-center gap-1.5">
        <span
          className="min-w-0 flex-1 truncate text-xs font-semibold text-txt1"
          title={task.remote || task.name}
        >
          {task.name}
        </span>
        <span className="shrink-0 rounded bg-raised px-1 py-0.5 font-mono text-2xs text-txt3">
          {transferKindLabel(task.protocol, task.direction)}
        </span>
      </div>
      <div className="mt-1 flex items-center gap-1.5 text-2xs text-txt3">
        <span className={task.state === "failed" ? "text-danger" : ""}>
          {transferStateLabel(task.state)}
        </span>
        {task.total > 0 && (
          <span className="font-mono">
            {formatBytes(task.done)}/{formatBytes(task.total)}
          </span>
        )}
        {speed && <span className="font-mono">{speed}</span>}
        {eta && <span>剩余 {eta}</span>}
        {!task.resumable && task.state === "paused" && (
          <span className="text-warn">不可续传</span>
        )}
        <div className="flex-1" />
        {canPause && (
          <button
            title="暂停"
            className="grid size-5 place-items-center rounded text-txt3 hover:bg-raised hover:text-warn"
            onClick={() => onAction("pause", task.id)}
          >
            <Pause className="size-3" />
          </button>
        )}
        {canResume && (
          <button
            title="恢复"
            className="grid size-5 place-items-center rounded text-txt3 hover:bg-raised hover:text-ok"
            onClick={() => onAction("resume", task.id)}
          >
            <Play className="size-3" />
          </button>
        )}
        {canRetry && (
          <button
            title="重试"
            className="grid size-5 place-items-center rounded text-txt3 hover:bg-raised hover:text-accent"
            onClick={() => onAction("retry", task.id)}
          >
            <RotateCcw className="size-3" />
          </button>
        )}
        {canCancel && (
          <button
            title="取消"
            className="grid size-5 place-items-center rounded text-txt3 hover:bg-raised hover:text-danger"
            onClick={() => onAction("cancel", task.id)}
          >
            <X className="size-3" />
          </button>
        )}
      </div>
      <div className="mt-1 h-1 overflow-hidden rounded-full bg-line/50">
        <div
          className={`h-full rounded-full transition-[width] duration-150 ${barClass(task.state)}`}
          style={{ width: `${pct}%` }}
        />
      </div>
      {task.error && (
        <div className="mt-1 flex items-start gap-1 text-2xs text-danger">
          <span className="min-w-0 flex-1 break-all">{task.error}</span>
          <button
            title="复制错误"
            className="grid size-4 shrink-0 place-items-center rounded text-danger/80 hover:bg-danger/10"
            onClick={copyError}
          >
            {copied ? <span className="text-[9px]">✓</span> : <Copy className="size-3" />}
          </button>
        </div>
      )}
    </div>
  );
}

type TransferActionHandler = (action: TransferAction, id?: number) => void;

/**
 * 右侧「传输」面板：按状态分组显示全部任务（含历史）。
 *
 * 目录递归传输目前显示为一个聚合任务（后端按文件路径汇总进度），不展开子项；
 * SMB 下载标记 resumable=false，恢复会从头开始。
 */
export default function TransfersPanel({ tasks, onAction, onRefresh }: TransfersPanelProps) {
  const sorted = [...tasks].sort((a, b) => b.updatedAt - a.updatedAt);
  const groups: { key: string; label: string; items: TransferTaskView[] }[] = [
    {
      key: "active",
      label: "进行中",
      items: sorted.filter((t) => transferGroup(t.state) === "active"),
    },
    {
      key: "paused",
      label: "已暂停",
      items: sorted.filter((t) => transferGroup(t.state) === "paused"),
    },
    {
      key: "finished",
      label: "历史",
      items: sorted.filter((t) => transferGroup(t.state) === "finished"),
    },
  ];
  const finished = groups[2].items.length;

  return (
    <div className="flex min-h-0 flex-col gap-2">
      <div className="flex items-center gap-1.5 text-2xs text-txt3">
        <span>
          {tasks.length} 个任务
          {finished > 0 ? ` · ${finished} 个已结束` : ""}
        </span>
        <div className="flex-1" />
        {onRefresh && (
          <button
            className="rounded px-1 text-2xs text-txt3 hover:bg-raised hover:text-txt1"
            onClick={onRefresh}
          >
            刷新
          </button>
        )}
        {finished > 0 && (
          <button
            className="rounded px-1 text-2xs text-txt3 hover:bg-raised hover:text-txt1"
            onClick={() => onAction("clear")}
          >
            清空已完成
          </button>
        )}
      </div>

      {tasks.length === 0 && (
        <div className="rounded-lg border border-dashed border-line/70 px-3 py-6 text-center text-2xs text-txt3">
          暂无传输任务
          <div className="mt-1 text-[11px] text-txt3/70">
            上传 / 下载会在 SFTP、FTP、SMB 与本地复制时出现在这里
          </div>
        </div>
      )}

      {groups.map(
        (g) =>
          g.items.length > 0 && (
            <div key={g.key} className="flex flex-col gap-1">
              <div className="px-0.5 text-2xs font-semibold text-txt2">
                {g.label}（{g.items.length}）
              </div>
              {g.items.map((t) => (
                <TransferRow key={t.id} task={t} onAction={onAction} />
              ))}
            </div>
          ),
      )}

      <div className="mt-auto px-0.5 text-[11px] leading-relaxed text-txt3/70">
        目录传输显示为聚合任务；SMB 下载不可续传，恢复会从头开始。
      </div>
    </div>
  );
}
