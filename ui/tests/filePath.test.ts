// Node 26 自带 TypeScript 类型剥离，可直接运行：node --test ui/tests/filePath.test.ts
import test from "node:test";
import assert from "node:assert/strict";
import {
  joinEntryPath,
  parentEntryPath,
  replaceEntryName,
  resolveTreeTarget,
  validateEntryName,
} from "../src/lib/filePath.ts";

test("joinEntryPath keeps POSIX root and Windows drive semantics", () => {
  assert.equal(joinEntryPath("/", "a.txt"), "/a.txt");
  assert.equal(joinEntryPath("/home/u", "a.txt"), "/home/u/a.txt");
  assert.equal(joinEntryPath("/home/u/", "a.txt"), "/home/u/a.txt");
  assert.equal(joinEntryPath("C:\\Users\\u", "a.txt", "\\"), "C:\\Users\\u\\a.txt");
  assert.equal(joinEntryPath("", "a.txt", "\\"), "a.txt");
});

test("parentEntryPath handles both separators and roots", () => {
  assert.equal(parentEntryPath("/home/u/a.txt"), "/home/u");
  assert.equal(parentEntryPath("/a.txt"), "/");
  assert.equal(parentEntryPath("C:\\Users\\u\\a.txt"), "C:\\Users\\u");
  // 盘符根必须带分隔符：C: 是每盘当前目录，不是根。
  assert.equal(parentEntryPath("C:\\a.txt"), "C:\\");
  assert.equal(parentEntryPath("D:/a.txt"), "D:\\");
  assert.equal(parentEntryPath("a.txt"), "");
});

test("replaceEntryName only replaces the last segment", () => {
  assert.equal(replaceEntryName("/home/u/a.txt", "b.txt"), "/home/u/b.txt");
  assert.equal(replaceEntryName("C:\\Users\\u\\a.txt", "b.txt"), "C:\\Users\\u\\b.txt");
  assert.equal(replaceEntryName("a.txt", "b.txt"), "b.txt");
});

test("resolveTreeTarget uses the directory itself and a file's parent", () => {
  assert.equal(
    resolveTreeTarget({ isDir: true, fullPath: "/srv/app", parentPath: "/srv" }),
    "/srv/app",
  );
  // FTP 虚拟根 fullPath 为空：操作目标退回真实 cwd。
  assert.equal(
    resolveTreeTarget({ isDir: true, fullPath: "", parentPath: "/home/user" }),
    "/home/user",
  );
  assert.equal(
    resolveTreeTarget({ isDir: false, fullPath: "/srv/app/a.ts", parentPath: "/srv/app" }),
    "/srv/app",
  );
});

test("validateEntryName rejects traversal and separators", () => {
  assert.equal(validateEntryName("a.txt"), null);
  assert.notEqual(validateEntryName(""), null);
  assert.notEqual(validateEntryName(".."), null);
  assert.notEqual(validateEntryName("a/b"), null);
  assert.notEqual(validateEntryName("a\\b"), null);
});
