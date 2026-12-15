import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  beautifyCss,
  beautifyJs,
  beautifySql,
  beautifyXmlHtml,
  detectFileLang,
  formatJson,
  parseDelimitedTable,
} from "../src/lib/fileFormat.ts";

describe("fileFormat utilities", () => {
  it("detects languages by extension and JSON content fallback", () => {
    assert.equal(detectFileLang("config.json"), "json");
    assert.equal(detectFileLang("bundle.min.js"), "js");
    assert.equal(detectFileLang("logo.svg"), "svg");
    assert.equal(detectFileLang("data.unknown", '{"a":1}'), "json");
  });

  it("formats and minifies JSON", () => {
    const pretty = formatJson('{"a":1,"b":[2,3]}', true);
    assert.ok(pretty.includes('\n  "a": 1,'));
    const mini = formatJson(pretty, false);
    assert.equal(mini, '{"a":1,"b":[2,3]}');
  });

  it("beautifies minified JavaScript while preserving strings and for-loops", () => {
    const ugly = 'function f(x){for(let i=0;i<x;i++){console.log("a;b{c}");}return x+1;}';
    const pretty = beautifyJs(ugly);
    assert.ok(pretty.includes('console.log("a;b{c}");'));
    assert.ok(pretty.includes("for(let i=0;i<x;i++)"));
    assert.ok(pretty.split("\n").length >= 5);
  });

  it("beautifies CSS, XML/HTML, and SQL", () => {
    const css = beautifyCss("body{color:#fff;margin:0}h1{font-size:16px}");
    assert.ok(css.includes("body {\n  color: #fff;\n  margin: 0\n}"));

    const html = beautifyXmlHtml("<div><img src=\"a.png\"><p>hi</p></div>");
    assert.ok(html.includes("  <img src=\"a.png\">\n  <p>\n    hi\n  </p>"));

    const sql = beautifySql("select id,name from users where active=1 order by id limit 10;");
    assert.ok(sql.includes("SELECT id,name\nFROM users\nWHERE active=1"));
  });

  it("parses CSV with quoted commas and escaped quotes", () => {
    const rows = parseDelimitedTable('name,note\n"Alice","hello, ""world"""\nBob,ok\n');
    assert.deepEqual(rows, [
      ["name", "note"],
      ["Alice", 'hello, "world"'],
      ["Bob", "ok"],
    ]);
  });
});
