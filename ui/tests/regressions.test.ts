import test from "node:test";
import assert from "node:assert/strict";
import {
  beginDirLoad,
  clearedFilePanelTransientState,
  isCurrentDirLoad,
  isFilePanelTargetCurrent,
  planPathJump,
  shouldResetFilePanelContext,
} from "../src/lib/filePanel.ts";
import {
  allLeaves,
  makeLeaf,
  resolveLeafFileContext,
  resolveLeafTabState,
  splitLeaf,
} from "../src/lib/paneTree.ts";
import {
  mcpHttpFormFromSettings,
  mcpHttpSettingsFromForm,
  settingsEqual,
  shouldAdoptExternalSettings,
} from "../src/lib/settingsSync.ts";
import {
  mergeSessionFromSnapshot,
  normalizeDetachedSeed,
  sessionFromSnapshot,
  toDetachedSessionInfo,
} from "../src/lib/detachedSession.ts";
import { isImeComposing } from "../src/lib/ime.ts";
import {
  completeVncPaste,
  handleVncPasteKeyUp,
  startVncPaste,
} from "../src/lib/vncPaste.ts";
import {
  beginFileEditorLoad,
  resolveFileEditorView,
} from "../src/lib/fileEditorState.ts";
import { isCurrentTreeLoad } from "../src/lib/fileTreeLoad.ts";
import {
  aiDraftFor,
  appendAiImages,
  beginAiSend,
  finishAiSendInMap,
  patchAiDraft,
} from "../src/lib/aiDrafts.ts";
import { reconcileSessionsOnResync } from "../src/lib/sessionReconcile.ts";

test("bug1: FilePanel clears transient state and rejects stale-session targets", () => {
  assert.equal(
    shouldResetFilePanelContext({ sid: 1, mode: "sftp" }, { sid: 2, mode: "sftp" }),
    true,
  );
  assert.equal(
    shouldResetFilePanelContext({ sid: 1, mode: "sftp" }, { sid: 1, mode: "ftp" }),
    true,
  );
  assert.equal(
    shouldResetFilePanelContext({ sid: 1, mode: "sftp" }, { sid: 1, mode: "sftp" }),
    false,
  );
  const cleared = clearedFilePanelTransientState();
  assert.equal(cleared.ctx, null);
  assert.equal(cleared.editor, null);
  assert.equal(cleared.deleteTarget, null);
  assert.equal(cleared.renameEntry, null);
  assert.equal(cleared.mkdirOpen, false);
  assert.equal(cleared.newFileOpen, false);
  assert.equal(cleared.propsTarget, null);
  assert.equal(isFilePanelTargetCurrent(1, 1), true);
  assert.equal(isFilePanelTargetCurrent(1, 2), false);
  assert.equal(isFilePanelTargetCurrent(undefined, 2), false);
});

test("bug2: leaf visible/active follows owner tab and file context is per-session", () => {
  assert.deepEqual(resolveLeafTabState(10, 10, "p1", "p1"), {
    tabVisible: true,
    active: true,
  });
  assert.deepEqual(resolveLeafTabState(10, 20, "p1", "p1"), {
    tabVisible: false,
    active: false,
  });
  assert.deepEqual(resolveLeafTabState(10, 10, "p2", "p1"), {
    tabVisible: true,
    active: false,
  });
  const ctx = resolveLeafFileContext(2, {
    activeSid: 1,
    cwd: "/home/a",
    sftpKind: 1,
    fileEntries: [{ name: "a" }],
    cwdBySid: { 1: "/home/a", 2: "/srv/b" },
    sftpKinds: { 1: 1, 2: 2 },
    fileEntriesBySid: { 1: [{ name: "a" }], 2: [{ name: "b" }] },
  });
  assert.deepEqual(ctx, {
    cwd: "/srv/b",
    sftpKind: 2,
    fileEntries: [{ name: "b" }],
  });
  const fallback = resolveLeafFileContext(3, {
    activeSid: 1,
    cwd: "/home/a",
    sftpKind: 1,
    fileEntries: [{ name: "a" }],
  });
  assert.deepEqual(fallback, { cwd: "~", sftpKind: 0, fileEntries: [] });
});

test("bug4: MCP HTTP five form fields sync from external settings", () => {
  const next = {
    mcpHttp: {
      enabled: true,
      host: "0.0.0.0",
      port: 19000,
      grantLevel: "dangerous",
      allowLocalFs: true,
    },
  };
  const form = mcpHttpFormFromSettings(next);
  assert.deepEqual(form, {
    enabled: true,
    host: "0.0.0.0",
    port: "19000",
    grantLevel: "dangerous",
    allowLocalFs: true,
  });
  assert.deepEqual(mcpHttpSettingsFromForm(form), next.mcpHttp);
  assert.deepEqual(mcpHttpFormFromSettings(undefined), {
    enabled: false,
    host: "127.0.0.1",
    port: "18923",
    grantLevel: "read",
    allowLocalFs: false,
  });
  const baseline = { mcpHttp: next.mcpHttp };
  const synced = { mcpHttp: mcpHttpSettingsFromForm(form) };
  assert.equal(settingsEqual(synced, baseline), true);
  assert.equal(
    shouldAdoptExternalSettings(synced, baseline, {
      mcpHttp: { ...next.mcpHttp, port: 19001 },
    }),
    true,
  );
});

test("bug5: tabId and smbWmi survive detach, seed decode and snapshot restore", () => {
  const session = {
    sid: 7,
    profileId: "p",
    proto: "SMB",
    name: "share",
    user: "u",
    addr: "a",
    osKind: "windows11",
    tabId: 42,
    smbWmi: true,
  };
  const info = toDetachedSessionInfo(session);
  assert.equal(info.tabId, 42);
  assert.equal(info.smbWmi, true);
  const seed = normalizeDetachedSeed(JSON.parse(JSON.stringify(info)));
  assert.equal(seed?.tabId, 42);
  assert.equal(seed?.smbWmi, true);
  const oldSeed = normalizeDetachedSeed({
    sid: 8,
    profileId: "p",
    proto: "SSH",
    name: "x",
    user: "u",
    addr: "a",
  });
  assert.equal(oldSeed?.sid, 8);
  assert.equal(oldSeed?.tabId, undefined);
  assert.equal(oldSeed?.smbWmi, undefined);

  const fromSnap = sessionFromSnapshot({
    sid: 9,
    tabId: 55,
    proto: "SMB",
    profileId: "p2",
    name: "s",
    user: "u",
    addr: "a",
    smbWmi: true,
  });
  assert.equal(fromSnap.tabId, 55);
  assert.equal(fromSnap.smbWmi, true);
  const merged = mergeSessionFromSnapshot(
    { sid: 9, profileId: "", proto: "", name: "会话 9", user: "", addr: "" },
    {
      sid: 9,
      tabId: 56,
      proto: "SMB",
      profileId: "p2",
      name: "s",
      user: "u",
      addr: "a",
      smbWmi: true,
    },
  );
  assert.equal(merged.tabId, 56);
  assert.equal(merged.smbWmi, true);
  assert.equal(merged.proto, "SMB");
  const kept = mergeSessionFromSnapshot(
    { ...session, tabId: 1, smbWmi: false },
    { sid: 7, tabId: 2, smbWmi: true },
  );
  assert.equal(kept.tabId, 1);
  assert.equal(kept.smbWmi, false);
});

test("bug6: isImeComposing detects composition variants", () => {
  assert.equal(isImeComposing({ isComposing: true }), true);
  assert.equal(isImeComposing({ nativeEvent: { isComposing: true } }), true);
  assert.equal(isImeComposing({ keyCode: 229 }), true);
  assert.equal(isImeComposing({ nativeEvent: { keyCode: 229 } }), true);
  assert.equal(isImeComposing({ key: "Process" }), true);
  assert.equal(isImeComposing({ key: "Enter", isComposing: false, keyCode: 13 }), false);
  assert.equal(isImeComposing(null), false);
});

test("bug7: VNC paste coordinates Ctrl/V down-up and swallows early keyups", () => {
  const started = startVncPaste(null);
  assert.equal(started.started, true);
  assert.equal(startVncPaste(started.pending).started, false);
  const pending = started.pending;
  assert.equal(handleVncPasteKeyUp(pending, "Shift", "ShiftLeft").swallow, false);

  // Finish before any keyup: only V down, later keyups sent normally.
  let done = completeVncPaste(pending, 0x76, 2);
  assert.deepEqual(done.events, [{ code: 0x76, down: true, modifiers: 2 }]);
  assert.equal(done.releaseCtrl, false);
  assert.equal(done.suppressVKeyUp, false);

  // V released early: swallow keyup, then finish pairs V down/up.
  const vUp = handleVncPasteKeyUp(pending, "v", "KeyV");
  assert.equal(vUp.swallow, true);
  done = completeVncPaste(vUp.pending, 0x76, 2);
  assert.deepEqual(done.events, [
    { code: 0x76, down: true, modifiers: 2 },
    { code: 0x76, down: false, modifiers: 2 },
  ]);
  assert.equal(done.releaseCtrl, false);

  // Ctrl released early: swallow keyup, finish full chord + release Ctrl + suppress late V up.
  const cUp = handleVncPasteKeyUp(pending, "Control", "ControlLeft");
  assert.equal(cUp.swallow, true);
  done = completeVncPaste(cUp.pending, 0x76, 2);
  assert.deepEqual(done.events, [
    { code: 0x76, down: true, modifiers: 2 },
    { code: 0x76, down: false, modifiers: 2 },
  ]);
  assert.equal(done.releaseCtrl, true);
  assert.equal(done.suppressVKeyUp, true);

  const both = handleVncPasteKeyUp(cUp.pending, "v", "KeyV");
  done = completeVncPaste(both.pending, 0x76, 2);
  assert.equal(done.releaseCtrl, true);
  assert.equal(done.suppressVKeyUp, false);
});

test("bug8: file editor clears stale inspect on load start and shows error view", () => {
  const start = beginFileEditorLoad();
  assert.equal(start.inspect, null);
  assert.equal(start.loading, true);
  assert.equal(start.content, "");
  assert.equal(resolveFileEditorView(true, null, ""), "loading");
  assert.equal(resolveFileEditorView(false, null, "boom"), "error");
  assert.equal(resolveFileEditorView(false, { kind: "text" }, ""), "content");
  let inspect: unknown = { kind: "text" };
  inspect = beginFileEditorLoad().inspect;
  assert.equal(resolveFileEditorView(false, inspect, "boom"), "error");
});

test("bug: file panel path jump works from tree view by switching to flat", () => {
  assert.deepEqual(
    planPathJump("  /var/log  ", { view: "flat", isLocal: false, isSmb: false }),
    { target: "/var/log", switchToFlat: false },
  );
  assert.deepEqual(
    planPathJump("/var/log", { view: "tree", isLocal: false, isSmb: false }),
    { target: "/var/log", switchToFlat: true },
  );
  assert.deepEqual(
    planPathJump("", { view: "tree", isLocal: true, isSmb: false }),
    { target: "", switchToFlat: true },
  );
  assert.deepEqual(
    planPathJump("", { view: "flat", isLocal: false, isSmb: true }),
    { target: "", switchToFlat: false },
  );
  assert.equal(
    planPathJump("   ", { view: "flat", isLocal: false, isSmb: false }),
    null,
  );
  assert.equal(
    planPathJump("", { view: "tree", isLocal: false, isSmb: false }),
    null,
  );
});

test("bug10: splitting leaf creates empty pane instead of duplicating session sid", () => {
  const root = makeLeaf(101);
  const split = splitLeaf(root, root.id, "horizontal");
  assert.equal(split.kind, "split");
  if (split.kind === "split") {
    const leaves = allLeaves(split);
    assert.equal(leaves.length, 2);
    assert.equal(leaves[0].sessionId, 101);
    assert.equal(leaves[1].sessionId, null);
    assert.equal(leaves[0].id, root.id);
    assert.notEqual(leaves[0].id, leaves[1].id);
  }
});

test("bug11: stale FileTree load context is rejected after sid/mode/rootPath switch", () => {
  const base = { generation: 1, sid: 1, mode: "ftp", rootPath: "" };
  assert.equal(isCurrentTreeLoad(base, { ...base }), true);
  assert.equal(isCurrentTreeLoad(base, { ...base, generation: 2 }), false);
  assert.equal(isCurrentTreeLoad(base, { ...base, sid: 2 }), false);
  assert.equal(isCurrentTreeLoad(base, { ...base, mode: "local" }), false);
  assert.equal(isCurrentTreeLoad(base, { ...base, rootPath: "/x" }), false);
});

test("bug12: directory responses accepted only for latest seq/sid/mode/path", () => {
  const r1 = beginDirLoad(0, 1, "ftp", "/a");
  const r2 = beginDirLoad(r1.seq, 1, "ftp", "/b");
  assert.equal(isCurrentDirLoad(r1, r2), false);
  assert.equal(isCurrentDirLoad(r2, r2), true);
  assert.equal(isCurrentDirLoad(r2, { ...r2, seq: r2.seq + 1 }), false);
  assert.equal(isCurrentDirLoad(r2, { ...r2, sid: 2 }), false);
  assert.equal(isCurrentDirLoad(r2, { ...r2, mode: "smb" }), false);
  assert.equal(isCurrentDirLoad(r2, { ...r2, path: "/c" }), false);
  assert.equal(isCurrentDirLoad(r2, null), false);
});

test("bug14: AI drafts are isolated per sid and completion clears only origin", () => {
  let map = {};
  map = patchAiDraft(map, 1, (d) => ({ ...d, input: "draft A" }));
  map = patchAiDraft(map, 2, (d) => ({ ...d, input: "draft B" }));
  map = patchAiDraft(
    map,
    1,
    (d) =>
      appendAiImages(d, [
        { mimeType: "image/png", base64: "AAA", name: "a.png" },
      ]).draft,
  );
  assert.equal(aiDraftFor(map, 1).input, "draft A");
  assert.equal(aiDraftFor(map, 2).input, "draft B");
  assert.equal(aiDraftFor(map, 1).images.length, 1);
  assert.equal(aiDraftFor(map, 2).images.length, 0);

  const cap = appendAiImages(
    { input: "", images: [], sending: false },
    Array.from({ length: 5 }, (_, i) => ({
      mimeType: "image/png",
      base64: "x",
      name: `${i}.png`,
    })),
    4,
  );
  assert.equal(cap.added, 4);
  assert.equal(cap.rejected, 1);

  map = patchAiDraft(map, 1, beginAiSend);
  assert.equal(aiDraftFor(map, 1).sending, true);
  assert.equal(aiDraftFor(map, 2).sending, false);
  map = finishAiSendInMap(map, 1, true);
  assert.deepEqual(aiDraftFor(map, 1), { input: "", images: [], sending: false });
  assert.equal(aiDraftFor(map, 2).input, "draft B");

  map = patchAiDraft(map, 1, (d) => ({
    ...d,
    input: "retry",
    images: [{ mimeType: "image/png", base64: "B", name: "b.png" }],
    sending: true,
  }));
  map = finishAiSendInMap(map, 1, false);
  assert.equal(aiDraftFor(map, 1).input, "retry");
  assert.equal(aiDraftFor(map, 1).images.length, 1);
  assert.equal(aiDraftFor(map, 1).sending, false);
});

test("bug15: resync keeps preserved disconnected tabs missing from snapshot", () => {
  const cur = [
    { sid: 1, profileId: "a", proto: "SSH", name: "A", user: "u", addr: "1" },
    { sid: 2, profileId: "b", proto: "RDP", name: "B", user: "u", addr: "2" },
    { sid: 3, profileId: "c", proto: "SSH", name: "C", user: "u", addr: "3" },
    { sid: 4, profileId: "d", proto: "SSH", name: "D", user: "u", addr: "4" },
  ];
  const snapshot = [
    { sid: 1, profileId: "a", proto: "SSH", name: "A", user: "u", addr: "1" },
  ];
  const result = reconcileSessionsOnResync(cur, snapshot, 2, {
    now: 10000,
    hidden: new Set([3]),
    reconnecting: new Set(),
    preservedDisconnected: new Set([2]),
    addedAt: new Map([[4, 9500]]),
  });
  assert.deepEqual(result.sessions.map((s) => s.sid), [1, 2, 4]);
  assert.equal(result.activeSid, 2);

  const result2 = reconcileSessionsOnResync(cur, snapshot, 4, {
    now: 10000,
    hidden: new Set([3]),
    reconnecting: new Set(),
    preservedDisconnected: new Set(),
    addedAt: new Map(),
  });
  assert.deepEqual(result2.sessions.map((s) => s.sid), [1]);
  assert.equal(result2.activeSid, 1);

  const result3 = reconcileSessionsOnResync(cur, snapshot, 2, {
    now: 10000,
    hidden: new Set(),
    reconnecting: new Set([2]),
    preservedDisconnected: new Set(),
    addedAt: new Map(),
  });
  assert.deepEqual(result3.sessions.map((s) => s.sid), [1, 2]);
  assert.equal(result3.activeSid, 2);
});
