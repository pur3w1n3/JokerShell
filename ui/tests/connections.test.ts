import test from "node:test";
import assert from "node:assert/strict";
import {
  DEFAULT_GROUP_SEL,
  flattenVisibleConnections,
  nextFocusConnectionId,
  parseStoredGroupSel,
  resolveCreateGroup,
  resolveGroupSelAfterCreate,
} from "../src/lib/connectionsUi.ts";
import { buildGroupChoices } from "../src/lib/groupPicker.ts";

test("bug9: keyboard focus follows visible protocol section order", () => {
  const filtered = [
    { id: "local", protocol: "LOCAL" },
    { id: "rdp", protocol: "RDP" },
    { id: "ssh", protocol: "SSH" },
  ];
  const sections = [
    { proto: "SSH", items: [{ id: "ssh", protocol: "SSH" }] },
    { proto: "RDP", items: [{ id: "rdp", protocol: "RDP" }] },
    { proto: "LOCAL", items: [{ id: "local", protocol: "LOCAL" }] },
  ];
  const visible = flattenVisibleConnections(filtered, true, sections);
  assert.deepEqual(
    visible.map((p) => p.id),
    ["ssh", "rdp", "local"],
  );
  const ids = visible.map((p) => p.id);
  assert.equal(nextFocusConnectionId(ids, "ssh", 1), "rdp");
  assert.equal(nextFocusConnectionId(ids, "rdp", 1), "local");
  assert.equal(nextFocusConnectionId(ids, "local", -1), "rdp");
  assert.equal(nextFocusConnectionId(ids, "ssh", -1), "ssh");
  // Flat view keeps filtered order.
  const flat = flattenVisibleConnections(filtered, false, sections);
  assert.deepEqual(
    flat.map((p) => p.id),
    ["local", "rdp", "ssh"],
  );
  assert.equal(nextFocusConnectionId([], "x", 1), null);
});

test("previous fix: create connection inherits selected custom group", () => {
  assert.equal(resolveCreateGroup(undefined, "g:生产"), "生产");
  assert.equal(resolveCreateGroup(undefined, "all"), null);
  assert.equal(resolveCreateGroup(undefined, "fav"), null);
  assert.equal(resolveCreateGroup(null, "g:生产"), null);
  assert.equal(resolveCreateGroup("显式", "g:生产"), "显式");
});

test("previous fix: saved connection switches current group selection", () => {
  assert.equal(resolveGroupSelAfterCreate("g:生产", "生产"), null);
  assert.equal(resolveGroupSelAfterCreate("g:生产", "测试"), "g:测试");
  assert.equal(resolveGroupSelAfterCreate("g:生产", null), "all");
  assert.equal(resolveGroupSelAfterCreate("all", "测试"), null);
  assert.equal(resolveGroupSelAfterCreate("fav", "测试"), null);
});

test("bug: selected connection group is restored from storage and bad values fall back", () => {
  assert.equal(parseStoredGroupSel("all"), "all");
  assert.equal(parseStoredGroupSel("fav"), "fav");
  assert.equal(parseStoredGroupSel("recent"), "recent");
  assert.equal(parseStoredGroupSel("g:生产环境"), "g:生产环境");
  assert.equal(parseStoredGroupSel("g:  leading"), DEFAULT_GROUP_SEL);
  assert.equal(parseStoredGroupSel("g:"), DEFAULT_GROUP_SEL);
  assert.equal(parseStoredGroupSel(`g:${"x".repeat(41)}`), DEFAULT_GROUP_SEL);
  assert.equal(parseStoredGroupSel("unknown"), DEFAULT_GROUP_SEL);
  assert.equal(parseStoredGroupSel(null), DEFAULT_GROUP_SEL);
  assert.equal(parseStoredGroupSel(undefined), DEFAULT_GROUP_SEL);
});

test("group picker offers existing groups, current marker and clear option", () => {
  const choices = buildGroupChoices(["Group A", "Group B", "Group A", "  "], "Group B");
  assert.deepEqual(
    choices.map((c) => [c.label, c.value, c.description ?? ""]),
    [
      ["Group A", "Group A", ""],
      ["Group B", "Group B", "当前分组"],
      ["不分组（清除分组）", "", ""],
    ],
  );
  // 当前分组不在缓存列表时仍应作为当前项出现，方便看到并修改。
  const stale = buildGroupChoices(["A"], "Old Group");
  assert.equal(stale[1].label, "Old Group");
  assert.equal(stale[1].description, "当前分组");
  // 没有任何分组时不显示无意义的清空列表项。
  assert.deepEqual(buildGroupChoices([]), []);
  // 新建/编辑连接弹框可复用同一列表，仅自定义空选项文案。
  assert.deepEqual(
    buildGroupChoices(["Group A"], "Group A", "不分组").map((c) => [c.label, c.value]),
    [
      ["Group A", "Group A"],
      ["不分组", ""],
    ],
  );
});
