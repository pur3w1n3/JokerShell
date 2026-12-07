// 品牌吉祥物：6 种状态 × 深/浅两套配色。
// 资产由 assets/generate_assets.py 生成；构建用的 SVG 已复制到 ui/src/assets/mascot。
// tone 应由调用方按当前背景明暗传入（isLightBackground(background) ? "light" : "dark"）。
import welcomeDark from "../assets/mascot/welcome-dark.svg";
import welcomeLight from "../assets/mascot/welcome-light.svg";
import thinkingDark from "../assets/mascot/thinking-dark.svg";
import thinkingLight from "../assets/mascot/thinking-light.svg";
import busyDark from "../assets/mascot/busy-dark.svg";
import busyLight from "../assets/mascot/busy-light.svg";
import successDark from "../assets/mascot/success-dark.svg";
import successLight from "../assets/mascot/success-light.svg";
import cheerDark from "../assets/mascot/cheer-dark.svg";
import cheerLight from "../assets/mascot/cheer-light.svg";
import confusedDark from "../assets/mascot/confused-dark.svg";
import confusedLight from "../assets/mascot/confused-light.svg";

export type MascotState =
  | "welcome"
  | "thinking"
  | "busy"
  | "success"
  | "cheer"
  | "confused";
export type MascotTone = "dark" | "light";

const SOURCES: Record<MascotTone, Record<MascotState, string>> = {
  dark: {
    welcome: welcomeDark,
    thinking: thinkingDark,
    busy: busyDark,
    success: successDark,
    cheer: cheerDark,
    confused: confusedDark,
  },
  light: {
    welcome: welcomeLight,
    thinking: thinkingLight,
    busy: busyLight,
    success: successLight,
    cheer: cheerLight,
    confused: confusedLight,
  },
};

export function Mascot({
  state = "welcome",
  tone = "dark",
  size = 96,
  className = "",
  alt = "",
}: {
  state?: MascotState;
  tone?: MascotTone;
  /** 显示边长（px）；SVG 矢量，任意尺寸都清晰。 */
  size?: number;
  className?: string;
  alt?: string;
}) {
  return (
    <img
      src={SOURCES[tone][state]}
      width={size}
      height={size}
      alt={alt}
      draggable={false}
      className={`select-none ${className}`}
      style={{ width: size, height: size }}
    />
  );
}

export default Mascot;
