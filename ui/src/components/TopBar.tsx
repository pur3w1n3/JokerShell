import type React from "react";
import AppLogo from "../lib/appLogo";

/** 顶栏（两个视图共用）：品牌标识 + 当前视图标题/面包屑 + 右侧操作区。 */
export default function TopBar({
  children,
  title,
}: {
  children?: React.ReactNode;
  title: React.ReactNode;
}) {
  return (
    <div className="flex h-[var(--dens-topbar-h)] shrink-0 items-center gap-2.5 border-b border-line/80 bg-panel/80 px-[var(--dens-pad-x)] backdrop-blur">
      <div
        className="grid size-7 shrink-0 place-items-center rounded-lg text-onaccent shadow-sm"
        style={{
          background:
            "linear-gradient(135deg, color-mix(in srgb, var(--color-accent) 88%, #fff 12%), var(--color-accent))",
        }}
      >
        <AppLogo mono className="size-4" />
      </div>
      <div className="min-w-0 flex-1 truncate">{title}</div>
      <div className="flex shrink-0 items-center">{children}</div>
    </div>
  );
}
