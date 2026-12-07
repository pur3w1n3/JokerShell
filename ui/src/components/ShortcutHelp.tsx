import { useEffect, useRef } from "react";
import { Keyboard, X } from "lucide-react";
import { SHORTCUT_CATALOG, type ShortcutInfo } from "../lib/shortcuts";

const SCOPES: ShortcutInfo["scope"][] = ["全局", "终端内", "终端外"];

/**
 * 快捷键总览（Ctrl+Shift+/）：按生效范围分组展示。
 * 关闭后把焦点还给打开前的元素（通常是终端或触发按钮）。
 */
export default function ShortcutHelp({ onClose }: { onClose: () => void }) {
  const closeRef = useRef<HTMLButtonElement>(null);
  const previousRef = useRef<HTMLElement | null>(null);
  // 父组件每次渲染都会传新函数：用 ref 读取最新 onClose，effect 只在挂载/卸载时跑。
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  useEffect(() => {
    previousRef.current = document.activeElement as HTMLElement | null;
    closeRef.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        onCloseRef.current();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      const prev = previousRef.current;
      if (prev && document.contains(prev)) prev.focus();
    };
  }, []);

  return (
    <div
      className="fixed inset-0 z-[95] grid place-items-center jsh-overlay"
      onMouseDown={(e) => e.target === e.currentTarget && onClose()}
    >
      <div className="animate-jsh-pop flex max-h-[min(70vh,560px)] w-[min(560px,calc(100vw-24px))] flex-col overflow-hidden rounded-dialog border border-linehi/60 bg-panel/95 shadow-2xl backdrop-blur">
        <div className="flex h-11 shrink-0 items-center gap-2 border-b border-line/70 px-4">
          <Keyboard className="size-4 text-accent" />
          <span className="text-sm font-bold">快捷键总览</span>
          <div className="flex-1" />
          <button
            ref={closeRef}
            onClick={onClose}
            aria-label="关闭快捷键总览"
            className="grid size-7 place-items-center rounded-lg text-txt2 transition hover:bg-raised hover:text-txt1"
          >
            <X className="size-4" />
          </button>
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto px-4 py-3">
          {SCOPES.map((scope) => {
            const rows = SHORTCUT_CATALOG.filter((s) => s.scope === scope);
            if (rows.length === 0) return null;
            return (
              <div key={scope} className="pb-3">
                <div className="pb-1.5 text-2xs font-semibold uppercase tracking-wider text-txt3">
                  {scope}
                </div>
                <div className="overflow-hidden rounded-lg border border-line/70">
                  {rows.map((s, i) => (
                    <div
                      key={`${scope}-${s.keys}-${s.label}`}
                      className={`flex items-center gap-3 px-2.5 py-1.5 text-xs ${
                        i % 2 === 0 ? "bg-input/40" : ""
                      }`}
                    >
                      <kbd className="shrink-0 rounded border border-line/80 bg-raised/70 px-1.5 py-0.5 font-mono text-2xs text-txt1">
                        {s.keys}
                      </kbd>
                      <span className="min-w-0 flex-1 truncate text-txt2">{s.label}</span>
                    </div>
                  ))}
                </div>
              </div>
            );
          })}
        </div>
        <div className="shrink-0 border-t border-line/70 px-4 py-2 text-2xs text-txt3">
          终端内的组合键由 xterm 优先处理；带「终端外」标记的快捷键在终端获得焦点时不拦截。
        </div>
      </div>
    </div>
  );
}
