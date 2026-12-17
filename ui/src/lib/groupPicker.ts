/** 分组选择列表：用于「设置分组 / 移动到分组 / 复制到分组」弹框，点选即可。 */
export type GroupChoice = {
  label: string;
  value: string;
  description?: string;
};

export function buildGroupChoices(
  groups: string[],
  current?: string | null,
  emptyLabel = "不分组（清除分组）",
): GroupChoice[] {
  const seen = new Set<string>();
  const choices: GroupChoice[] = [];
  const push = (raw: string) => {
    const name = raw.trim();
    if (!name || seen.has(name)) return;
    seen.add(name);
    choices.push({
      label: name,
      value: name,
      description: name === current ? "当前分组" : undefined,
    });
  };
  for (const g of groups) push(g);
  // 防御：编辑中的连接所在分组不在本地缓存列表时仍可作为当前项展示。
  if (current) push(current);
  if (choices.length > 0 && emptyLabel) {
    choices.push({ label: emptyLabel, value: "" });
  }
  return choices;
}
