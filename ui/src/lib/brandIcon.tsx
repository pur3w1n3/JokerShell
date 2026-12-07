// 品牌线性图标（assets/icons）：用 CSS mask 保留 currentColor 与尺寸语义，
// 这样既能用上设计的图标，又不必为每个图标手写一份 React path。
import ai from "../assets/icons/ai.svg";
import close from "../assets/icons/close.svg";
import connection from "../assets/icons/connection.svg";
import download from "../assets/icons/download.svg";
import folder from "../assets/icons/folder.svg";
import forward from "../assets/icons/forward.svg";
import refresh from "../assets/icons/refresh.svg";
import search from "../assets/icons/search.svg";
import settings from "../assets/icons/settings.svg";
import terminal from "../assets/icons/terminal.svg";
import transfer from "../assets/icons/transfer.svg";
import upload from "../assets/icons/upload.svg";

export const BRAND_ICONS = {
  ai,
  close,
  connection,
  download,
  folder,
  forward,
  refresh,
  search,
  settings,
  terminal,
  transfer,
  upload,
} as const;

export type BrandIconName = keyof typeof BRAND_ICONS;

/** 单色品牌图标：颜色取 currentColor，尺寸由 className 控制（如 size-4）。 */
export function BrandIcon({
  name,
  className = "size-4",
}: {
  name: BrandIconName;
  className?: string;
}) {
  const url = `url("${BRAND_ICONS[name]}")`;
  return (
    <span
      aria-hidden="true"
      className={className}
      style={{
        display: "inline-block",
        backgroundColor: "currentColor",
        maskImage: url,
        WebkitMaskImage: url,
        maskRepeat: "no-repeat",
        WebkitMaskRepeat: "no-repeat",
        maskSize: "100% 100%",
        WebkitMaskSize: "100% 100%",
      }}
    />
  );
}

export default BrandIcon;
