// 拆分窗口/快照恢复字段保留：tabId 与 smbWmi 不能在前端投影中丢失。

import type { DetachedSessionInfo, SessionInfo } from "./bridge";

export interface SessionSnapshotItem {
  sid: number;
  tabId?: number;
  active?: boolean;
  proto?: string;
  profileId?: string;
  name?: string;
  user?: string;
  addr?: string;
  osKind?: string;
  smbWmi?: boolean;
}

export function normalizeDetachedSeed(
  obj: Partial<SessionInfo> & { sid?: number },
): SessionInfo | null {
  if (typeof obj?.sid !== "number") return null;
  const info: SessionInfo = {
    sid: obj.sid,
    profileId: obj.profileId ?? "",
    proto: obj.proto ?? "",
    name: obj.name ?? `会话 ${obj.sid}`,
    user: obj.user ?? "",
    addr: obj.addr ?? "",
    osKind: obj.osKind,
  };
  if (typeof obj.tabId === "number") info.tabId = obj.tabId;
  if (typeof obj.smbWmi === "boolean") info.smbWmi = obj.smbWmi;
  return info;
}

export function toDetachedSessionInfo(s: SessionInfo): DetachedSessionInfo {
  const info: DetachedSessionInfo = {
    sid: s.sid,
    profileId: s.profileId,
    proto: s.proto,
    name: s.name,
    user: s.user,
    addr: s.addr,
    osKind: s.osKind,
  };
  if (typeof s.tabId === "number") info.tabId = s.tabId;
  if (typeof s.smbWmi === "boolean") info.smbWmi = s.smbWmi;
  return info;
}

export function sessionFromSnapshot(s: SessionSnapshotItem): SessionInfo {
  const info: SessionInfo = {
    sid: s.sid,
    tabId: s.tabId,
    profileId: s.profileId ?? "",
    // 协议未知时用空串占位：绝不硬编码 LOCAL。
    proto: s.proto ?? "",
    name: s.name ?? `会话 ${s.sid}`,
    user: s.user ?? "",
    addr: s.addr ?? "",
    osKind: s.osKind,
  };
  if (typeof s.smbWmi === "boolean") info.smbWmi = s.smbWmi;
  return info;
}

/** 快照兜底：只补本地缺失字段，不用空值覆盖已确定信息，并保留 tabId/smbWmi。 */
export function mergeSessionFromSnapshot(
  local: SessionInfo,
  snap?: SessionSnapshotItem | null,
): SessionInfo {
  if (!snap) return local;
  const next: SessionInfo = { ...local };
  if (next.tabId == null && typeof snap.tabId === "number") next.tabId = snap.tabId;
  if (next.smbWmi == null && typeof snap.smbWmi === "boolean") {
    next.smbWmi = snap.smbWmi;
  }
  if (!next.proto && snap.proto) {
    next.proto = snap.proto;
    next.addr = snap.addr ?? next.addr;
    next.name = snap.name ?? next.name;
  }
  if (!next.profileId && snap.profileId) next.profileId = snap.profileId;
  if (!next.name && snap.name) next.name = snap.name;
  if (!next.user && snap.user) next.user = snap.user;
  if (!next.addr && snap.addr) next.addr = snap.addr;
  if (!next.osKind && snap.osKind) next.osKind = snap.osKind;
  return next;
}
