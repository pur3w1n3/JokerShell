import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { colorizePlainTerminalChunk } from "../src/lib/termColorize.ts";

describe("colorizePlainTerminalChunk", () => {
  it("colorizes ConPTY dir rows with bare reset codes, trailing CSI, and cursor-forward gaps", () => {
    const conptyChunk =
      "\x1b[?25l\x1b[0m" +
      "\x1b[24;1H2026/07/14  17:05    <DIR>          .\x1b[K" +
      "\x1b[25;1H2026/07/14  17:05\x1b[4C<DIR>\x1b[10Csrc\x1b[K" +
      "\x1b[26;1H2026/07/14  14:15         1,270 plugin.json\x1b[K\x1b[?25h";
    const out = colorizePlainTerminalChunk(conptyChunk);
    assert.match(out, /\x1b\[36m<DIR>\x1b\[0m/);
    assert.match(out, /\x1b\[34msrc\x1b\[0m/);
    assert.match(out, /\x1b\[33mplugin\.json\x1b\[0m/);
    assert.ok(out.includes("\x1b[4C"), "preserves ConPTY cursor-forward sequence");
    assert.ok(out.includes("\x1b[K"), "preserves trailing erase-to-EOL");
  });

  it("colorizes multi-line logs even when ConPTY injects bare \\x1b[0m resets", () => {
    const chunk =
      "\x1b[0m2026-12-15 10:20:30 INFO listening on 127.0.0.1:8080\x1b[K\r\n" +
      "2026-12-15 10:20:31 ERROR connection refused\x1b[0m\r\n";
    const out = colorizePlainTerminalChunk(chunk);
    assert.match(out, /\x1b\[36mINFO\x1b\[0m/);
    assert.match(out, /\x1b\[36m127\.0\.0\.1:8080\x1b\[0m/);
    assert.match(out, /\x1b\[31mERROR\x1b\[0m/);
  });

  it("leaves already ANSI-colored output untouched", () => {
    const colored = "\x1b[32m2026/07/14  17:05    <DIR>          src\x1b[0m\r\n";
    assert.equal(colorizePlainTerminalChunk(colored), colored);
  });

  it("leaves alternate screen TUI output untouched", () => {
    const tui = "\x1b[?1049h2026-12-15 10:20:30 ERROR fake\r\n";
    assert.equal(colorizePlainTerminalChunk(tui), tui);
  });
});
