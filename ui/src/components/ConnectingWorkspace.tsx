import { useEffect, useState } from "react";
import { ArrowLeft, Loader2 } from "lucide-react";
import type { Profile } from "../lib/bridge";
import Mascot from "../lib/mascot";

/**
 * 点击连接后的即时工作区占位页：
 * 后端握手/认证/加载还没完成时先打开操作窗口并给出明确进度，
 * 避免用户以为点击未生效而反复点击；SessionReady 后由真实工作区无缝替换。
 */
export default function ConnectingWorkspace({
  profile,
  themeLight,
  onBack,
}: {
  profile: Profile;
  themeLight: boolean;
  onBack: () => void;
}) {
  const [elapsed, setElapsed] = useState(0);
  useEffect(() => {
    setElapsed(0);
    const timer = window.setInterval(() => setElapsed((s) => s + 1), 1000);
    return () => window.clearInterval(timer);
  }, [profile.id, profile.name]);

  const isSsh = profile.protocol.toUpperCase() === "SSH";

  return (
    <div className="flex min-h-0 flex-1 flex-col bg-bg/40 p-2">
      <div className="relative flex min-h-0 flex-1 flex-col overflow-hidden rounded-xl border border-line/80 bg-panel/60 shadow-[0_8px_28px_-14px_rgba(0,0,0,0.45)]">
        {/* 类标签栏：立即呈现目标连接与加载状态 */}
        <div className="flex h-[var(--dens-tabbar-h)] shrink-0 items-center gap-1.5 border-b border-line/70 bg-panel/50 px-2.5">
          <div className="flex h-7 min-w-0 items-center gap-2 rounded-lg border border-accent/40 bg-accentdim px-2.5 text-2xs text-accent">
            <Loader2 className="size-3 shrink-0 animate-spin" />
            <span className="shrink-0 font-mono">{profile.protocol}</span>
            <span className="max-w-[260px] truncate font-sans font-semibold text-txt1">
              {profile.name}
            </span>
          </div>
          <span className="min-w-0 flex-1 truncate px-1 font-mono text-2xs text-txt3">
            {profile.username ? `${profile.username}@` : ""}
            {profile.address}
          </span>
          <span className="shrink-0 font-mono text-2xs tabular-nums text-txt3">
            已等待 {elapsed}s
          </span>
        </div>

        <div className="relative grid min-h-0 flex-1 place-items-center overflow-hidden p-6">
          <div
            className="pointer-events-none absolute left-1/2 top-1/2 size-[420px] -translate-x-1/2 -translate-y-1/2 rounded-full opacity-60 blur-3xl"
            style={{
              background: "color-mix(in srgb, var(--color-accent) 10%, transparent)",
            }}
          />
          <div className="relative flex w-full max-w-[460px] flex-col items-center text-center">
            <Mascot
              state="busy"
              tone={themeLight ? "light" : "dark"}
              size={96}
              className="mx-auto pb-2 drop-shadow-lg"
            />
            <div className="flex items-center gap-2 pb-2 text-base font-bold text-txt1">
              <Loader2 className="size-4 animate-spin text-accent" />
              正在打开操作窗口…
            </div>
            <div className="pb-1.5 text-xs text-txt2">
              已创建连接请求，无需重复点击；当前目标{" "}
              <span className="font-semibold text-txt1">{profile.name}</span>
            </div>
            <div className="text-2xs leading-relaxed text-txt3">
              {isSsh
                ? "正在进行 SSH 握手与认证，连接就绪后终端与 SFTP 文件面板会自动加载。"
                : "连接就绪后终端与对应操作面板会自动加载。"}
            </div>

            <div className="mt-4 w-full space-y-1.5 rounded-xl border border-line/70 bg-input/50 p-3 text-left text-2xs leading-relaxed text-txt2">
              <div className="flex items-center gap-2">
                <span className="size-1.5 shrink-0 animate-pulse rounded-full bg-accent" />
                <span>点击已生效，正在建立与目标的连接</span>
              </div>
              <div className="flex items-center gap-2 text-txt3">
                <span className="size-1.5 shrink-0 rounded-full bg-linehi" />
                <span>
                  {isSsh
                    ? "SSH 终端与 SFTP 文件通道在连接就绪后自动就绪"
                    : "终端与文件面板在连接就绪后自动就绪"}
                </span>
              </div>
            </div>

            <button
              type="button"
              onClick={onBack}
              className="mt-4 flex h-8 items-center gap-1.5 rounded-lg border border-line bg-raised px-3 text-xs text-txt2 transition hover:border-accent/50 hover:text-txt1"
            >
              <ArrowLeft className="size-3.5" />
              返回连接管理
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
