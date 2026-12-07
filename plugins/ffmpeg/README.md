# 可选 FFmpeg 图形组件

`jsh-gfx-ffmpeg` 是本项目的 H.264 解码 shim（Rust cdylib），主程序在运行时用
`libloading` 加载它，通过稳定的 C ABI 调用：

```text
jsh_gfx_ffmpeg_abi_version() -> u32
jsh_gfx_ffmpeg_probe(out) -> i32
jsh_gfx_ffmpeg_create(config) -> void*
jsh_gfx_ffmpeg_decode(ctx, data, len, out) -> i32
jsh_gfx_ffmpeg_decode_yuv420(ctx, data, len, out) -> i32
jsh_gfx_ffmpeg_destroy(ctx)
```

## 目录布局（绿色版 / 安装包一致）

```text
plugins/ffmpeg/
  manifest.json                       # ABI 版本 + 每平台组件 sha256
  windows-x86_64/jsh_gfx_ffmpeg.dll
  macos-aarch64/libjsh_gfx_ffmpeg.dylib
  linux-x86_64/libjsh_gfx_ffmpeg.so
```

`manifest.json` 示例见 `manifest.example.json`；`sha256` 必须是**最终分发文件**
的哈希。主程序校验 ABI 与哈希后才加载；缺失/损坏/版本不符只会记录日志并退回
CPU/无 AVC，不会阻塞启动。

> 分发注意：启用 `ffmpeg` feature 的组件在运行时还需要 FFmpeg 的动态库
> （`avcodec-*.dll` / `avutil-*.dll` 等，macOS/Linux 为对应 `.dylib`/`.so`）。
> 把它们放在同一平台目录下，并由安装器/签名流程校验整个目录；`manifest.json`
> 只覆盖我们的 shim。LGPL 合规也要求这些库可被用户替换。

## 环境变量（开发/排障）

| 变量 | 作用 |
|---|---|
| `JSH_GFX_FFMPEG_DIR` | 覆盖组件根目录（默认：可执行文件旁 `plugins/ffmpeg`） |
| `JSH_GFX_FFMPEG_DISABLE=1` | 完全不加载组件（强制 CPU/无 AVC） |
| `JSH_GFX_FFMPEG_ALLOW_UNVERIFIED=1` | 开发模式：清单缺哈希时仍允许加载（**不要随包分发**） |

## 构建 shim

feature `ffmpeg` 关闭时（默认）导出 stub，任何机器都能编译：

```powershell
cargo build -p jsh-gfx-ffmpeg --release
# 产物：target/release/jsh_gfx_ffmpeg.dll（平台对应后缀）
```

启用真实 FFmpeg 解码（需要 FFmpeg 开发库 + pkg-config 或 `FFMPEG_DIR`）：

```powershell
cargo build -p jsh-gfx-ffmpeg --features ffmpeg --release
```

打包脚本会复制产物、计算哈希并写入 `manifest.json`：

```powershell
pwsh plugins/ffmpeg/scripts/package-windows.ps1
# macOS / Linux:
bash plugins/ffmpeg/scripts/package-unix.sh
```

## FFmpeg 最小 LGPL 构建

`scripts/build-ffmpeg-lgpl.ps1` / `.sh` 是**文档化的参考脚本**（未在本仓库 CI 验证）：
只保留 H.264/HEVC 解码、平台硬解（D3D11VA / VideoToolbox / VA-API）与必要组件，
禁用编码器、avformat、avfilter、网络协议，并显式 `--disable-gpl --disable-nonfree`。

注意：

- FFmpeg 必须以**动态库**方式链接并随组件分发，才能满足 LGPL 的可重链接要求；
- 不得启用 GPL 组件（x264/x265 等）；
- 本项目只是分发者，最终合规（专利/许可）由发布方确认。

## 许可与源码

- 本 shim 属 JokerShell 工程，许可 GPL-3.0-or-later（见仓库说明）。
- FFmpeg 库为 LGPL-2.1-or-later，源码获取地址与合规说明见 `THIRD-PARTY.md`。
- 组件目录必须随包附带本 README、`THIRD-PARTY.md` 与 `manifest.json`。
