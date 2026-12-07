// Frame-transport microbenchmark (research only).
//
// Approximates the current RDP/VNC frame path in the WebView:
//   Rust Vec<u8> -> base64 string -> JSON event -> JS JSON parse -> atob -> per-byte loop
// and compares it with a binary path:
//   Rust Vec<u8> -> ArrayBuffer -> Uint8Array view (zero copy) -> texture upload / ImageData
//
// Run:
//   node scripts/research/bench_frame_path.mjs
//
// Node is not a WebView, so absolute numbers differ; the ratio between the
// base64/JSON path and the typed-array path is the useful result.

import { performance } from "node:perf_hooks";

function bench(name, bytesPerIter, iters, fn) {
  for (let i = 0; i < 2; i++) fn();
  const samples = [];
  for (let i = 0; i < iters; i++) {
    const t = performance.now();
    fn();
    samples.push(performance.now() - t);
  }
  samples.sort((a, b) => a - b);
  const median = samples[Math.floor(samples.length / 2)];
  const p95 = samples[Math.min(samples.length - 1, Math.ceil(samples.length * 0.95) - 1)];
  const mbps = bytesPerIter / 1e6 / (median / 1000);
  console.log(
    `${name.padEnd(42)} median=${median.toFixed(2).padStart(7)} ms  p95=${p95
      .toFixed(2)
      .padStart(7)} ms  ${mbps.toFixed(1).padStart(7)} MB/s`
  );
}

const W = 1920;
const H = 1080;
const full = Buffer.alloc(W * H * 4, 0x7f);
const rectW = 400;
const rectH = 300;
const rect = Buffer.alloc(rectW * rectH * 4, 0x7f);

console.log(`full=${(full.length / 1024 / 1024).toFixed(2)} MiB, rect=${(rect.length / 1024).toFixed(0)} KiB\n`);

bench("base64 encode (full 1080p)", full.length, 20, () => {
  Buffer.from(full).toString("base64");
});

const fullB64 = full.toString("base64");
bench("JSON.stringify with base64 (full)", full.length, 20, () => {
  JSON.stringify({ sid: 1, left: 0, top: 0, width: W, height: H, data: fullB64 });
});
const fullJson = JSON.stringify({ sid: 1, left: 0, top: 0, width: W, height: H, data: fullB64 });

bench("JSON.parse (full)", full.length, 20, () => {
  JSON.parse(fullJson);
});

bench("atob + per-byte loop (full)", full.length, 10, () => {
  const bin = atob(fullB64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
});

bench("Uint8Array view (zero copy, full)", full.length, 1000, () => {
  return new Uint8Array(full.buffer, full.byteOffset, full.byteLength);
});

bench("Uint8Array copy (full)", full.length, 50, () => {
  const ab = new ArrayBuffer(full.length);
  new Uint8Array(ab).set(full);
  return ab;
});

console.log("");

bench("base64 encode (400x300 rect)", rect.length, 50, () => {
  Buffer.from(rect).toString("base64");
});
const rectB64 = rect.toString("base64");
bench("JSON.stringify with base64 (rect)", rect.length, 50, () => {
  JSON.stringify({ sid: 1, left: 0, top: 0, width: rectW, height: rectH, data: rectB64 });
});
bench("atob + per-byte loop (rect)", rect.length, 50, () => {
  const bin = atob(rectB64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
});
bench("Uint8Array copy (rect)", rect.length, 200, () => {
  const ab = new ArrayBuffer(rect.length);
  new Uint8Array(ab).set(rect);
  return ab;
});
