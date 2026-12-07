# 第三方许可：FFmpeg

`jsh_gfx_ffmpeg` 组件在启用 `ffmpeg` feature 时动态链接 FFmpeg 库
（libavcodec、libavutil 等）。

- FFmpeg 许可：LGPL-2.1-or-later（本项目的构建不允许 `--enable-gpl` / `--enable-nonfree`）。
- FFmpeg 源码：<https://ffmpeg.org/download.html> / <https://git.ffmpeg.org/ffmpeg.git>
- 本项目使用的 FFmpeg 版本与 configure 选项记录在构建脚本头部；
  分发时必须在组件旁提供对应源码或可获取源码的书面说明。
- 动态链接 + 可替换的 `plugins/ffmpeg/<platform>/` 组件满足 LGPL 的可重链接要求；
  不要在组件中静态链接 FFmpeg。

H.264 相关的专利许可不由 LGPL 覆盖；商业分发前请自行评估。
本文不是法律意见。

## 组件清单

| 组件 | 许可 | 说明 |
|---|---|---|
| FFmpeg（LGPL 最小构建） | LGPL-2.1-or-later | 见上 |
| jsh-gfx-ffmpeg shim | GPL-3.0-or-later | 本仓库代码 |
