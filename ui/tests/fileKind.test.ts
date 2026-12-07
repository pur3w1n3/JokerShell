// Node 26 自带 TypeScript 类型剥离，可直接运行：node --test ui/tests/fileKind.test.ts
import test from "node:test";
import assert from "node:assert/strict";
import { classifyFile } from "../src/lib/fileKind.ts";

test("suffix matching requires a dot boundary", () => {
  // 无扩展名的普通名字不得因“以某个后缀结尾”被误判。
  for (const name of ["settings", "notes", "analysis", "logs", "data"]) {
    assert.equal(classifyFile(name, false), "file", `${name} 不应命中后缀规则`);
  }
  // 真正带点号的扩展名仍正常命中。
  assert.equal(classifyFile("notes.ts", false), "code");
  assert.equal(classifyFile("a.tsx", false), "web");
  assert.equal(classifyFile("foo.json", false), "json");
  assert.equal(classifyFile("foo.yaml", false), "data");
});

test("known key file names without extensions", () => {
  assert.equal(classifyFile("id_rsa", false), "key");
  assert.equal(classifyFile("id_ed25519", false), "key");
  assert.equal(classifyFile("id_ecdsa", false), "key");
  assert.equal(classifyFile("id_rsa.pub", false), "key");
  assert.equal(classifyFile("authorized_keys", false), "key");
});

test("compound suffixes win over single suffixes", () => {
  assert.equal(classifyFile("a.tar.gz", false), "archive");
  assert.equal(classifyFile("index.d.ts", false), "code");
  assert.equal(classifyFile("bundle.min.js", false), "web");
  assert.equal(classifyFile("foo.db-wal", false), "db");
  assert.equal(classifyFile("foo.db-shm", false), "db");
  assert.equal(classifyFile("foo.sqlite-wal", false), "db");
  assert.equal(classifyFile("x.k8s.yaml", false), "container");
});

test("convention names and directories", () => {
  assert.equal(classifyFile("Makefile", false), "script");
  assert.equal(classifyFile("Dockerfile.dev", false), "container");
  assert.equal(classifyFile(".env.local", false), "env");
  assert.equal(classifyFile("README", false), "markdown");
  assert.equal(classifyFile("node_modules", true), "modules");
  assert.equal(classifyFile("src", true), "srcdir");
  assert.equal(classifyFile("some-dir", true), "dir");
  assert.equal(classifyFile("Foo.xcodeproj", true), "mobile");
});
