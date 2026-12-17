// 连接管理页纯逻辑：新建分组后自动带入当前分组、保存后分组切换、可见顺序导航。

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
