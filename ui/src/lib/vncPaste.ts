// VNC Ctrl+V 异步粘贴期间的按键配对状态机（纯逻辑，便于测试）。

export type VncPastePending = {
  vReleased: boolean;
  ctrlReleased: boolean;
};

export type VncKeyEvent = {
  code: number;
  down: boolean;
  modifiers: number;
};

export type VncPasteCompletion = {
  events: VncKeyEvent[];
  /** 是否由本次完成流程补发 Ctrl KeyUp（Ctrl 已在等待期间被松开并吞掉）。 */
  releaseCtrl: boolean;
  /** 是否吞掉后续迟到的 V KeyUp（V 尚未松开但已提前补发完整配对）。 */
  suppressVKeyUp: boolean;
};

export function startVncPaste(current: VncPastePending | null): {
  pending: VncPastePending;
  started: boolean;
} {
  if (current) return { pending: current, started: false };
  return { pending: { vReleased: false, ctrlReleased: false }, started: true };
}

/**
 * 等待粘贴期间收到 KeyUp：
 * - V 尚未发送 KeyDown，对应 KeyUp 必须吞掉并记录；
 * - Ctrl 已发送 KeyDown，其 KeyUp 也吞掉，由完成流程补发配对（或继续保留按下态）。
 */
export function handleVncPasteKeyUp(
  pending: VncPastePending,
  key: string,
  code: string,
): { pending: VncPastePending; swallow: boolean } {
  if (key === "v" || key === "V") {
    return { pending: { ...pending, vReleased: true }, swallow: true };
  }
  if (code === "ControlLeft" || code === "ControlRight") {
    return { pending: { ...pending, ctrlReleased: true }, swallow: true };
  }
  return { pending, swallow: false };
}

/**
 * 异步剪贴板读取完成（或失败）后，生成完整配对的 V 键事件。
 * 调用前 Ctrl KeyDown 已由 syncModifiers 发送。
 */
export function completeVncPaste(
  pending: VncPastePending,
  vCode: number,
  mask: number,
): VncPasteCompletion {
  if (pending.ctrlReleased) {
    // Ctrl 已松开：必须补发完整 Ctrl+V（V down/up），并释放仍按下的 Ctrl。
    return {
      events: [
        { code: vCode, down: true, modifiers: mask },
        { code: vCode, down: false, modifiers: mask },
      ],
      releaseCtrl: true,
      suppressVKeyUp: !pending.vReleased,
    };
  }
  if (pending.vReleased) {
    // Ctrl 仍按住、V 已松开：成对补发 V down/up，等待真实 Ctrl KeyUp。
    return {
      events: [
        { code: vCode, down: true, modifiers: mask },
        { code: vCode, down: false, modifiers: mask },
      ],
      releaseCtrl: false,
      suppressVKeyUp: false,
    };
  }
  // 两键都仍按住：只补发 V KeyDown，后续真实 KeyUp 正常发送。
  return {
    events: [{ code: vCode, down: true, modifiers: mask }],
    releaseCtrl: false,
    suppressVKeyUp: false,
  };
}
