import test from "node:test";
import assert from "node:assert/strict";
import {
  findShortcutConflict,
  loadCustomShortcuts,
  resolveCtrlFRoute,
  sanitizeCustomShortcuts,
  saveCustomShortcuts,
  shortcutConflictMessage,
} from "../src/lib/shortcuts.ts";

function fakeTarget(matches: (selector: string) => boolean): EventTarget {
  return {
    closest: (selector: string) => (matches(selector) ? {} : null),
  } as unknown as EventTarget;
}

test("bug3: Ctrl+F passes through FileEditor and routes other targets", () => {
  // 真实 DOM 中 FileEditor 挂在 FilePanel 内部：编辑器判断必须优先于文件面板。
  const editor = fakeTarget(
    (s) => s.includes("data-file-editor") || s.includes("data-file-panel"),
  );
  assert.equal(
    resolveCtrlFRoute(editor, {
      view: "workspace",
      activeSid: 1,
      activeSession: { proto: "SSH" },
    }),
    "passthrough",
  );
  const modal = fakeTarget(
    (s) => s.includes("role='dialog'") || s.includes("data-modal"),
  );
  assert.equal(
    resolveCtrlFRoute(modal, {
      view: "workspace",
      activeSid: 1,
      activeSession: { proto: "SSH" },
    }),
    "suppress",
  );
  const filePanel = fakeTarget((s) => s.includes("data-file-panel"));
  assert.equal(
    resolveCtrlFRoute(filePanel, {
      view: "workspace",
      activeSid: 1,
      activeSession: { proto: "SSH" },
    }),
    "file-search",
  );
  const terminal = fakeTarget((s) => s.includes(".xterm"));
  assert.equal(
    resolveCtrlFRoute(terminal, {
      view: "workspace",
      activeSid: 1,
      activeSession: { proto: "SSH" },
    }),
    "passthrough",
  );
  const plain = fakeTarget(() => false);
  assert.equal(
    resolveCtrlFRoute(plain, {
      view: "workspace",
      activeSid: 1,
      activeSession: { proto: "SSH" },
    }),
    "term-search",
  );
  assert.equal(
    resolveCtrlFRoute(plain, {
      view: "workspace",
      activeSid: 1,
      activeSession: { proto: "FTP" },
    }),
    "file-search",
  );
  assert.equal(
    resolveCtrlFRoute(plain, {
      view: "workspace",
      activeSid: 1,
      activeSession: { proto: "SMB", smbWmi: false },
    }),
    "file-search",
  );
  assert.equal(
    resolveCtrlFRoute(plain, {
      view: "workspace",
      activeSid: 1,
      activeSession: { proto: "SMB", smbWmi: true },
    }),
    "term-search",
  );
  assert.equal(
    resolveCtrlFRoute(plain, {
      view: "workspace",
      activeSid: 1,
      overlayOpen: true,
    }),
    "suppress",
  );
  assert.equal(resolveCtrlFRoute(plain, { view: "connections" }), "suppress");
});

test("bug13: custom shortcuts detect builtin/fixed/custom conflicts", () => {
  const builtin = findShortcutConflict("new-terminal", "Ctrl+W", {});
  assert.deepEqual(builtin, {
    source: "builtin",
    actionId: "close-tab",
    label: "关闭当前标签",
    combo: "Ctrl+W",
  });
  assert.equal(findShortcutConflict("new-terminal", "Ctrl+Shift+Q", {})?.actionId, "quit-app");
  assert.equal(findShortcutConflict("new-terminal", "Ctrl+F", {})?.source, "fixed");
  assert.equal(findShortcutConflict("new-terminal", "Alt+F4", {})?.source, "fixed");
  // Own default binding is allowed.
  assert.equal(findShortcutConflict("new-terminal", "Ctrl+T", {}), null);

  const custom = {
    "close-tab": "Ctrl+Shift+X",
    "new-terminal": "Ctrl+Shift+Y",
  } as const;
  const dup = findShortcutConflict("undo-close", "ctrl+shift+x", custom);
  assert.equal(dup?.source, "custom");
  assert.equal(dup?.actionId, "close-tab");
  assert.equal(dup?.label, "关闭当前标签");
  assert.equal(findShortcutConflict("close-tab", "Ctrl+Shift+X", custom), null);
  assert.equal(
    shortcutConflictMessage(dup!),
    "快捷键 Ctrl+Shift+X 已被「关闭当前标签」自定义占用",
  );
});

test("bug13: legacy duplicate/conflicting custom shortcuts are sanitized", () => {
  const sanitized = sanitizeCustomShortcuts({
    "new-terminal": "Ctrl+W",
    "close-tab": "Ctrl+Shift+X",
    "undo-close": "ctrl+shift+x",
    "quit-app": "Ctrl+Shift+Z",
    bogus: "Ctrl+Alt+Q",
  });
  assert.deepEqual(sanitized, {
    "quit-app": "Ctrl+Shift+Z",
    "close-tab": "Ctrl+Shift+X",
  });

  const store = new Map<string, string>();
  const prevWindow = (globalThis as { window?: unknown }).window;
  (globalThis as { window?: unknown }).window = {
    localStorage: {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => void store.set(k, v),
      removeItem: (k: string) => void store.delete(k),
    },
  };
  try {
    store.set(
      "jsh.shortcuts.custom.v1",
      JSON.stringify({
        "new-terminal": "Ctrl+W",
        "close-tab": "Ctrl+Shift+X",
        "undo-close": "ctrl+shift+x",
      }),
    );
    assert.deepEqual(loadCustomShortcuts(), { "close-tab": "Ctrl+Shift+X" });
    saveCustomShortcuts({
      "new-terminal": "Ctrl+Shift+Q",
      "quit-app": "Ctrl+Shift+Z",
    });
    assert.deepEqual(JSON.parse(store.get("jsh.shortcuts.custom.v1")!), {
      "quit-app": "Ctrl+Shift+Z",
    });
  } finally {
    if (prevWindow === undefined) {
      delete (globalThis as { window?: unknown }).window;
    } else {
      (globalThis as { window?: unknown }).window = prevWindow;
    }
  }
});
