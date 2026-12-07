// 主机操作系统图标：多色发行版 logo 为自绘品牌色 SVG，单色 lucide 图标改用主题令牌。
// OS kind 与后端 DTO 的字符串契约保持一致；未知/空值统一回退 CircleHelp。
// 单色字形（Apple / Android / Network / Docker / CircleHelp）与占位灰统一走 --color-* 变量，
// 随背景明暗系反转，避免浅色面板上浅灰/亮绿图标对比度不足。
import { Apple, Bot, CircleHelp, Container, Network } from "lucide-react";

/** 前后端统一的 OS kind 字符串（空字符串等价于 "unknown"）。 */
export type OsKind =
  | "windows10"
  | "windows11"
  | "windowsserver"
  | "ubuntu"
  | "debian"
  | "redhat"
  | "centos"
  | "fedora"
  | "macos"
  | "freebsd"
  | "linux"
  | "android"
  | "network"
  | "docker"
  | "unknown";

/** 供筛选 / 提示 / 元数据复用；当前不提供手动选择器（OS 由连接的服务器自动匹配）。 */
export const OS_KINDS: { value: string; label: string }[] = [
  { value: "unknown", label: "自动识别（未知）" },
  { value: "windows10", label: "Windows 10" },
  { value: "windows11", label: "Windows 11" },
  { value: "windowsserver", label: "Windows Server" },
  { value: "ubuntu", label: "Ubuntu" },
  { value: "debian", label: "Debian" },
  { value: "redhat", label: "Red Hat" },
  { value: "centos", label: "CentOS" },
  { value: "fedora", label: "Fedora" },
  { value: "macos", label: "macOS" },
  { value: "freebsd", label: "FreeBSD" },
  { value: "linux", label: "Linux" },
  { value: "android", label: "Android" },
  { value: "network", label: "网络设备" },
  { value: "docker", label: "Docker" },
];

const LABELS: Record<string, string> = {
  windows10: "Windows 10",
  windows11: "Windows 11",
  windowsserver: "Windows Server",
  ubuntu: "Ubuntu",
  debian: "Debian",
  redhat: "Red Hat",
  centos: "CentOS",
  fedora: "Fedora",
  macos: "macOS",
  freebsd: "FreeBSD",
  linux: "Linux",
  android: "Android",
  network: "网络设备",
  docker: "Docker",
  unknown: "自动识别",
};

/** 中文显示名。空值表示尚未探测到（待识别），未识别字符串归为未知。 */
export function osLabel(kind: string): string {
  if (!kind) return "待识别";
  return LABELS[kind] ?? "未知系统";
}

/** 归一化：空 / 大小写差异 / 未识别字符串 → unknown。 */
function normalize(kind: string): string {
  if (!kind) return "unknown";
  const k = kind.toLowerCase();
  return k in LABELS ? k : "unknown";
}

/** 自绘 SVG 的统一外壳。 */
function Svg({ className, children }: { className: string; children: React.ReactNode }) {
  return (
    <svg
      className={className}
      viewBox="0 0 24 24"
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
      focusable="false"
    >
      {children}
    </svg>
  );
}

/** Windows 四色窗；win11 用圆角，win10 用直角。 */
function Windows({ className, rounded }: { className: string; rounded: boolean }) {
  const r = rounded ? 0.8 : 0;
  return (
    <Svg className={className}>
      <rect x="2.6" y="2.6" width="8.6" height="8.6" rx={r} fill="#F25022" />
      <rect x="12.8" y="2.6" width="8.6" height="8.6" rx={r} fill="#7FBA00" />
      <rect x="2.6" y="12.8" width="8.6" height="8.6" rx={r} fill="#00A4EF" />
      <rect x="12.8" y="12.8" width="8.6" height="8.6" rx={r} fill="#FFB900" />
    </Svg>
  );
}

/** Windows Server：四格蓝窗 + 小齿轮。 */
function WindowsServer({ className }: { className: string }) {
  return (
    <Svg className={className}>
      <rect x="2.6" y="2.6" width="8.6" height="8.6" rx="0.6" fill="#00A4EF" />
      <rect x="12.8" y="2.6" width="8.6" height="8.6" rx="0.6" fill="#0078D4" />
      <rect x="2.6" y="12.8" width="8.6" height="8.6" rx="0.6" fill="#0078D4" />
      <rect x="12.8" y="12.8" width="8.6" height="8.6" rx="0.6" fill="#005A9E" />
      <g fill="#F2F6FA">
        <rect x="16.4" y="13.7" width="1.2" height="2.6" rx="0.4" />
        <rect x="16.4" y="20.3" width="1.2" height="2.6" rx="0.4" />
        <rect x="13.5" y="16.6" width="2.6" height="1.2" rx="0.4" />
        <rect x="20.3" y="16.6" width="2.6" height="1.2" rx="0.4" />
        <circle cx="17" cy="17.8" r="2.9" fill="#F2F6FA" />
        <circle cx="17" cy="17.8" r="1.2" fill="#005A9E" />
      </g>
    </Svg>
  );
}

/** Ubuntu：橙圆 + 三个白色同心圆。 */
function Ubuntu({ className }: { className: string }) {
  return (
    <Svg className={className}>
      <circle cx="12" cy="12" r="9.2" fill="#E95420" />
      <circle cx="12" cy="5.9" r="1.9" fill="#fff" />
      <circle cx="6.7" cy="15.6" r="1.9" fill="#fff" />
      <circle cx="17.3" cy="15.6" r="1.9" fill="#fff" />
    </Svg>
  );
}

/** Debian：红色螺旋（简化 swirl）。 */
function Debian({ className }: { className: string }) {
  return (
    <Svg className={className}>
      <path
        d="M15.6 4.8C10.9 3.4 6.2 6 5.3 10.2c-.7 3.4 1.3 6.6 4.6 6.6 2.8 0 4.7-2.1 4.1-4.4-.5-1.9-2.5-2.8-4-1.8-1.1.7-1.1 2.3.2 2.6"
        fill="none"
        stroke="#D4004A"
        strokeWidth="2.3"
        strokeLinecap="round"
      />
      <circle cx="17.6" cy="16.8" r="1.6" fill="#A80030" />
    </Svg>
  );
}

/** Red Hat：红色帽子 + 白带 + 深色帽檐。 */
function RedHat({ className }: { className: string }) {
  return (
    <Svg className={className}>
      <path d="M3.6 15.2h16.8c0 1.2-3.8 2.1-8.4 2.1s-8.4-.9-8.4-2.1z" fill="#1B1B1B" />
      <path
        d="M6.4 14.9V9.3c0-1.1.4-2 1.2-2.7C8.7 5.8 10.3 5.2 12 5.2s3.3.6 4.4 1.4c.8.7 1.2 1.6 1.2 2.7v5.6H6.4z"
        fill="#EE0000"
      />
      <path d="M6.4 12.6h11.2v2H6.4z" fill="#fff" opacity="0.92" />
    </Svg>
  );
}

/** CentOS：蓝色齿轮环（断续圆）+ 红色菱形核心。 */
function CentOS({ className }: { className: string }) {
  return (
    <Svg className={className}>
      <circle
        cx="12"
        cy="12"
        r="8.3"
        fill="none"
        stroke="#0054A6"
        strokeWidth="3.1"
        strokeDasharray="9.5 3.6"
      />
      <rect
        x="9.4"
        y="9.4"
        width="5.2"
        height="5.2"
        rx="0.9"
        fill="#E0301E"
        transform="rotate(45 12 12)"
      />
    </Svg>
  );
}

/** Fedora：蓝色旋涡。 */
function Fedora({ className }: { className: string }) {
  return (
    <Svg className={className}>
      <path
        d="M19 8.4c-1.9-2.5-5.6-3-8.1-1.2-1 .7-1.7 1.7-2 2.9M5 15.6c1.9 2.5 5.6 3 8.1 1.2 1-.7 1.7-1.7 2-2.9"
        fill="none"
        stroke="#2496ED"
        strokeWidth="2.5"
        strokeLinecap="round"
      />
      <path
        d="M8.7 9.1c1.9-1.3 4.4-1.2 6.1.4M15.3 14.9c-1.9 1.3-4.4 1.2-6.1-.4"
        fill="none"
        stroke="#294172"
        strokeWidth="1.9"
        strokeLinecap="round"
      />
    </Svg>
  );
}

/** FreeBSD：红色简化 daemon（带角的小恶魔脸）。 */
function FreeBSD({ className }: { className: string }) {
  return (
    <Svg className={className}>
      <path
        d="M7.2 6.6 5.9 3l3.7 2.2a8.4 8.4 0 0 1 4.8 0L18.1 3l-1.3 3.6a8.4 8.4 0 0 1 1.3 4.6c0 4.5-3.6 8.1-8.1 8.1S2 15.7 2 11.2c0-1.7.5-3.2 1.4-4.6z"
        fill="#D0453F"
      />
      <circle cx="9.4" cy="12" r="1.15" fill="#fff" />
      <circle cx="14.6" cy="12" r="1.15" fill="#fff" />
      <path d="M9.8 16.2h4.4l-2.2 1.6z" fill="#fff" />
    </Svg>
  );
}

/** Linux：简化企鹅轮廓（Tux）。 */
function Linux({ className }: { className: string }) {
  return (
    <Svg className={className}>
      <ellipse cx="12" cy="14.6" rx="5.3" ry="6.4" fill="#F2F4F7" />
      <ellipse cx="12" cy="16.3" rx="3.2" ry="4.5" fill="#2B3138" />
      <circle cx="12" cy="7.3" r="3.5" fill="#F2F4F7" />
      <circle cx="10.8" cy="7" r="0.62" fill="#161A1F" />
      <circle cx="13.2" cy="7" r="0.62" fill="#161A1F" />
      <path d="M12 8.1 10.8 9.3h2.4z" fill="#F5A623" />
      <path d="M7.3 19.6 5.6 21.2h3.4zM16.7 19.6l1.7 1.6h-3.4z" fill="#F5A623" />
    </Svg>
  );
}

/** 根据归一化 kind 渲染具体图标。 */
function glyph(kind: string, className: string): React.ReactNode {
  switch (kind) {
    case "windows10":
      return <Windows className={className} rounded={false} />;
    case "windows11":
      return <Windows className={className} rounded />;
    case "windowsserver":
      return <WindowsServer className={className} />;
    case "ubuntu":
      return <Ubuntu className={className} />;
    case "debian":
      return <Debian className={className} />;
    case "redhat":
      return <RedHat className={className} />;
    case "centos":
      return <CentOS className={className} />;
    case "fedora":
      return <Fedora className={className} />;
    case "macos":
      return <Apple className={className} style={{ color: "var(--color-txt1)" }} />;
    case "freebsd":
      return <FreeBSD className={className} />;
    case "linux":
      return <Linux className={className} />;
    case "android":
      return <Bot className={className} style={{ color: "var(--color-ok)" }} />;
    case "network":
      return <Network className={className} style={{ color: "var(--color-icon-blue)" }} />;
    case "docker":
      return <Container className={className} style={{ color: "var(--color-icon-blue)" }} />;
    case "unknown":
    default:
      return <CircleHelp className={className} style={{ color: "var(--color-txt2)" }} />;
  }
}

/**
 * 主机操作系统图标。
 * - kind 为空 → 中性「待识别」外观（CircleHelp + 灰蓝），title="待识别"。
 * - kind 未识别 → CircleHelp 回退，不空白、不崩溃。
 */
export function OsIcon({
  kind,
  className = "size-3.5",
  title,
}: {
  kind: string | undefined | null;
  className?: string;
  title?: string;
}) {
  const label = title ?? osLabel(kind ?? "");
  const normalized = normalize(kind ?? "");
  const color = kind ? undefined : "var(--color-txt3)";
  return (
    <span
      className="inline-flex shrink-0 items-center"
      title={label}
      role="img"
      aria-label={label}
    >
      <span style={color ? { color } : undefined} className="inline-flex">
        {glyph(normalized, className)}
      </span>
    </span>
  );
}
