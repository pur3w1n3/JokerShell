import { useCallback, useEffect, useState } from "react";
import { Download, ExternalLink, RefreshCw, ShieldCheck, Sparkles, X } from "lucide-react";
import {
  api,
  onEvent,
  type UpdateCheckResult,
  type UpdateProgressEvent,
} from "../lib/bridge";

function formatBytes(bytes: number): string {
  if (!bytes || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function formatDate(iso: string): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleDateString("zh-CN", {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
  });
}

/**
 * 通用更新状态面板：供「设置 → 关于」与「首次打开程序更新弹框」复用。
 * 下载策略：先完整下载更新包并校验 SHA-256，校验通过后再退出程序启动安装器。
 */
export function UpdatePanel({
  initialResult,
  autoCheck = false,
  onResult,
}: {
  initialResult?: UpdateCheckResult | null;
  autoCheck?: boolean;
  onResult?: (res: UpdateCheckResult) => void;
}) {
  const [result, setResult] = useState<UpdateCheckResult | null>(initialResult ?? null);
  const [checking, setChecking] = useState(false);
  const [updating, setUpdating] = useState(false);
  const [error, setError] = useState("");
  const [progress, setProgress] = useState<UpdateProgressEvent | null>(null);

  useEffect(() => {
    if (initialResult) setResult(initialResult);
  }, [initialResult]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onEvent("update:progress", (p: UpdateProgressEvent) => {
      if (!disposed) setProgress(p);
    }).then((u) => {
      if (disposed) u();
      else unlisten = u;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const runCheck = useCallback(async () => {
    setChecking(true);
    setError("");
    try {
      const res = await api.checkForUpdate();
      setResult(res);
      onResult?.(res);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setChecking(false);
    }
  }, [onResult]);

  useEffect(() => {
    if (autoCheck && !initialResult) {
      void runCheck();
    }
  }, [autoCheck, initialResult, runCheck]);

  const runDownloadAndInstall = useCallback(async () => {
    if (!result?.assetUrl || !result.assetName) return;
    setUpdating(true);
    setError("");
    setProgress({
      phase: "downloading",
      downloaded: 0,
      total: result.assetSize,
      percent: 0,
      message: "正在准备下载更新包…",
    });
    try {
      // 1. 先完整下载更新包并校验 SHA-256（期间不退出程序）。
      const localPath = await api.downloadUpdate(
        result.assetUrl,
        result.assetName,
        result.checksumsUrl,
      );
      // 2. 完整下载并校验通过后，拉起安装程序并退出当前应用。
      await api.installDownloadedUpdate(localPath);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setUpdating(false);
    }
  }, [result]);

  return (
    <div className="flex flex-col gap-2.5 rounded-xl border border-line/80 bg-input/60 p-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Sparkles className="size-4 text-accent" />
          <span className="text-xs font-semibold text-txt1">软件更新</span>
          {result && (
            <span className="rounded-full border border-line/80 bg-raised/70 px-2 py-0.5 text-2xs text-txt3">
              {result.installMode === "installed" ? "安装版（支持在线更新）" : "免安装版"}
            </span>
          )}
        </div>
        <div className="flex items-center gap-2">
          <button
            type="button"
            disabled={checking || updating}
            onClick={() => void runCheck()}
            className="flex h-7 items-center gap-1.5 rounded-lg border border-line/80 bg-raised px-2.5 text-2xs font-medium text-txt2 transition hover:border-accent hover:text-txt1 disabled:opacity-50"
          >
            <RefreshCw className={`size-3 ${checking ? "animate-spin" : ""}`} />
            {checking ? "检查中…" : "检查更新"}
          </button>
          {result?.hasUpdate && result.canAutoUpdate && (
            <button
              type="button"
              disabled={updating}
              onClick={() => void runDownloadAndInstall()}
              className="flex h-7 items-center gap-1.5 rounded-lg bg-accent px-3 text-2xs font-semibold text-onaccent transition hover:brightness-110 disabled:opacity-60"
            >
              <Download className="size-3" />
              {updating ? "正在更新…" : `下载并更新 v${result.latestVersion}`}
            </button>
          )}
          {result?.hasUpdate && !result.canAutoUpdate && result.releaseUrl && (
            <button
              type="button"
              onClick={() => void api.openExternalUrl(result.releaseUrl)}
              className="flex h-7 items-center gap-1.5 rounded-lg bg-accent px-3 text-2xs font-semibold text-onaccent transition hover:brightness-110"
            >
              <ExternalLink className="size-3" />
              前往下载 v{result.latestVersion}
            </button>
          )}
        </div>
      </div>

      {error && (
        <div className="rounded-lg border border-danger/40 bg-danger/10 px-2.5 py-1.5 text-2xs text-danger">
          {error}
        </div>
      )}

      {updating && progress && (
        <div className="flex flex-col gap-1.5 rounded-lg border border-accent/30 bg-panel/80 p-2.5">
          <div className="flex items-center justify-between text-2xs text-txt2">
            <span>{progress.message}</span>
            <span className="font-mono text-accent">
              {progress.percent}%
              {progress.total > 0
                ? ` (${formatBytes(progress.downloaded)} / ${formatBytes(progress.total)})`
                : progress.downloaded > 0
                  ? ` (${formatBytes(progress.downloaded)})`
                  : ""}
            </span>
          </div>
          <div className="h-1.5 w-full overflow-hidden rounded-full bg-raised">
            <div
              className="h-full rounded-full bg-accent transition-all duration-150"
              style={{ width: `${Math.max(4, progress.percent)}%` }}
            />
          </div>
        </div>
      )}

      {result && (
        <div className="flex flex-col gap-2">
          <div className="flex flex-wrap items-center gap-2 text-2xs">
            {result.hasUpdate ? (
              <span className="rounded-full border border-accent/40 bg-accentdim px-2 py-0.5 font-semibold text-accent">
                发现新版本 v{result.latestVersion}
              </span>
            ) : (
              <span className="flex items-center gap-1 text-ok">
                <ShieldCheck className="size-3.5" />
                当前已是最新版本（v{result.currentVersion}）
              </span>
            )}
            {result.publishedAt && (
              <span className="text-txt3">发布日期：{formatDate(result.publishedAt)}</span>
            )}
            {result.assetSize > 0 && result.hasUpdate && (
              <span className="text-txt3">安装包大小：{formatBytes(result.assetSize)}</span>
            )}
            {result.releaseUrl && (
              <button
                type="button"
                onClick={() => void api.openExternalUrl(result.releaseUrl)}
                className="ml-auto flex items-center gap-1 text-accent hover:underline"
              >
                GitHub Release
                <ExternalLink className="size-3" />
              </button>
            )}
          </div>

          {result.hasUpdate && !result.canAutoUpdate && (
            <div className="rounded-lg border border-warn/30 bg-warn/10 px-2.5 py-1.5 text-2xs text-txt2">
              {result.installMode === "portable"
                ? "当前为免安装版，请前往 GitHub Release 下载新版压缩包，或改用安装版以支持一键在线更新。"
                : "未在当前 Release 中找到适配本平台架构的安装包，请前往 GitHub Release 手动下载。"}
            </div>
          )}

          <div className="flex flex-col gap-1">
            <div className="text-2xs font-semibold text-txt3">
              更新内容（v{result.latestVersion}）
            </div>
            <pre className="max-h-48 overflow-auto whitespace-pre-wrap break-words rounded-lg border border-line/70 bg-panel/80 p-2.5 font-sans text-2xs leading-relaxed text-txt2 select-text">
              {result.releaseNotes || "该版本未填写更新说明。"}
            </pre>
          </div>
        </div>
      )}
    </div>
  );
}

/** 首次打开程序 / 点击更新按钮弹出的更新窗口。 */
export function UpdateModal({
  initialResult,
  onResult,
  onClose,
}: {
  initialResult?: UpdateCheckResult | null;
  onResult?: (res: UpdateCheckResult) => void;
  onClose: () => void;
}) {
  return (
    <div
      className="jsh-overlay fixed inset-0 z-50 grid place-items-center p-4"
      onClick={onClose}
      onKeyDown={(e) => {
        if (e.key === "Escape") onClose();
      }}
    >
      <div
        className="animate-jsh-pop jsh-shadow-panel flex w-full max-w-xl flex-col overflow-hidden rounded-2xl border border-linehi/80 bg-panel"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between border-b border-line/80 px-4 py-3">
          <div className="flex items-center gap-2 text-sm font-semibold text-txt1">
            <Sparkles className="size-4 text-accent" />
            检查与安装更新
          </div>
          <button
            type="button"
            onClick={onClose}
            className="grid size-7 place-items-center rounded-lg text-txt3 hover:bg-raised hover:text-txt1"
            title="关闭"
          >
            <X className="size-4" />
          </button>
        </div>
        <div className="p-4">
          <UpdatePanel
            initialResult={initialResult}
            autoCheck={!initialResult}
            onResult={onResult}
          />
        </div>
      </div>
    </div>
  );
}
