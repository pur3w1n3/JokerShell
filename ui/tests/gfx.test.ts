// Node 26 自带 TypeScript 类型剥离，可直接运行：node --test ui/tests/gfx.test.ts
//
// 校验前端二进制帧解析与 app/src/gfx_hub.rs 的 40 字节包头布局一致：
// 布局漂移会让前端静默丢帧（parse 返回 null），必须有双端测试兜住。
import test from "node:test";
import assert from "node:assert/strict";
import {
  GFX_HEADER_LEN,
  GFX_MAGIC,
  MAX_QUEUED_RECTS,
  overflowDropCount,
  parseGfxFrame,
} from "../src/lib/gfx.ts";

interface PacketOptions {
  magic?: number;
  version?: number;
  kind?: number;
  sid?: number;
  seq?: number;
  left?: number;
  top?: number;
  width?: number;
  height?: number;
  fbWidth?: number;
  fbHeight?: number;
  stride?: number;
  format?: number;
  flags?: number;
  atMsLo?: number;
  payloadLen?: number;
}

/** 按 Rust `encode_frame_packet` 的布局构造测试包。 */
function packet(o: PacketOptions = {}): ArrayBuffer {
  const width = o.width ?? 3;
  const height = o.height ?? 2;
  const pixels = new Uint8Array(width * height * 4).fill(7);
  const payloadLen = o.payloadLen ?? pixels.length;
  const buf = new ArrayBuffer(GFX_HEADER_LEN + payloadLen);
  const v = new DataView(buf);
  const u16 = (off: number, n: number) => v.setUint16(off, n, true);
  const u32 = (off: number, n: number) => v.setUint32(off, n >>> 0, true);
  u32(0, o.magic ?? GFX_MAGIC);
  u16(4, o.version ?? 1);
  u16(6, o.kind ?? 0);
  u32(8, o.sid ?? 42);
  u32(12, o.seq ?? 9);
  u16(16, o.left ?? 1);
  u16(18, o.top ?? 2);
  u16(20, width);
  u16(22, height);
  u16(24, o.fbWidth ?? 16);
  u16(26, o.fbHeight ?? 8);
  u32(28, o.stride ?? width * 4);
  u16(32, o.format ?? 0);
  u16(34, o.flags ?? 0);
  u32(36, o.atMsLo ?? 0);
  new Uint8Array(buf, GFX_HEADER_LEN, Math.min(payloadLen, pixels.length)).set(
    pixels.subarray(0, Math.min(payloadLen, pixels.length)),
  );
  return buf;
}

test("parseGfxFrame reads the 40-byte header and keeps a zero-copy view", () => {
  const buf = packet({ flags: 1, atMsLo: 0x89abcdef });
  const frame = parseGfxFrame(buf);
  assert.ok(frame);
  assert.equal(frame.header.sid, 42);
  assert.equal(frame.header.seq, 9);
  assert.deepEqual(
    [
      frame.header.left,
      frame.header.top,
      frame.header.width,
      frame.header.height,
    ],
    [1, 2, 3, 2],
  );
  assert.equal(frame.header.fbWidth, 16);
  assert.equal(frame.header.fbHeight, 8);
  assert.equal(frame.header.stride, 12);
  assert.equal(frame.header.flags, 1);
  assert.equal(frame.header.atMsLo, 0x89abcdef);
  assert.equal(frame.pixels.length, 3 * 2 * 4);
  // 零拷贝：视图指向原始包，而不是复制。
  assert.equal(frame.pixels.buffer, buf);
  assert.equal(frame.pixels.byteOffset, GFX_HEADER_LEN);
});

test("parseGfxFrame rejects protocol mismatches instead of returning bad pixels", () => {
  assert.equal(parseGfxFrame(new ArrayBuffer(8)), null, "短包");
  assert.equal(parseGfxFrame(packet({ magic: 0x12345678 })), null, "魔数错误");
  assert.equal(parseGfxFrame(packet({ version: 2 })), null, "版本错误");
  assert.equal(parseGfxFrame(packet({ kind: 3 })), null, "未知类型");
  assert.equal(parseGfxFrame(packet({ format: 1 })), null, "未知格式");
  assert.equal(parseGfxFrame(packet({ stride: 8 })), null, "非紧凑行距");
  assert.equal(parseGfxFrame(packet({ payloadLen: 5 })), null, "载荷长度不符");
});

test("overflowDropCount caps the pending queue and keeps the newest half", () => {
  assert.equal(overflowDropCount(0), 0);
  assert.equal(overflowDropCount(MAX_QUEUED_RECTS - 1), 0);
  // 达上限即丢弃最旧的一半，剩余不超过上限。
  for (const len of [MAX_QUEUED_RECTS, MAX_QUEUED_RECTS + 10, MAX_QUEUED_RECTS * 3 + 1]) {
    const drop = overflowDropCount(len);
    assert.ok(drop > 0, `len=${len} 应触发丢弃`);
    assert.ok(len - drop <= MAX_QUEUED_RECTS, `len=${len} 丢弃后应不超上限`);
  }
  // 非法上限不得返回负数或抛错。
  assert.equal(overflowDropCount(5, 0), 0);
});
