# scripts/research — 图形路径调研基准

这些脚本只用于 `docs/07-graphics-acceleration.md` 的调研与基准，不参与产品构建。

## 1. Rust CPU 转换/打包基准

```powershell
rustc -O scripts/research/bench_gfx_convert.rs -o target/bench_gfx_convert.exe
.\target\bench_gfx_convert.exe
```

测量：YUV420→RGBA、AVC444 重组、BGRX→RGBA（逐像素 vs u32）、RDP full-stride rect 打包、memcpy。
本机（Core Ultra 9 275HX）结果：YUV420→RGBA 1080p 约 3.0 ms；AVC444 重组约 4.1 ms；BGRX u32 约 0.6 ms；memcpy 8.29 MiB 约 0.18 ms。

## 2. JS 帧路径基准

```powershell
node scripts/research/bench_frame_path.mjs
```

对比当前 `base64 + JSON + atob + 逐字节` 与 `ArrayBuffer` 视图。
本机（Node 26）1080p 全帧：base64 4.3 ms + JSON 4.2 ms + parse 2.2 ms + atob/loop 9.0 ms ≈ 20 ms；ArrayBuffer 视图 ~0 ms。

## 3. FFmpeg CPU vs D3D11VA

```powershell
pwsh -NoProfile -File scripts/research/ffmpeg_hwaccel_bench.ps1
```

需要 `ffmpeg` 在 PATH；脚本会生成 `scripts/research/clips/`（testsrc2 合成内容，90 帧）并输出 `ffmpeg_hwaccel_bench.csv`。
本机（FFmpeg 9.0.1、RTX 5070 Laptop + Intel iGPU）关键结果：

| 用例 | ms/帧 |
|---|---:|
| 1080p420 CPU 1 thread | 2.26 |
| 1080p420 CPU default | 1.57 |
| 1080p420 D3D11VA decode-only | 0.34 |
| 1080p420 D3D11VA + hwdownload NV12 | 0.87 |
| 1080p420 D3D11VA + hwdownload + BGRA | 2.96 |
| 1080p444 CPU 1 thread | 2.78 |
| 1080p444 D3D11VA decode-only | 3.99 |

注意：`decode-only` 不等待 GPU 完成，数字偏低；真实 CPU 合成器看 `hwdownload` 行。合成内容复杂度低，结果是下限。

## 4. 生成物

- `clips/`：基准脚本生成的合成视频，可删除后重跑脚本再生成。
- `ffmpeg_hwaccel_bench.csv`：本机测量结果，供文档引用。

未修改产品代码；所有结论以 `docs/07-graphics-acceleration.md` 的“未核实项”为准。
