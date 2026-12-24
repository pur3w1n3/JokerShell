import test from "node:test";
import assert from "node:assert/strict";
import { TerminalOutput } from "../src/lib/terminalOutput.ts";

test("连接中和 ready 期间的首包按 sid 分发，重复 prepare 不丢失分片", () => {
  const output = new TerminalOutput();
  const received: string[] = [];
  output.prepare(1);
  output.publish(1, "first");
  output.publish(2, "other");
  output.prepare(1);
  output.publish(1, "second");
  const stop = output.subscribe(1, (data) => received.push(data));
  output.publish(1, "live");
  stop();
  output.publish(1, "after");
  assert.deepEqual(received, ["first", "second", "live"]);
});

test("分屏都收到实时输出，关闭一个窗格不影响另一个", () => {
  const output = new TerminalOutput();
  const received: string[] = [];
  const stop = output.subscribe(1, (data) => received.push(`a-${data}`));
  output.subscribe(1, (data) => received.push(`b-${data}`));
  output.publish(1, "1");
  stop();
  output.publish(1, "2");
  assert.deepEqual(received, ["a-1", "b-1", "b-2"]);
});

test("通道关闭或超出首屏上限时丢弃暂存数据", () => {
  const output = new TerminalOutput();
  output.prepare(1);
  output.publish(1, "old");
  output.discard(1);
  output.prepare(2);
  output.publish(2, "x".repeat(256 * 1024 + 1));
  output.subscribe(1, () => assert.fail("closed"));
  output.subscribe(2, () => assert.fail("overflow"));
});
