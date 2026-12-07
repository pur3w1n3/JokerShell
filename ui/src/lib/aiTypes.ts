//! AI 面板时间线的共享类型（流式文本段与工具调用卡片按到达顺序排列）。

/** 一次工具调用的可展示卡片（由后端 ai:tool 事件驱动）。 */
export interface AiToolCard {
  requestId: number;
  callId: string;
  /** 来源 MCP 服务器 id。 */
  server: string;
  /** 原始工具名（非命名空间化）。 */
  tool: string;
  /** 参数摘要（后端已脱敏截断）。 */
  argsSummary: string;
  /** ReadOnly / Write / Dangerous / Unknown。 */
  risk: string;
  /** pending-confirm / running / success / failed / denied / cancelled。 */
  status: string;
  /** 结果摘要（后端已脱敏截断，展开查看）。 */
  resultSummary: string;
}

/** AI 多模态图片附件（粘贴/选择后以 base64 发送给后端）。 */
export interface AiImageAttachment {
  mimeType: string;
  base64: string;
  name?: string;
}

/** 时间线条目：思考过程、文本段或工具卡片。 */
export type AiTimelineItem =
  | { kind: "thinking"; text: string }
  | { kind: "text"; text: string }
  | ({ kind: "tool" } & AiToolCard);

/** 工具卡片状态的中文标签。 */
export const AI_TOOL_STATUS_LABEL: Record<string, string> = {
  "pending-confirm": "等待确认",
  running: "执行中",
  success: "成功",
  failed: "失败",
  denied: "被拒绝",
  cancelled: "已取消",
};

/** 是否需要用户点「允许 / 拒绝」。 */
export function isPendingTool(item: AiTimelineItem): item is { kind: "tool" } & AiToolCard {
  return item.kind === "tool" && item.status === "pending-confirm";
}
