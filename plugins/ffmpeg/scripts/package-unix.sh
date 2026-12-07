#!/usr/bin/env bash
# 打包 macOS/Linux 图形组件：构建 shim → 复制到 plugins/ffmpeg/<platform> → 写 manifest 哈希。
#
# 前置：feature `ffmpeg` 需要 FFmpeg 开发库（pkg-config 或 FFMPEG_DIR）。
# 没有开发库时也可以先打包 stub（第二个参数传 stub），主程序会自动走 CPU。
set -euo pipefail

root="$(cd "$(dirname "$0")/../../.." && pwd)"
mode="${1:-ffmpeg}" # ffmpeg | stub

case "$(uname -s)" in
  Darwin)
    platform="macos-$(uname -m)"
    lib="libjsh_gfx_ffmpeg.dylib"
    backend="ffmpeg-videotoolbox"
    ;;
  Linux)
    platform="linux-$(uname -m)"
    lib="libjsh_gfx_ffmpeg.so"
    backend="ffmpeg-vaapi"
    ;;
  *)
    echo "不支持的平台: $(uname -s)" >&2
    exit 1
    ;;
esac

cd "$root"
if [[ "$mode" == "ffmpeg" ]]; then
  cargo build -p jsh-gfx-ffmpeg --features ffmpeg --release
else
  cargo build -p jsh-gfx-ffmpeg --release
fi

dest_dir="$root/plugins/ffmpeg/$platform"
mkdir -p "$dest_dir"
cp "target/release/$lib" "$dest_dir/$lib"

if command -v sha256sum >/dev/null 2>&1; then
  hash="$(sha256sum "$dest_dir/$lib" | awk '{print $1}')"
else
  hash="$(shasum -a 256 "$dest_dir/$lib" | awk '{print $1}')"
fi

manifest="$root/plugins/ffmpeg/manifest.json"
entry="{
      \"sha256\": \"$hash\",
      \"backend\": \"$backend\"
    }"

if command -v jq >/dev/null 2>&1; then
  if [[ -f "$manifest" ]]; then
    tmp="$(mktemp)"
    jq --arg p "$platform" --argjson e "$entry" \
      '.abiVersion = 1 | .components[$p] = $e' "$manifest" >"$tmp"
    mv "$tmp" "$manifest"
  else
    printf '{\n  "abiVersion": 1,\n  "components": {\n    "%s": %s\n  }\n}\n' \
      "$platform" "$entry" >"$manifest"
  fi
  echo "manifest=$manifest"
else
  # 没有 jq 时只写平台片段，避免覆盖其它平台的哈希。
  printf '{\n  "%s": %s\n}\n' "$platform" "$entry" >"$root/plugins/ffmpeg/manifest.$platform.json"
  echo "未找到 jq：已写平台片段 plugins/ffmpeg/manifest.$platform.json，请手工合并到 manifest.json" >&2
fi

echo "已打包 $dest_dir/$lib"
echo "sha256=$hash"
