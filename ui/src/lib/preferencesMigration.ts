// 旧版 WebView 界面偏好 → 原生桌面迁移文件导出（只读九项白名单 localStorage 键）。
// 纯逻辑不直接依赖 Tauri 运行时，便于 Node 单元测试注入 mock。

/** 旧版 WebView localStorage 白名单键（与 crates/jsh-prefs 的 LEGACY_KEYS 一致）。 */
export const LEGACY_UI_PREFERENCE_KEYS = [
  "jokershell.groups",
  "jokershell.connections.groupSel.v1",
  "jokershell.connections.density.v1",
  "jokershell.paneLayout.v1",
  "jsh.shortcuts.custom.v1",
  "jsh:filePanelWidth",
  "jokershell.settings.size.v1",
  "jsh.closeAction",
  "jokershell.gfxRenderer",
] as const;

export type LegacyUiPreferenceKey = (typeof LEGACY_UI_PREFERENCE_KEYS)[number];

export const MIGRATION_FILE_DEFAULT_NAME = "jokershell-preferences.json";
export const MIGRATION_FILE_FILTERS: { name: string; extensions: string[] }[] = [
  { name: "JokerShell 偏好", extensions: ["json"] },
];

/**
 * 只读取九项白名单键中「存在且为字符串」的值；绝不触碰其它键（凭证、会话等）。
 * localStorage 不可用或单项读取抛错时安全跳过，不向外抛异常。
 */
export function collectLegacyUiPreferences(
  storage: Pick<Storage, "getItem"> | null | undefined = typeof window ===
    "undefined"
    ? undefined
    : typeof localStorage !== "undefined"
      ? localStorage
      : undefined,
): Record<string, string> {
  const out: Record<string, string> = {};
  if (!storage) return out;
  for (const key of LEGACY_UI_PREFERENCE_KEYS) {
    try {
      const value = storage.getItem(key);
      if (typeof value === "string") out[key] = value;
    } catch {
      // 隐私模式 / 存储不可用：忽略该项，不读取其它键。
    }
  }
  return out;
}

export interface PreferencesSaveOptions {
  defaultPath: string;
  filters: { name: string; extensions: string[] }[];
}

export interface LegacyPreferencesExportApi {
  /** 是否运行在 Tauri 桌面壳（浏览器预览返回 skipped/not-tauri，不抛异常）。 */
  isTauri: boolean;
  /** 默认使用全局 localStorage；测试可注入只读 mock。 */
  storage?: Pick<Storage, "getItem">;
  /** 选择保存路径；返回 null/空串/undefined 表示用户取消。 */
  save: (options: PreferencesSaveOptions) => Promise<string | null | undefined>;
  /** 调用后端写出迁移文件，返回写入字节数。 */
  write: (entries: Record<string, string>, path: string) => Promise<number>;
}

export type PreferencesExportSkipReason = "cancelled" | "not-tauri";

export type PreferencesExportResult =
  | { status: "exported"; path: string; bytes: number; keyCount: number }
  | { status: "skipped"; reason: PreferencesExportSkipReason }
  | { status: "error"; message: string };

function errorMessage(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === "string") return error;
  try {
    return JSON.stringify(error);
  } catch {
    return String(error);
  }
}

/**
 * 组合导出流程：读取九键 → 弹出保存对话框 → 调用后端写出。
 * 取消返回 skipped/cancelled；非 Tauri 返回 skipped/not-tauri；任何失败返回 error 且不抛异常。
 */
export async function exportLegacyPreferences(
  api: LegacyPreferencesExportApi,
): Promise<PreferencesExportResult> {
  if (!api.isTauri) return { status: "skipped", reason: "not-tauri" };

  const entries = collectLegacyUiPreferences(api.storage);
  let path: string | null | undefined;
  try {
    path = await api.save({
      defaultPath: MIGRATION_FILE_DEFAULT_NAME,
      filters: MIGRATION_FILE_FILTERS,
    });
  } catch (error) {
    return { status: "error", message: errorMessage(error) };
  }
  if (typeof path !== "string" || !path.trim()) {
    return { status: "skipped", reason: "cancelled" };
  }
  try {
    const bytes = await api.write(entries, path);
    return {
      status: "exported",
      path,
      bytes,
      keyCount: Object.keys(entries).length,
    };
  } catch (error) {
    return { status: "error", message: errorMessage(error) };
  }
}

/** Tauri 桌面环境的默认依赖组合（动态导入，避免测试/预览环境加载 Tauri 模块）。 */
export async function createTauriPreferencesApi(): Promise<LegacyPreferencesExportApi> {
  const [{ save }, bridge] = await Promise.all([
    import("@tauri-apps/plugin-dialog"),
    import("./bridge"),
  ]);
  return {
    isTauri: bridge.isTauri,
    storage: typeof localStorage !== "undefined" ? localStorage : undefined,
    save: (options) => save({ defaultPath: options.defaultPath, filters: options.filters }),
    write: (entries, path) => bridge.api.exportLegacyUiPreferences(entries, path),
  };
}

/** 组件入口：使用真实 Tauri 对话框与 bridge，任何异常均折叠为 error 结果。 */
export async function exportLegacyPreferencesWithTauri(): Promise<PreferencesExportResult> {
  try {
    const api = await createTauriPreferencesApi();
    return await exportLegacyPreferences(api);
  } catch (error) {
    return { status: "error", message: errorMessage(error) };
  }
}
