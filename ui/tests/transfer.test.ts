// Node 自带 TypeScript 类型剥离：node --test ui/tests/transfer.test.ts
import test from "node:test";
import assert from "node:assert/strict";
import {
  formatBytes,
  formatEta,
  formatSpeed,
  isTerminal,
  mergeTransferEvent,
  mergeTransferRecords,
  summarizeTransfer,
  transferGroup,
  transferKindLabel,
  transferPercent,
  transferStateLabel,
  type TransferTaskView,
} from "../src/lib/transfer.ts";

test("formatBytes uses binary units and keeps bytes integral", () => {
  assert.equal(formatBytes(0), "0 B");
  assert.equal(formatBytes(512), "512 B");
  assert.equal(formatBytes(1024), "1.0 KB");
  assert.equal(formatBytes(1536), "1.5 KB");
  assert.equal(formatBytes(5 * 1024 * 1024), "5.0 MB");
  assert.equal(formatBytes(3 * 1024 ** 3), "3.0 GB");
});

test("formatSpeed and formatEta hide unknown values", () => {
  assert.equal(formatSpeed(0), "");
  assert.equal(formatSpeed(undefined), "");
  assert.equal(formatSpeed(2048), "2.0 KB/s");
  assert.equal(formatEta(null), "");
  assert.equal(formatEta(5), "5s");
  assert.equal(formatEta(65), "1m 05s");
  assert.equal(formatEta(3725), "1h 02m");
});

test("percent clamps and handles unknown totals", () => {
  assert.equal(transferPercent(0, 0), 0);
  assert.equal(transferPercent(50, 200), 25);
  assert.equal(transferPercent(300, 200), 100);
  assert.equal(transferPercent(-5, 200), 0);
});

test("state grouping and labels", () => {
  assert.equal(transferGroup("running"), "active");
  assert.equal(transferGroup("queued"), "active");
  assert.equal(transferGroup("paused"), "paused");
  assert.equal(transferGroup("failed"), "finished");
  assert.equal(transferGroup("completed"), "finished");
  assert.equal(isTerminal("cancelled"), true);
  assert.equal(isTerminal("running"), false);
  assert.equal(transferStateLabel("paused"), "已暂停");
  assert.equal(transferKindLabel("ftp", "upload"), "FTP ↑");
});

test("summarizeTransfer composes state, percent, speed and eta", () => {
  const text = summarizeTransfer({
    state: "running",
    done: 512,
    total: 1024,
    speed: 2048,
    eta: 65,
  });
  assert.equal(text, "传输中 · 50% · 512 B/1.0 KB · 2.0 KB/s · 剩余 1m 05s");
});

test("mergeTransferEvent keeps terminal history and enforces monotonic progress", () => {
  let tasks = new Map<number, TransferTaskView>();
  tasks = mergeTransferEvent(
    tasks,
    { taskId: 1, state: "running", done: 40, total: 100, protocol: "sftp", name: "a.bin" },
    1,
  );
  // 回退事件被忽略。
  tasks = mergeTransferEvent(tasks, { taskId: 1, state: "running", done: 20, total: 100 }, 2);
  assert.equal(tasks.get(1)?.done, 40);
  tasks = mergeTransferEvent(tasks, { taskId: 1, state: "completed", done: 100, total: 100 }, 3);
  assert.equal(tasks.get(1)?.state, "completed");
  assert.equal(tasks.get(1)?.speed, 0);
  // 终态不删除：历史保留在面板里。
  assert.equal(tasks.size, 1);
});

test("mergeTransferEvent accepts a restart reset from queued", () => {
  let tasks = new Map<number, TransferTaskView>();
  tasks = mergeTransferEvent(tasks, { taskId: 2, state: "running", done: 80, total: 100 }, 1);
  tasks = mergeTransferEvent(tasks, { taskId: 2, state: "queued", done: 0, total: 100 }, 2);
  assert.equal(tasks.get(2)?.done, 0, "重试后允许进度归零");
  assert.equal(tasks.get(2)?.error, null);
});

test("mergeTransferEvent ignores legacy events without taskId", () => {
  const tasks = new Map<number, TransferTaskView>();
  assert.equal(mergeTransferEvent(tasks, { text: "uploading" }), tasks);
});

test("mergeTransferRecords never reverts a newer event with a stale snapshot", () => {
  const base: TransferTaskView = {
    id: 9,
    protocol: "sftp",
    direction: "upload",
    name: "c.bin",
    state: "completed",
    done: 100,
    total: 100,
    offset: 0,
    resumable: true,
    speed: 0,
    eta: null,
    updatedAt: 2000,
  };
  const tasks = new Map([[9, base]]);
  const merged = mergeTransferRecords(tasks, [
    { ...base, state: "running", done: 40, updatedAt: 1000 },
  ]);
  assert.equal(merged.get(9)?.state, "completed", "旧快照不能把完成改回运行中");
  // 更新的快照则正常覆盖。
  const newer = mergeTransferRecords(merged, [
    { ...base, state: "failed", error: "x", updatedAt: 3000 },
  ]);
  assert.equal(newer.get(9)?.state, "failed");
});

test("mergeTransferRecords fills paths from list snapshot", () => {
  const tasks = mergeTransferRecords(new Map(), [
    {
      id: 3,
      sessionId: 7,
      protocol: "ftp",
      direction: "download",
      name: "b.bin",
      local: "C:/tmp/b.bin",
      remote: "/pub/b.bin",
      state: "paused",
      done: 10,
      total: 20,
      offset: 10,
      resumable: true,
      error: null,
      speed: 0,
      eta: null,
    },
  ]);
  assert.equal(tasks.get(3)?.local, "C:/tmp/b.bin");
  assert.equal(tasks.get(3)?.sessionId, 7);
});
