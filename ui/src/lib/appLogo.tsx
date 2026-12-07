// JokerShell 产品标识：极客风矫捷双角小丑帽 + 赛博护目镜/`>_` 终端提示符。
// - 默认（多色）版：深曜石圆角底板 + 锐利几何双角小丑帽（翡翠青 + 极客琥珀）+ `>_`；
// - mono 版：单色 currentColor、锐利双角小丑帽 + `>_`，缩到 15–20px 仍硬朗清晰。
import { useId } from "react";

export type AppLogoProps = {
  /** Tailwind 尺寸类（如 "size-4" / "size-6" / "size-11"）；svg 本身按容器等比缩放。 */
  className?: string;
  /** 单色模式：全部笔画用 currentColor，去掉底板，笔画加粗。 */
  mono?: boolean;
};

export function AppLogo({ className = "size-6", mono = false }: AppLogoProps) {
  const rawId = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const bgId = `jsh-logo-bg-${rawId}`;
  const hatLId = `jsh-logo-hatl-${rawId}`;
  const hatRId = `jsh-logo-hatr-${rawId}`;
  const accent = "var(--accent, #2dd4a7)";

  if (mono) {
    // 极客风小尺寸版：锐利几何双角小丑帽 + 双节点 + 粗笔画 `>_`。
    return (
      <svg
        className={className}
        viewBox="0 0 24 24"
        xmlns="http://www.w3.org/2000/svg"
        role="img"
        aria-label="JokerShell"
        focusable="false"
      >
        <path
          d="M12 10.5 8.5 5 3.2 8.2l3.8 1.3L8.4 11h7.2l1.4-1.5 3.8-1.3L15.5 5 12 10.5Z"
          fill="currentColor"
        />
        <circle cx="3" cy="9.8" r="1.45" fill="currentColor" />
        <circle cx="21" cy="9.8" r="1.45" fill="currentColor" />
        <path
          d="M6.8 14.3 10.4 17 6.8 19.7"
          fill="none"
          stroke="currentColor"
          strokeWidth="2.6"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
        <path
          d="M12.6 19.7H17.6"
          fill="none"
          stroke="currentColor"
          strokeWidth="2.6"
          strokeLinecap="round"
        />
      </svg>
    );
  }

  return (
    <svg
      className={className}
      viewBox="0 0 48 48"
      xmlns="http://www.w3.org/2000/svg"
      role="img"
      aria-label="JokerShell"
      focusable="false"
    >
      <defs>
        <linearGradient id={bgId} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0%" stopColor="#12222d" />
          <stop offset="100%" stopColor="#091118" />
        </linearGradient>
        <linearGradient id={hatLId} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0%" stopColor="#2dd4a7" />
          <stop offset="100%" stopColor="#0f766e" />
        </linearGradient>
        <linearGradient id={hatRId} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0%" stopColor="#f59e0b" />
          <stop offset="100%" stopColor="#ea580c" />
        </linearGradient>
      </defs>
      {/* 深曜石圆角底板 */}
      <rect x="2.5" y="2.5" width="43" height="43" rx="12" fill={`url(#${bgId})`} />
      <rect
        x="2.5"
        y="2.5"
        width="43"
        height="43"
        rx="12"
        fill="none"
        stroke={accent}
        strokeWidth="1.4"
        opacity="0.55"
      />
      {/* 锐利几何双角小丑帽 */}
      <path d="M24 21 17 10 7.2 16.4l7.2 2.4 2.4 3.2H24Z" fill={`url(#${hatLId})`} />
      <path d="M24 21 31 10l9.8 6.4-7.2 2.4-2.4 3.2H24Z" fill={`url(#${hatRId})`} />
      {/* 金属铃铛节点 */}
      <circle cx="7.4" cy="19.2" r="2.4" fill="#fbbf24" />
      <circle cx="40.6" cy="19.2" r="2.4" fill="#fbbf24" />
      <polygon points="24,18.2 26.8,21 24,23.8 21.2,21" fill="#fde68a" />
      {/* 赛博终端提示符 >_ */}
      <path
        d="M14.2 27.2 20.6 32 14.2 36.8"
        fill="none"
        stroke={accent}
        strokeWidth="3.8"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="M24 36.8H34"
        fill="none"
        stroke="#e8eef5"
        strokeWidth="3.4"
        strokeLinecap="round"
      />
    </svg>
  );
}

export default AppLogo;
