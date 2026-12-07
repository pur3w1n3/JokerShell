// Node 26 自带 TypeScript 类型剥离：node --test ui/tests/uiDensity.test.ts
import test from "node:test";
import assert from "node:assert/strict";
import { normalizeUiDensity, uiDensityLabel } from "../src/lib/uiDensity.ts";

test("unknown / legacy density falls back to comfortable", () => {
  assert.equal(normalizeUiDensity(undefined), "comfortable");
  assert.equal(normalizeUiDensity(""), "comfortable");
  assert.equal(normalizeUiDensity("cozy"), "comfortable");
  assert.equal(normalizeUiDensity("compact"), "compact");
  assert.equal(normalizeUiDensity("comfortable"), "comfortable");
});

test("labels are stable", () => {
  assert.equal(uiDensityLabel("compact"), "紧凑");
  assert.equal(uiDensityLabel("comfortable"), "舒适");
  assert.equal(uiDensityLabel(null), "舒适");
});
