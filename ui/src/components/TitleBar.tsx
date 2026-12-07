import { useEffect, useState, type ReactNode } from "react";
import { Copy, Minus, Square } from "lucide-react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import AppLogo from "../lib/appLogo";
import { BrandIcon } from "../lib/brandIcon";
import { isTauri } from "../lib/bridge";

type AppWindow = ReturnType<typeof getCurrentWindow>;

/** 窗口控制统一入口：浏览器预览 / IPC 不可用时静默降级，不让按钮抛错。 */
async function callWindow(fn: (win: AppWindow) => Promise<void>): Promise<void> {
  if (!isTauri) return;
  try {
    await fn(getCurrentWindow());
  } catch {
    // 浏览器预览模式、权限未授予或 IPC 异常：忽略即可。
  }
}

function ControlButton({
  label,
  onClick,
  danger = false,
  children,
}: {
  label: string;
  onClick: () => void;
  danger?: boolean;
  children: ReactNode;
}) {
  const enabled = isTauri;
  return (
    <button
      type="button"
      aria-label={label}
      title={enabled ? label : `${label}（仅桌面窗口可用）`}
      disabled={!enabled}
      onClick={onClick}
      className={
        "grid h-full w-[46px] place-items-center text-txt2 transition-colors " +
        (enabled
          ? danger
            ? "hover:bg-danger hover:text-white"
            : "hover:bg-raised hover:text-txt1"
          : "cursor-not-allowed opacity-40")
      }
    >
      {children}
    </button>
  );
}

/**
 * 自绘标题栏：隐藏原生 decorations 后，替代系统标题栏提供
 * 拖拽 / 双击最大化（由 Tauri 的 data-tauri-drag-region 原生处理）与窗口控制按钮。
 * 颜色全部走主题令牌，随深浅主题切换；品牌区只做轻量标识，避免与下方顶栏重复。
 */
export default function TitleBar({ onClose }: { onClose?: () => void }) {
  const [maximized, setMaximized] = useState(false);

  useEffect(() => {
    if (!isTauri) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;

    (async () => {
      try {
        const win = getCurrentWindow();
        setMaximized(await win.isMaximized());
        // 窗口尺寸变化时同步图标（监听走 core:event:allow-listen，已在默认能力内）。
        unlisten = await win.onResized(() => {
          void win.isMaximized().then(setMaximized).catch(() => {});
        });
        if (disposed) {
          unlisten();
          unlisten = undefined;
        }
      } catch {
        // 监听不可用时静默降级；切换最大化时仍会主动同步一次图标。
      }
    })();

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  return (
    <div className="flex h-[36px] shrink-0 items-center border-b border-line/70 bg-panel/95 text-txt2 backdrop-blur-sm">
      {/* 可拖拽区：占据除按钮外的整行。内部 logo/文案 pointer-events-none，
          让鼠标事件落到带 data-tauri-drag-region 的节点上，拖拽与双击最大化才生效。 */}
      <div
        data-tauri-drag-region
        className="flex h-full min-w-0 flex-1 items-center gap-2 pl-2.5"
      >
        <span className="pointer-events-none grid size-[22px] shrink-0 place-items-center rounded-md bg-accentdim/80 ring-1 ring-accent/25">
          <AppLogo mono className="size-[14px] text-accent" />
        </span>
        <span className="pointer-events-none truncate text-xs font-semibold tracking-wide text-txt1">
          JokerShell
        </span>
        <span className="pointer-events-none h-3 w-px bg-line/80" />
        <span className="pointer-events-none truncate text-2xs text-txt3">
          远程连接工作台
        </span>
      </div>

      {/* 按钮容器刻意放在拖拽区之外，避免点击被识别成拖拽 */}
      <div className="flex h-full shrink-0 items-center">
        <ControlButton
          label="最小化"
          onClick={() => void callWindow((win) => win.minimize())}
        >
          <Minus className="size-[14px]" />
        </ControlButton>
        <ControlButton
          label={maximized ? "还原" : "最大化"}
          onClick={() =>
            void callWindow(async (win) => {
              await win.toggleMaximize();
              setMaximized(await win.isMaximized());
            })
          }
        >
          {maximized ? <Copy className="size-[13px]" /> : <Square className="size-[13px]" />}
        </ControlButton>
        <ControlButton
          label="关闭"
          danger
          onClick={() => {
            // 主窗口由 App 统一走 quit_app（含拆分窗口）；拆分窗口默认只关自己。
            if (onClose) onClose();
            else void callWindow((win) => win.close());
          }}
        >
          <BrandIcon name="close" className="size-[15px]" />
        </ControlButton>
      </div>
    </div>
  );
}
