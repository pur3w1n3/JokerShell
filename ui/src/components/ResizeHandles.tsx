import { useEffect, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { isTauri } from "../lib/bridge";

/**
 * 无边框窗口的边缘缩放热区。
 *
 * 窗口隐藏原生边框（decorations=false）后没有系统缩放边，这里用一圈透明的
 * 鼠标热区接住按下事件，交给 Tauri 的 startResizeDragging 做原生缩放拖动。
 *
 * 最大化或全屏时窗口不可通过边缘拖动缩放，必须卸载热区，避免右侧/底部的
 * z-50 透明热区遮挡终端滚动条与屏幕边缘控件。
 */

type Dir = "North" | "South" | "East" | "West" | "NorthEast" | "NorthWest" | "SouthEast" | "SouthWest";

const EDGES: { dir: Dir; cls: string }[] = [
  { dir: "North", cls: "left-3 right-3 top-0 h-1 cursor-n-resize" },
  { dir: "South", cls: "left-3 right-3 bottom-0 h-1 cursor-s-resize" },
  { dir: "West", cls: "top-3 bottom-3 left-0 w-1 cursor-w-resize" },
  { dir: "East", cls: "top-3 bottom-3 right-0 w-1 cursor-e-resize" },
  { dir: "NorthWest", cls: "left-0 top-0 size-3 cursor-nw-resize" },
  { dir: "NorthEast", cls: "right-0 top-0 size-3 cursor-ne-resize" },
  { dir: "SouthWest", cls: "left-0 bottom-0 size-3 cursor-sw-resize" },
  { dir: "SouthEast", cls: "right-0 bottom-0 size-3 cursor-se-resize" },
];

export default function ResizeHandles() {
  const [disabled, setDisabled] = useState(false);

  useEffect(() => {
    if (!isTauri) return;
    let alive = true;
    const win = getCurrentWindow();
    const sync = async () => {
      try {
        const [max, full] = await Promise.all([win.isMaximized(), win.isFullscreen()]);
        if (alive) setDisabled(max || full);
      } catch {
        // 忽略探测异常
      }
    };
    void sync();
    let unlisten: (() => void) | undefined;
    void win
      .onResized(() => {
        void sync();
      })
      .then((un) => {
        if (!alive) un();
        else unlisten = un;
      })
      .catch(() => {});
    return () => {
      alive = false;
      unlisten?.();
    };
  }, []);

  if (!isTauri || disabled) return null;
  return (
    <div className="pointer-events-none fixed inset-0 z-50">
      {EDGES.map((e) => (
        <div
          key={e.dir}
          className={`pointer-events-auto absolute ${e.cls}`}
          onMouseDown={(ev) => {
            if (ev.button !== 0) return;
            ev.preventDefault();
            void getCurrentWindow()
              .startResizeDragging(e.dir)
              .catch(() => {});
          }}
        />
      ))}
    </div>
  );
}
