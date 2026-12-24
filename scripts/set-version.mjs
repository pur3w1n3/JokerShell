#!/usr/bin/env node
// 把 tag（v1.2.3 / v1.2.3-beta.1）写入根 Cargo.toml 的 [workspace.package] version。
// 根 Cargo.toml 是唯一版本源：
//   - 所有 Rust crate（含 app）通过 version.workspace = true 继承；
//   - app/tauri.conf.json 省略 version 字段，由 Tauri 2 自动从 app/Cargo.toml 读取；
//   - ui/vite.config.ts 在构建/开发时直接从根 Cargo.toml 读取并注入 __APP_VERSION__。
//
// 用法：node scripts/set-version.mjs v0.0.4

import fs from "node:fs";
import path from "node:path";
import process from "node:process";

const root = path.resolve(import.meta.dirname, "..");
const raw = (process.argv[2] ?? "").trim();
const version = raw.replace(/^v/, "");

if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(version)) {
  console.error(`无效版本号: ${raw || "(空)"}（期望 v1.2.3 或 v1.2.3-beta.1）`);
  process.exit(1);
}

/** 替换指定 Cargo.toml 某 section 下的 version 字段，避免误改依赖版本。 */
function updateCargoTomlSection(relPath, sectionHeader) {
  const file = path.join(root, relPath);
  const text = fs.readFileSync(file, "utf8");
  const eol = text.includes("\r\n") ? "\r\n" : "\n";
  const lines = text.split(/\r?\n/);
  let inSection = false;
  let replaced = false;
  for (let i = 0; i < lines.length; i++) {
    const trimmed = lines[i].trim();
    if (trimmed === sectionHeader) {
      inSection = true;
      continue;
    }
    if (inSection && trimmed.startsWith("[") && trimmed.endsWith("]")) break;
    if (inSection && /^version\s*=/.test(trimmed)) {
      lines[i] = `version = "${version}"`;
      replaced = true;
      break;
    }
  }
  if (!replaced) {
    throw new Error(`${relPath} 中未找到 ${sectionHeader} version`);
  }
  fs.writeFileSync(file, lines.join(eol));
  console.log(`${relPath} ${sectionHeader} version -> ${version}`);
}

updateCargoTomlSection("Cargo.toml", "[workspace.package]");
updateCargoTomlSection("desktop/Cargo.toml", "[package]");
