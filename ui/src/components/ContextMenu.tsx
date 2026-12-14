// 通用右键菜单：连接列表、标签栏、终端与文件面板共用。
// 键盘：↑↓/Home/End 移动，Enter/Space 执行，Esc 关闭；禁用项带原因说明。
import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";

export interface ContextMenuItem {
  label: string;
  onClick?: () => void;
  icon?: ReactNode;
  danger?: boolean;
  disabled?: boolean;
  /** 禁用原因：菜单里以弱化文字展示，并作为 title。 */
  reason?: string;
  /** 右侧提示（快捷键 / 目标分组等）。 */
  hint?: string;
  /** 点击后保持菜单打开（用于菜单内的二级页切换）。 */
  keepOpen?: boolean;
}

export interface ContextMenuHeader {
  title: string;
  subtitle?: string;
  icon?: ReactNode;
}

export type ContextMenuEntry = ContextMenuItem | "separator";

/** 通用右键菜单：固定定位在 (x, y)，自动钳制到视口内。 */
export function ContextMenu({
  x,
  y,
  items,
  header,
  onClose,
}: {
  x: number;
  y: number;
  items: ContextMenuEntry[];
  header?: ContextMenuHeader;
  onClose: () => void;
}) {
  const menuRef = useRef<HTMLDivElement>(null);
  const restoreRef = useRef<HTMLElement | null>(null);
  const [pos, setPos] = useState({ left: x, top: y });
  const [active, setActive] = useState(-1);

  // 菜单可能比剩余空间高/宽（尤其靠近屏幕边缘时）；测量真实尺寸后钳制。
  useLayoutEffect(() => {
    const el = menuRef.current;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const margin = 8;
    setPos({
      left: Math.max(margin, Math.min(x, window.innerWidth - rect.width - margin)),
      top: Math.max(margin, Math.min(y, window.innerHeight - rect.height - margin)),
    });
  }, [x, y, items.length]);

  // 打开即聚焦菜单（键盘才有接收者），关闭时把焦点还给打开前的元素。
  useEffect(() => {
    restoreRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    menuRef.current?.focus();
    return () => {
      const el = restoreRef.current;
      if (el && document.contains(el)) el.focus();
    };
  }, []);

  // 点击菜单外任意位置关闭（覆盖层自身已铺满视口，这里兜底 Alt+Tab 等场景）。
  useEffect(() => {
    const onDown = (e: MouseEvent) => {
      if (!menuRef.current?.contains(e.target as Node)) onClose();
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [onClose]);

  const enabledIndexes = items
    .map((item, i) => (item !== "separator" && !item.disabled ? i : -1))
    .filter((i) => i >= 0);

  const move = (delta: number) => {
    if (enabledIndexes.length === 0) return;
    const cur = enabledIndexes.indexOf(active);
    const next =
      cur < 0
        ? delta > 0
          ? 0
          : enabledIndexes.length - 1
        : (cur + delta + enabledIndexes.length) % enabledIndexes.length;
    setActive(enabledIndexes[next]);
  };

  const activate = (index: number) => {
    const item = items[index];
    if (!item || item === "separator" || item.disabled || !item.onClick) return;
    item.onClick();
    if (!item.keepOpen) onClose();
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    switch (e.key) {
      case "Escape":
        e.preventDefault();
        e.stopPropagation();
        onClose();
        break;
      case "ArrowDown":
        e.preventDefault();
        move(1);
        break;
      case "ArrowUp":
        e.preventDefault();
        move(-1);
        break;
      case "Home":
        e.preventDefault();
        if (enabledIndexes.length > 0) setActive(enabledIndexes[0]);
        break;
      case "End":
        e.preventDefault();
        if (enabledIndexes.length > 0) setActive(enabledIndexes[enabledIndexes.length - 1]);
        break;
      case "Enter":
      case " ":
        e.preventDefault();
        if (active >= 0) activate(active);
        break;
      default:
        break;
    }
  };

  return (
    <div
      className="fixed inset-0 z-[60]"
      onMouseDown={(e) => {
        e.stopPropagation();
        onClose();
      }}
      onContextMenu={(e) => {
        e.preventDefault();
        onClose();
      }}
    >
      <div
        ref={menuRef}
        tabIndex={-1}
        role="menu"
        aria-label="右键菜单"
        onKeyDown={onKeyDown}
        onMouseDown={(e) => e.stopPropagation()}
        className="animate-jsh-pop jsh-glass-card absolute min-w-52 max-w-72 max-h-[75vh] overflow-y-auto rounded-xl border border-linehi/80 bg-panel/95 py-1.5 shadow-2xl ring-1 ring-black/15 outline-none backdrop-blur-xl"
        style={{ left: pos.left, top: pos.top }}
      >
        {header && (
          <div className="mx-1.5 mb-1.5 flex items-center gap-2 rounded-lg border border-line/60 bg-raised/55 px-2.5 py-1.5">
            {header.icon && (
              <span className="grid size-6 shrink-0 place-items-center rounded-md bg-panel/80">
                {header.icon}
              </span>
            )}
            <div className="min-w-0 flex-1">
              <div className="truncate text-xs font-semibold text-txt1" title={header.title}>
                {header.title}
              </div>
              {header.subtitle && (
                <div
                  className="truncate font-mono text-2xs text-txt3"
                  title={header.subtitle}
                >
                  {header.subtitle}
                </div>
              )}
            </div>
          </div>
        )}
        {items.map((item, i) =>
          item === "separator" ? (
            <div key={`separator-${i}`} role="separator" className="mx-2.5 my-1.5 h-px bg-line/70" />
          ) : (
            <button
              key={`${item.label}-${i}`}
              type="button"
              role="menuitem"
              disabled={item.disabled}
              title={item.disabled ? item.reason || item.label : item.hint || item.label}
              onMouseEnter={() => {
                if (!item.disabled) setActive(i);
              }}
              onClick={() => activate(i)}
              className={`group/mi mx-1.5 flex w-[calc(100%-12px)] items-center gap-2.5 rounded-lg px-2.5 py-1.5 text-left text-xs transition-colors disabled:cursor-not-allowed disabled:opacity-45 ${
                item.danger
                  ? "text-danger hover:bg-danger/12"
                  : "text-txt1 hover:bg-raised/90 hover:text-accent"
              } ${active === i ? (item.danger ? "bg-danger/12" : "bg-raised/90 text-accent") : ""}`}
            >
              {item.icon && (
                <span
                  className={`grid size-4 shrink-0 place-items-center transition-colors ${
                    item.danger
                      ? "text-danger/90"
                      : active === i
                        ? "text-accent"
                        : "text-txt3 group-hover/mi:text-accent"
                  }`}
                >
                  {item.icon}
                </span>
              )}
              <span className="min-w-0 flex-1 truncate">{item.label}</span>
              {item.reason && (
                <span className="max-w-28 shrink-0 truncate rounded bg-raised/80 px-1.5 py-0.5 text-2xs font-normal text-txt3">
                  {item.reason}
                </span>
              )}
              {item.hint && !item.reason && (
                <span className="shrink-0 font-mono text-2xs font-normal text-txt3">
                  {item.hint}
                </span>
              )}
            </button>
          ),
        )}
      </div>
    </div>
  );
}
