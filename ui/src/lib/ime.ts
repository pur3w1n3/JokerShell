// 输入法组合态判断：Enter 等确认键在中文 IME 组合期间不能触发提交。

export type ImeComposingEventLike = {
  key?: string;
  isComposing?: boolean;
  keyCode?: number;
  nativeEvent?: { isComposing?: boolean; keyCode?: number };
};

/**
 * 统一判断键盘事件是否处于输入法组合态：
 * - 标准 KeyboardEvent.isComposing（React 事件上可能直接有或挂在 nativeEvent 上）
 * - 旧 WebView / Chromium 在组合期间给出 keyCode === 229
 * - 部分平台组合事件 key 为 "Process"
 */
export function isImeComposing(
  e: ImeComposingEventLike | null | undefined,
): boolean {
  if (!e) return false;
  if (e.isComposing || e.nativeEvent?.isComposing) return true;
  const keyCode = e.keyCode ?? e.nativeEvent?.keyCode;
  return keyCode === 229 || e.key === "Process";
}
