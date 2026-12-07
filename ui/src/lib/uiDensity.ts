// 全局界面密度：在根节点写 data-density，index.css 的 --dens-* 令牌随之切换。
// 与连接列表自己的「舒适/紧凑」局部密度相互独立：局部紧凑始终更紧凑。

export type UiDensity = "comfortable" | "compact";

/** 未知 / 旧配置一律回落到默认舒适密度。 */
export function normalizeUiDensity(value: unknown): UiDensity {
  return value === "compact" ? "compact" : "comfortable";
}

/** 即时应用（设置页预览也是调用它；取消时用已保存值再应用一次还原）。 */
export function applyUiDensity(value: unknown): void {
  document.documentElement.dataset.density = normalizeUiDensity(value);
}

export function uiDensityLabel(value: unknown): string {
  return normalizeUiDensity(value) === "compact" ? "紧凑" : "舒适";
}
