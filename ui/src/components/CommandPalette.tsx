import { useEffect, useMemo, useRef, useState } from "react";
import { CornerDownLeft } from "lucide-react";
import { BrandIcon } from "../lib/brandIcon";
import { isImeComposing } from "../lib/ime";

/** 命令面板中的一条可执行命令。 */
export interface PaletteCommand {
  id: string;
  title: string;
  /** 右侧提示（快捷键 / 目标说明）。 */
  hint?: string;
  /** 分组标题（按命令数组顺序展示）。 */
  group?: string;
  /** 额外搜索关键词（拼音、别名等）。 */
  keywords?: string;
  run: () => void;
}

/**
 * 命令面板（Ctrl+K / Ctrl+Shift+K）：
 * - 模糊过滤（空格分词，全部命中）；
 * - ↑/↓ 选择、Enter 执行、Esc 关闭；
 * - 命令本身由 App 组装，面板只负责展示与执行。
 */
export default function CommandPalette({
  open,
  commands,
  onClose,
}: {
  open: boolean;
  commands: PaletteCommand[];
  onClose: () => void;
}) {
  const [query, setQuery] = useState("");
  const [index, setIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  // 打开前的焦点：关闭后还回去（终端或触发按钮）。
  const previousFocusRef = useRef<HTMLElement | null>(null);

  const filtered = useMemo(() => {
    const tokens = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (tokens.length === 0) return commands;
    return commands.filter((c) => {
      const hay = `${c.title} ${c.group ?? ""} ${c.hint ?? ""} ${c.keywords ?? ""}`.toLowerCase();
      return tokens.every((t) => hay.includes(t));
    });
  }, [commands, query]);

  // 每次打开重置查询与选中项；关闭后不保留上次内容，并把焦点还给打开前的元素。
  useEffect(() => {
    if (!open) return;
    previousFocusRef.current = document.activeElement as HTMLElement | null;
    setQuery("");
    setIndex(0);
    const id = requestAnimationFrame(() => inputRef.current?.focus());
    return () => {
      cancelAnimationFrame(id);
      const prev = previousFocusRef.current;
      if (prev && document.contains(prev)) prev.focus();
    };
  }, [open]);

  // 查询变化后选中项可能越界。
  useEffect(() => {
    setIndex((i) => Math.min(i, Math.max(0, filtered.length - 1)));
  }, [filtered.length]);

  // 选中项滚动到可视区域。
  useEffect(() => {
    listRef.current
      ?.querySelector(`[data-palette-index="${index}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [index]);

  // 焦点不在输入框时 Escape 仍能关闭。
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose]);

  // 焦点陷阱：Tab / Shift+Tab 只在面板内循环，不会跑到背后的终端或按钮。
  const trapTab = (e: React.KeyboardEvent) => {
    if (e.key !== "Tab") return;
    const panel = panelRef.current;
    if (!panel) return;
    const items = Array.from(
      panel.querySelectorAll<HTMLElement>(
        'input, button:not([disabled]), [href], [tabindex]:not([tabindex="-1"])',
      ),
    ).filter((el) => el.offsetParent !== null);
    if (items.length === 0) return;
    const first = items[0];
    const last = items[items.length - 1];
    if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    }
  };

  if (!open) return null;

  const run = (cmd: PaletteCommand) => {
    onClose();
    // 命令里可能触发状态更新 / 异步请求；异常不应卡住面板。
    try {
      cmd.run();
    } catch (e) {
      console.error("命令执行失败", cmd.id, e);
    }
  };

  return (
    <div
      className="fixed inset-0 z-[90] flex justify-center bg-black/40 pt-[12vh] backdrop-blur-[2px]"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        ref={panelRef}
        onKeyDown={trapTab}
        role="dialog"
        aria-modal="true"
        aria-label="命令面板"
        className="animate-jsh-pop jsh-glass-card flex max-h-[60vh] w-[min(560px,calc(100vw-24px))] flex-col overflow-hidden rounded-dialog border border-linehi/70 bg-panel/95 backdrop-blur-md"
      >
        <div className="flex h-11 shrink-0 items-center gap-2 border-b border-line/70 px-3.5">
          <BrandIcon name="search" className="size-4 shrink-0 text-txt3" />
          <input
            ref={inputRef}
            className="h-full min-w-0 flex-1 bg-transparent text-sm text-txt1 outline-none placeholder:text-txt3"
            placeholder="搜索并执行命令…"
            value={query}
            onChange={(e) => {
              setQuery(e.target.value);
              setIndex(0);
            }}
            onKeyDown={(e) => {
              if (e.key === "ArrowDown") {
                e.preventDefault();
                setIndex((i) =>
                  filtered.length === 0 ? 0 : Math.min(i + 1, filtered.length - 1),
                );
              } else if (e.key === "ArrowUp") {
                e.preventDefault();
                setIndex((i) => Math.max(i - 1, 0));
              } else if (e.key === "Enter" && !isImeComposing(e)) {
                e.preventDefault();
                const cmd = filtered[index];
                if (cmd) run(cmd);
              } else if (e.key === "Escape") {
                e.preventDefault();
                onClose();
              }
            }}
          />
          <span className="shrink-0 rounded border border-line/70 px-1.5 font-mono text-2xs text-txt3">
            Esc
          </span>
        </div>
        <div ref={listRef} className="min-h-0 flex-1 overflow-y-auto py-1.5">
          {filtered.length === 0 ? (
            <div className="px-4 py-6 text-center text-xs text-txt3">没有匹配的命令</div>
          ) : (
            filtered.map((c, i) => {
              const showGroup = i === 0 || filtered[i - 1].group !== c.group;
              return (
                <div key={c.id}>
                  {showGroup && c.group && (
                    <div className="px-3.5 pb-1 pt-2 text-2xs font-semibold uppercase tracking-[0.14em] text-txt3">
                      {c.group}
                    </div>
                  )}
                  <button
                    data-palette-index={i}
                    className={`mx-1.5 flex w-[calc(100%-12px)] items-center gap-2 rounded-lg px-2.5 py-1.5 text-left text-xs transition ${
                      i === index
                        ? "bg-accentdim text-accent"
                        : "text-txt1 hover:bg-raised"
                    }`}
                    onMouseMove={() => setIndex(i)}
                    onClick={() => run(c)}
                  >
                    <span className="min-w-0 flex-1 truncate">{c.title}</span>
                    {c.hint && (
                      <span className="shrink-0 font-mono text-2xs text-txt3">
                        {c.hint}
                      </span>
                    )}
                    {i === index && <CornerDownLeft className="size-3 shrink-0 text-accent" />}
                  </button>
                </div>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
}
