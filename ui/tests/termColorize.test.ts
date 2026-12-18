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

  it("colorizes shell prompt, commands, and history lines richly", () => {
    const chunk =
      "root@iZbp1630hkfx5o613h4ex5Z:~# ls -al\n" +
      "curl -kvm 3 https://example.com:5444/login.do\n" +
      "apt update && apt upgrade -y\n" +
      "cd tool/\n";
    const out = colorizePlainTerminalChunk(chunk);
    assert.match(out, /\x1b\[1;92mroot\x1b\[0m\x1b\[90m@\x1b\[0m\x1b\[1;96miZbp1630hkfx5o613h4ex5Z\x1b\[0m/);
    assert.match(out, /\x1b\[1;94m~\x1b\[0m\x1b\[1;91m#\x1b\[0m \x1b\[1;93mls\x1b\[0m \x1b\[95m-al\x1b\[0m/);
    assert.match(out, /\x1b\[1;93mcurl\x1b\[0m \x1b\[95m-kvm\x1b\[0m \x1b\[93m3\x1b\[0m \x1b\[4;96mhttps:\/\/example\.com:5444\/login\.do\x1b\[0m/);
    assert.match(out, /\x1b\[1;91m&&\x1b\[0m \x1b\[1;93mapt\x1b\[0m \x1b\[1;96mupgrade\x1b\[0m \x1b\[95m-y\x1b\[0m/);
    assert.match(out, /\x1b\[1;93mcd\x1b\[0m \x1b\[94mtool\/\x1b\[0m/);
  });

  it("colorizes Unix ls columns, total line, and archive/executable names", () => {
    const chunk =
      "total 29668\n" +
      "drwx------    8 root root     4096 Dec 17 11:05 .\n" +
      "-rwxr-xr-x    1 root root 25898872 Dec 16 15:04 RabbitHole.Client\n" +
      "-rw-r--r--    1 root root  4427502 Oct 29  2025 rabbithole-client-1.1.5-obf.jar\n" +
      "lrwxrwxrwx    1 root root        4 Dec 17 11:05 latest -> /opt/app/current\n";
    const out = colorizePlainTerminalChunk(chunk);
    assert.match(out, /\x1b\[90mtotal\x1b\[0m \x1b\[93m29668\x1b\[0m/);
    assert.match(out, /\x1b\[1;94mdrwx------\x1b\[0m/);
    assert.match(out, /\x1b\[36m8\x1b\[0m \x1b\[93mroot\x1b\[0m \x1b\[92mroot\x1b\[0m/);
    assert.match(out, /\x1b\[95m4096\x1b\[0m \x1b\[90mDec\x1b\[0m \x1b\[90m17\x1b\[0m \x1b\[96m11:05\x1b\[0m/);
    assert.match(out, /\x1b\[1;92mRabbitHole\.Client\x1b\[0m/);
    assert.match(out, /\x1b\[31mrabbithole-client-1\.1\.5-obf\.jar\x1b\[0m/);
    assert.match(out, /\x1b\[1;96mlatest\x1b\[0m\x1b\[95m -> \x1b\[0m\x1b\[36m\/opt\/app\/current\x1b\[0m/);
  });

  it("colorizes logs with paths, kv, uuid, methods, numbers, and quoted strings", () => {
    const chunk =
      '2026-12-15 10:20:30 GET /var/log/app.log status=500 request_id=550e8400-e29b-41d4-a716-446655440000 "retry 3 times"\r\n';
    const out = colorizePlainTerminalChunk(chunk);
    assert.match(out, /\x1b\[90m2026-12-15 10:20:30\x1b\[0m/);
    assert.match(out, /\x1b\[1;95mGET\x1b\[0m \x1b\[94m\/var\/log\/app\.log\x1b\[0m/);
    assert.match(out, /\x1b\[31mstatus=500\x1b\[0m/);
    assert.match(out, /\x1b\[95mrequest_id\x1b\[0m\x1b\[90m=\x1b\[0m/);
    assert.match(out, /\x1b\[95m550e8400-e29b-41d4-a716-446655440000\x1b\[0m/);
    assert.match(out, /\x1b\[92m"retry 3 times"\x1b\[0m/);
  });

  it("keeps colored lines untouched while coloring plain lines in the same chunk", () => {
    const colored = "\x1b[32mdrwxr-xr-x root root src\x1b[0m\r\n";
    const plain = "root@host:~# curl -I https://example.com/a\r\n";
    const out = colorizePlainTerminalChunk(colored + plain);
    assert.ok(out.startsWith(colored), "existing ANSI colored line must stay byte-identical");
    assert.match(out, /\x1b\[1;92mroot\x1b\[0m/);
    assert.match(out, /\x1b\[4;96mhttps:\/\/example\.com\/a\x1b\[0m/);
  });
});
