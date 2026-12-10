#!/usr/bin/env node
// 把 tag（v1.2.3 / v1.2.3-beta.1）写入 workspace 版本与 Tauri 配置。
// 仅供 CI 发布使用；本地不传参数时只校验当前版本，不做修改。
//
// 用法：node scripts/set-version.mjs v0.2.0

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

/** 只替换 workspace.package 下的 version，避免误改依赖版本。 */
function updateCargoToml() {
  const file = path.join(root, "Cargo.toml");
  const text = fs.readFileSync(file, "utf8");
  const eol = text.includes("\r\n") ? "\r\n" : "\n";
  const lines = text.split(/\r?\n/);
  let inSection = false;
  let replaced = false;
  for (let i = 0; i < lines.length; i++) {
    const trimmed = lines[i].trim();
    if (trimmed === "[workspace.package]") {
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
    throw new Error("Cargo.toml 中未找到 [workspace.package] version");
  }
  fs.writeFileSync(file, lines.join(eol));
  console.log(`Cargo.toml workspace version -> ${version}`);
}

function updateTauriConf() {
  const file = path.join(root, "app", "tauri.conf.json");
  const conf = JSON.parse(fs.readFileSync(file, "utf8"));
  conf.version = version;
  fs.writeFileSync(file, `${JSON.stringify(conf, null, 2)}\n`);
  console.log(`app/tauri.conf.json version -> ${version}`);
}

function updateUiPackageJson() {
  const file = path.join(root, "ui", "package.json");
  const pkg = JSON.parse(fs.readFileSync(file, "utf8"));
  pkg.version = version;
  fs.writeFileSync(file, `${JSON.stringify(pkg, null, 2)}\n`);
  console.log(`ui/package.json version -> ${version}`);
}

updateCargoToml();
updateTauriConf();
updateUiPackageJson();
