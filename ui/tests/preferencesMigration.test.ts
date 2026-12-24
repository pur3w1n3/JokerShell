import test from "node:test";
import assert from "node:assert/strict";
import {
  LEGACY_UI_PREFERENCE_KEYS,
  MIGRATION_FILE_DEFAULT_NAME,
  MIGRATION_FILE_FILTERS,
  collectLegacyUiPreferences,
  exportLegacyPreferences,
  type LegacyPreferencesExportApi,
  type PreferencesSaveOptions,
} from "../src/lib/preferencesMigration.ts";

function mockStorage(values: Record<string, string>) {
  const calls: string[] = [];
  const storage = {
    getItem(key: string): string | null {
      calls.push(key);
      return Object.prototype.hasOwnProperty.call(values, key)
        ? values[key]
        : null;
    },
  };
  return { storage, calls };
}

test("whitelist contains exactly the nine legacy UI preference keys", () => {
  assert.deepEqual(
    [...LEGACY_UI_PREFERENCE_KEYS],
    [
      "jokershell.groups",
      "jokershell.connections.groupSel.v1",
      "jokershell.connections.density.v1",
      "jokershell.paneLayout.v1",
      "jsh.shortcuts.custom.v1",
      "jsh:filePanelWidth",
      "jokershell.settings.size.v1",
      "jsh.closeAction",
      "jokershell.gfxRenderer",
    ],
  );
});

test("collect only reads present whitelisted keys and ignores missing keys", () => {
  const { storage, calls } = mockStorage({
    "jokershell.groups": '["空分组","生产"]',
    "jokershell.connections.groupSel.v1": "g:生产",
    "jsh:filePanelWidth": "320",
    "jsh.closeAction": "tray",
  });
  const entries = collectLegacyUiPreferences(storage);
  assert.deepEqual(entries, {
    "jokershell.groups": '["空分组","生产"]',
    "jokershell.connections.groupSel.v1": "g:生产",
    "jsh:filePanelWidth": "320",
    "jsh.closeAction": "tray",
  });
  // 只调用九次 getItem，顺序即白名单顺序，不触碰其它键。
  assert.deepEqual(calls, [...LEGACY_UI_PREFERENCE_KEYS]);
  assert.equal(
    Object.keys(entries).every((key) =>
      (LEGACY_UI_PREFERENCE_KEYS as readonly string[]).includes(key),
    ),
    true,
  );
  // 缺键一律忽略，不产生 undefined/空值条目。
  assert.equal("jokershell.paneLayout.v1" in entries, false);
  assert.equal("jokershell.settings.size.v1" in entries, false);
});

test("sensitive and non-whitelisted keys are never read or exported", () => {
  const { storage, calls } = mockStorage({
    "jokershell.groups": '["空分组"]',
    "jsh.closeAction": "quit",
    "vault.password": "plain-password",
    "jokershell.apiKey": "sk-secret",
    "jokershell.vault": "vault.blob",
    "terminalOutput": "terminal buffer",
    "browser.session": "cookie",
    "unrelated.key": "ignored",
  });
  const entries = collectLegacyUiPreferences(storage);
  assert.deepEqual(entries, {
    "jokershell.groups": '["空分组"]',
    "jsh.closeAction": "quit",
  });
  for (const sensitive of [
    "vault.password",
    "jokershell.apiKey",
    "jokershell.vault",
    "terminalOutput",
    "browser.session",
    "unrelated.key",
  ]) {
    assert.equal(calls.includes(sensitive), false, `${sensitive} must not be read`);
  }
  assert.equal(calls.length, 9);
  const json = JSON.stringify(entries);
  assert.equal(json.includes("plain-password"), false);
  assert.equal(json.includes("sk-secret"), false);
  assert.equal(json.includes("cookie"), false);
});

test("collect tolerates missing/throwing storage and non-string values", () => {
  assert.deepEqual(collectLegacyUiPreferences(null), {});
  assert.deepEqual(collectLegacyUiPreferences(undefined), {});
  const throwing = {
    getItem(): string | null {
      throw new Error("SecurityError");
    },
  };
  assert.deepEqual(collectLegacyUiPreferences(throwing), {});
  const weird = {
    getItem(key: string): string | null {
      return (key === "jsh.closeAction" ? undefined : null) as unknown as string | null;
    },
  };
  assert.deepEqual(collectLegacyUiPreferences(weird), {});
});

test("export skips in non-Tauri browser preview without calling dialog or invoke", async () => {
  const { storage } = mockStorage({ "jsh.closeAction": "tray" });
  let saveCalled = false;
  let writeCalled = false;
  const api: LegacyPreferencesExportApi = {
    isTauri: false,
    storage,
    async save() {
      saveCalled = true;
      return "C:/tmp/prefs.json";
    },
    async write() {
      writeCalled = true;
      return 123;
    },
  };
  const result = await exportLegacyPreferences(api);
  assert.deepEqual(result, { status: "skipped", reason: "not-tauri" });
  assert.equal(saveCalled, false);
  assert.equal(writeCalled, false);
});

test("cancelled save dialog returns skipped and never calls backend write", async () => {
  const { storage } = mockStorage({
    "jokershell.groups": '["空分组"]',
    "jsh.closeAction": "tray",
  });
  for (const cancelled of [null, undefined, "", "   "]) {
    let writeCalled = false;
    const api: LegacyPreferencesExportApi = {
      isTauri: true,
      storage,
      async save() {
        return cancelled;
      },
      async write() {
        writeCalled = true;
        return 1;
      },
    };
    const result = await exportLegacyPreferences(api);
    assert.deepEqual(result, { status: "skipped", reason: "cancelled" });
    assert.equal(writeCalled, false);
  }
});

test("successful export passes dialog options and writes only whitelisted entries", async () => {
  const { storage } = mockStorage({
    "jokershell.groups": '["空分组","生产"]',
    "jokershell.connections.density.v1": "compact",
    "jsh:filePanelWidth": "320",
    "jokershell.gfxRenderer": "canvas2d",
    "vault.password": "must-not-leak",
  });
  const saveCalls: PreferencesSaveOptions[] = [];
  const writeCalls: { entries: Record<string, string>; path: string }[] = [];
  const api: LegacyPreferencesExportApi = {
    isTauri: true,
    storage,
    async save(options) {
      saveCalls.push(options);
      return "/tmp/jokershell-preferences.json";
    },
    async write(entries, path) {
      writeCalls.push({ entries, path });
      return 2048;
    },
  };
  const result = await exportLegacyPreferences(api);
  assert.deepEqual(result, {
    status: "exported",
    path: "/tmp/jokershell-preferences.json",
    bytes: 2048,
    keyCount: 4,
  });
  assert.deepEqual(saveCalls, [
    {
      defaultPath: MIGRATION_FILE_DEFAULT_NAME,
      filters: MIGRATION_FILE_FILTERS,
    },
  ]);
  assert.equal(MIGRATION_FILE_DEFAULT_NAME, "jokershell-preferences.json");
  assert.deepEqual(MIGRATION_FILE_FILTERS, [
    { name: "JokerShell 偏好", extensions: ["json"] },
  ]);
  assert.equal(writeCalls.length, 1);
  assert.equal(writeCalls[0].path, "/tmp/jokershell-preferences.json");
  assert.deepEqual(writeCalls[0].entries, {
    "jokershell.groups": '["空分组","生产"]',
    "jokershell.connections.density.v1": "compact",
    "jsh:filePanelWidth": "320",
    "jokershell.gfxRenderer": "canvas2d",
  });
  assert.equal(JSON.stringify(writeCalls[0].entries).includes("must-not-leak"), false);
});

test("backend write failure is returned as error result (Error and string rejections)", async () => {
  const { storage } = mockStorage({ "jsh.closeAction": "tray" });
  const errorApi: LegacyPreferencesExportApi = {
    isTauri: true,
    storage,
    async save() {
      return "C:/Users/test/jokershell-preferences.json";
    },
    async write() {
      throw new Error("磁盘空间不足");
    },
  };
  assert.deepEqual(await exportLegacyPreferences(errorApi), {
    status: "error",
    message: "磁盘空间不足",
  });

  const stringApi: LegacyPreferencesExportApi = {
    isTauri: true,
    storage,
    async save() {
      return "C:/Users/test/jokershell-preferences.json";
    },
    async write() {
      // Tauri invoke 可能以字符串 reject。
      throw "导出路径无效（不能为空或包含 NUL 字符）";
    },
  };
  assert.deepEqual(await exportLegacyPreferences(stringApi), {
    status: "error",
    message: "导出路径无效（不能为空或包含 NUL 字符）",
  });
});

test("save dialog failure is returned as error result without throwing", async () => {
  const { storage } = mockStorage({ "jsh.closeAction": "tray" });
  let writeCalled = false;
  const api: LegacyPreferencesExportApi = {
    isTauri: true,
    storage,
    async save() {
      throw new Error("dialog unavailable");
    },
    async write() {
      writeCalled = true;
      return 0;
    },
  };
  assert.deepEqual(await exportLegacyPreferences(api), {
    status: "error",
    message: "dialog unavailable",
  });
  assert.equal(writeCalled, false);
});

test("missing keys still export an empty whitelist map (defaults on native side)", async () => {
  const { storage } = mockStorage({});
  let written: Record<string, string> | null = null;
  const api: LegacyPreferencesExportApi = {
    isTauri: true,
    storage,
    async save() {
      return "prefs.json";
    },
    async write(entries) {
      written = entries;
      return 44;
    },
  };
  const result = await exportLegacyPreferences(api);
  assert.deepEqual(result, {
    status: "exported",
    path: "prefs.json",
    bytes: 44,
    keyCount: 0,
  });
  assert.deepEqual(written, {});
});
