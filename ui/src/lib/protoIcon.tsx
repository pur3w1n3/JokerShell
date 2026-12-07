// 协议图标元数据与徽标：集中管理主机/协议在卡片、筛选、标签上的图标 + 配色。
import {
  Cable,
  CircleHelp,
  Folder,
  FolderSearch,
  HardDrive,
  Laptop,
  LayoutPanelLeft,
  MonitorPlay,
  ScanEye,
  ShieldCheck,
  SquareTerminal,
  TerminalSquare,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";

export type ProtoMeta = { icon: LucideIcon; color: string; label: string };

// 颜色沿用原 PROTO_COLOR 语义：accent(青绿) / 蓝 / 橙(warn) / 紫 / 绿(ok) / 灰(txt3)。
// 使用 CSS 变量优先，运行时换肤仍生效；var() 带兜底 hex，脱离主题也不空白。
export const PROTO_META: Record<string, ProtoMeta> = {
  SSH: { icon: SquareTerminal, color: "var(--accent, #2dd4a7)", label: "SSH" },
  RDP: { icon: MonitorPlay, color: "#6cb2f0", label: "RDP" },
  VNC: { icon: ScanEye, color: "var(--color-warn, #fbbf24)", label: "VNC" },
  TELNET: { icon: TerminalSquare, color: "#c39be8", label: "TELNET" },
  FTP: { icon: FolderSearch, color: "var(--color-ok, #4ade80)", label: "FTP" },
  SMB: { icon: FolderSearch, color: "#7ec8e3", label: "SMB" },
  // 串口（kind=6）：与后端 connect_serial 对应的本地设备连接。
  SERIAL: { icon: Cable, color: "var(--color-warn, #fbbf24)", label: "SERIAL" },
  // FTPS 与 FTP 同色系（绿），图标叠加盾牌语义。
  FTPS: { icon: ShieldCheck, color: "var(--color-ok, #4ade80)", label: "FTPS" },
  LOCAL: { icon: Laptop, color: "var(--color-txt3, #6b7c90)", label: "LOCAL" },
  FILE: { icon: Folder, color: "var(--color-txt3, #6b7c90)", label: "FILE" },
  PANEL: { icon: LayoutPanelLeft, color: "var(--color-txt3, #6b7c90)", label: "PANEL" },
};

// 未知协议统一回退，避免空白。
const UNKNOWN_META: ProtoMeta = {
  icon: CircleHelp,
  color: "var(--color-txt3, #6b7c90)",
  label: "OTHER",
};

/** 取协议元数据（含未知协议回退）。 */
export function protoIconMeta(proto: string): ProtoMeta {
  if (!proto) return UNKNOWN_META;
  return PROTO_META[proto.toUpperCase()] ?? UNKNOWN_META;
}

/** 取协议图标颜色（CSS color 字符串）。 */
export function protoIconColor(proto: string): string {
  return protoIconMeta(proto).color;
}

export function ProtoBadge({
  proto,
  label,
  showLabel = true,
  pill = false,
  className = "",
  iconClassName = "size-3",
}: {
  proto: string;
  label?: string;
  showLabel?: boolean;
  pill?: boolean;
  className?: string;
  iconClassName?: string;
}) {
  const meta = protoIconMeta(proto);
  const Icon = meta.icon;
  const text = label ?? meta.label;

  if (pill) {
    return (
      <span
        className={`inline-flex items-center gap-1 rounded px-1.5 py-1 font-mono text-2xs font-bold ${className}`}
        style={{
          color: meta.color,
          backgroundColor: `color-mix(in srgb, ${meta.color} 14%, transparent)`,
        }}
        title={text}
      >
        <Icon className={iconClassName} />
        {showLabel && <span>{text}</span>}
      </span>
    );
  }

  return (
    <span
      className={`inline-flex items-center gap-1 font-mono text-2xs font-bold ${className}`}
      title={text}
    >
      <Icon className={iconClassName} style={{ color: meta.color }} />
      {showLabel && <span style={{ color: meta.color }}>{text}</span>}
    </span>
  );
}
