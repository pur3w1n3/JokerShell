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

export type McpHttpGrantLevel = "read" | "write" | "dangerous";

export interface McpHttpFormState {
  enabled: boolean;
  host: string;
  port: string;
  grantLevel: McpHttpGrantLevel;
  allowLocalFs: boolean;
}

export interface McpHttpSettingsLike {
  enabled?: boolean;
  host?: string;
  port?: number;
  grantLevel?: string;
  allowLocalFs?: boolean;
}

/** 从设置对象投影出 MCP HTTP 表单的 5 个状态字段（外部同步必须全部覆盖）。 */
export function mcpHttpFormFromSettings(
  settings: { mcpHttp?: McpHttpSettingsLike } | null | undefined,
): McpHttpFormState {
  const http = settings?.mcpHttp;
  const grantLevel: McpHttpGrantLevel =
    http?.grantLevel === "write" || http?.grantLevel === "dangerous"
      ? http.grantLevel
      : "read";
  return {
    enabled: http?.enabled ?? false,
    host: http?.host || "127.0.0.1",
    port: String(http?.port ?? 18923),
    grantLevel,
    allowLocalFs: http?.allowLocalFs ?? false,
  };
}

/** 表单 5 字段还原为设置结构（用于保存时与基线比较保持一致）。 */
export function mcpHttpSettingsFromForm(form: McpHttpFormState): {
  enabled: boolean;
  host: string;
  port: number;
  grantLevel: McpHttpGrantLevel;
  allowLocalFs: boolean;
} {
  return {
    enabled: form.enabled,
    host: form.host.trim() || "127.0.0.1",
    port: Math.min(65535, Math.max(1024, Number(form.port) || 18923)),
    grantLevel: form.grantLevel,
    allowLocalFs: form.allowLocalFs,
  };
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
