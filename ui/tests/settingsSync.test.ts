// Node 26 自带 TypeScript 类型剥离，可直接运行：node --test ui/tests/settingsSync.test.ts
import test from "node:test";
import assert from "node:assert/strict";
import {
  settingsEqual,
  shouldAdoptExternalSettings,
} from "../src/lib/settingsSync.ts";

const saved = { accent: "joker", uiScale: 1, ai: { model: "m1" } };
const edited = { accent: "sunset", uiScale: 1, ai: { model: "m1" } };

test("settingsEqual compares structure", () => {
  assert.equal(settingsEqual(saved, { ...saved }), true);
  assert.equal(settingsEqual(saved, edited), false);
});

test("clean dialog follows external updates", () => {
  const next = { ...saved, uiScale: 1.1 };
  assert.equal(shouldAdoptExternalSettings(saved, saved, next), true);
});

test("unsaved edits are never overwritten", () => {
  const next = { ...saved, uiScale: 1.1 };
  assert.equal(shouldAdoptExternalSettings(edited, saved, next), false);
});

test("external value equal to current edit only resyncs baseline", () => {
  assert.equal(shouldAdoptExternalSettings(edited, saved, { ...edited }), true);
});
