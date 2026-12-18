// 连接管理页纯逻辑：新建分组后自动带入当前分组、保存后分组切换、可见顺序导航。

/** 连接页当前分组选择的本地持久化 key（返回主页面/重启后恢复上次所选分组）。 */
export const CONNECTION_GROUP_SEL_KEY = "jokershell.connections.groupSel.v1";

export const DEFAULT_GROUP_SEL = "all";

/**
 * 解析本地保存的分组选择；非法值一律回落到默认「全部连接」。
 * - 内置视图：all / fav / recent
 * - 自定义分组：g:<name>，name 为 1-40 字符且不含首尾空白（与后端分组校验一致）
 */
export function parseStoredGroupSel(raw: string | null | undefined): string {
  if (raw === "all" || raw === "fav" || raw === "recent") return raw;
  if (typeof raw === "string" && raw.startsWith("g:")) {
    const name = raw.slice(2);
    if (name.length > 0 && name.length <= 40 && name === name.trim()) {
      return raw;
    }
  }
  return DEFAULT_GROUP_SEL;
}

export function resolveCreateGroup(
  explicitGroup: string | null | undefined,
  groupSel: string,
): string | null {
  if (explicitGroup !== undefined) return explicitGroup;
  return groupSel.startsWith("g:") ? groupSel.slice(2) : null;
}

/**
 * 新建连接保存后，若当前处于某个自定义分组视图且新连接分组不同，
 * 返回应切换到的 groupSel；返回 null 表示保持当前选择不变。
 */
export function resolveGroupSelAfterCreate(
  currentGroupSel: string,
  savedGroup: string | null,
): string | null {
  const targetGroup = savedGroup ?? null;
  if (
    currentGroupSel.startsWith("g:") &&
    currentGroupSel.slice(2) !== targetGroup
  ) {
    return targetGroup ? `g:${targetGroup}` : "all";
  }
  return null;
}

/** 当前实际渲染顺序：分组视图按 sections 顺序展开，否则按 filtered 顺序。 */
export function flattenVisibleConnections<T>(
  filtered: T[],
  grouped: boolean,
  sections: { items: T[] }[],
): T[] {
  return grouped ? sections.flatMap((s) => s.items) : filtered;
}

/** 按当前可见 id 顺序计算键盘导航的下一个聚焦项。 */
export function nextFocusConnectionId(
  ids: string[],
  fromId: string,
  delta: number,
): string | null {
  if (ids.length === 0) return null;
  const idx = ids.indexOf(fromId);
  const next = ids[
    Math.max(0, Math.min(ids.length - 1, (idx < 0 ? 0 : idx) + delta))
  ];
  return next ?? null;
}
