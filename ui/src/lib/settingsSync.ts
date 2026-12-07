// 设置弹框的同步判定（纯逻辑，Node 原生测试覆盖：ui/tests/settingsSync.test.ts）。

/** 递归按键名排序，消除对象字段顺序差异（不同代码路径构造的快照顺序不同）。 */
function canonical(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(canonical);
  if (value && typeof value === "object") {
    const entries = Object.entries(value as Record<string, unknown>)
      .filter(([, v]) => v !== undefined)
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([k, v]) => [k, canonical(v)]);
    return Object.fromEntries(entries);
  }
  return value;
}

/** 深比较两个设置快照（键顺序无关，忽略 undefined 字段）。 */
export function settingsEqual(a: unknown, b: unknown): boolean {
  return JSON.stringify(canonical(a)) === JSON.stringify(canonical(b));
}

/**
 * 外部设置更新（`settings:changed` / 另一窗口保存）到达时是否应当采用。
 *
 * - 当前编辑值与基线（最近一次已保存值）一致：没有未保存编辑，跟随外部更新；
 * - 有未保存编辑：绝不覆盖用户输入；
 * - 例外：外部值与当前编辑值完全相同（等于没有变化），可以同步基线。
 */
export function shouldAdoptExternalSettings(
  current: unknown,
  baseline: unknown,
  next: unknown,
): boolean {
  if (settingsEqual(current, baseline)) return true;
  return settingsEqual(current, next);
}
