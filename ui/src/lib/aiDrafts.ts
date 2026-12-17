// AI 助手草稿/图片/发送状态按会话 sid 隔离的纯 reducer helper。

export interface AiImageAttachment {
  mimeType: string;
  base64: string;
  name: string;
}

export interface AiDraftState {
  input: string;
  images: AiImageAttachment[];
  sending: boolean;
}

export type AiDraftMap = Record<number, AiDraftState>;

export function emptyAiDraft(): AiDraftState {
  return { input: "", images: [], sending: false };
}

export function aiDraftFor(
  map: AiDraftMap | null | undefined,
  sid: number,
): AiDraftState {
  return map?.[sid] ?? emptyAiDraft();
}

export function patchAiDraft(
  map: AiDraftMap,
  sid: number,
  updater: (draft: AiDraftState) => AiDraftState,
): AiDraftMap {
  const prev = map[sid] ?? emptyAiDraft();
  const next = updater(prev);
  if (next === prev) return map;
  return { ...map, [sid]: next };
}

export function updateAiDraftFields(
  map: AiDraftMap,
  sid: number,
  patch: Partial<AiDraftState>,
): AiDraftMap {
  return patchAiDraft(map, sid, (draft) => ({ ...draft, ...patch }));
}

export function appendAiImages(
  draft: AiDraftState,
  incoming: AiImageAttachment[],
  maxImages = 4,
): { draft: AiDraftState; added: number; rejected: number } {
  let images = draft.images;
  let added = 0;
  let rejected = 0;
  for (const img of incoming) {
    if (images.length >= maxImages) {
      rejected += 1;
      continue;
    }
    if (images === draft.images) images = [...draft.images];
    images.push(img);
    added += 1;
  }
  if (added === 0) return { draft, added, rejected };
  return { draft: { ...draft, images }, added, rejected };
}

export function beginAiSend(draft: AiDraftState): AiDraftState {
  return { ...draft, sending: true };
}

/** 成功才清空该会话草稿/图片；失败保留草稿，两种结果都只结束该会话的 sending。 */
export function finishAiSend(draft: AiDraftState, ok: boolean): AiDraftState {
  if (ok) return { ...draft, sending: false, input: "", images: [] };
  return { ...draft, sending: false };
}

export function finishAiSendInMap(
  map: AiDraftMap,
  sid: number,
  ok: boolean,
): AiDraftMap {
  const prev = map[sid];
  if (!prev) return map;
  return { ...map, [sid]: finishAiSend(prev, ok) };
}
