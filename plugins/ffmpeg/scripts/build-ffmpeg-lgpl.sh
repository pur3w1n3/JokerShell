#!/usr/bin/env bash
# FFmpeg 最小 LGPL 构建（macOS / Linux）参考脚本。
#
# 未在本仓库 CI 验证：需要 FFmpeg 源码与各平台编译依赖。
# 用法：
#   bash plugins/ffmpeg/scripts/build-ffmpeg-lgpl.sh /path/to/ffmpeg /path/to/prefix
set -euo pipefail

ffmpeg_src="${1:-$HOME/src/ffmpeg}"
prefix="${2:-$PWD/vendor/ffmpeg-lgpl}"

if [[ ! -x "$ffmpeg_src/configure" ]]; then
  echo "FFmpeg 源码不存在: $ffmpeg_src（git clone https://git.ffmpeg.org/ffmpeg.git）" >&2
  exit 1
fi

mkdir -p "$prefix"
cd "$ffmpeg_src"

# 平台硬解：macOS 用 VideoToolbox；Linux 用 VA-API。
hw_args=()
case "$(uname -s)" in
  Darwin)
    hw_args=(--enable-videotoolbox --enable-hwaccel=h264_videotoolbox,hevc_videotoolbox)
    ;;
  Linux)
    hw_args=(--enable-vaapi --enable-hwaccel=h264_vaapi,hevc_vaapi)
    ;;
esac

# 只保留 H.264/HEVC 解码 + 平台硬解 + 必要组件；显式禁用 GPL。
./configure \
  --prefix="$prefix" \
  --disable-everything \
  --disable-programs \
  --disable-doc \
  --disable-network \
  --disable-avdevice \
  --disable-avformat \
  --disable-avfilter \
  --disable-swresample \
  --enable-avcodec \
  --enable-avutil \
  --enable-swscale \
  --enable-shared \
  --disable-static \
  --enable-decoder=h264,hevc \
  --enable-parser=h264,hevc \
  "${hw_args[@]}" \
  --disable-gpl \
  --disable-nonfree \
  --disable-encoders \
  --disable-muxers \
  --disable-demuxers \
  --disable-protocols \
  --disable-filters \
  --disable-bsfs

make -j"$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)"
make install
echo "FFmpeg LGPL 已安装到 $prefix（设置 PKG_CONFIG_PATH 或 FFMPEG_DIR）"
