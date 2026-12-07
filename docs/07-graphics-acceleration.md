# 07 — RDP/VNC 图形路径：硬件加速解码 + CPU 兜底双路径

> 状态：P0 已落地（2026-12，二进制通道 / 紧排 / WebGL / EGFX / 分辨率设置 / VNC CPU 优化）；
> P1 双路径骨架已落地（`jsh-gfx` + 可选 FFmpeg 组件 + EGFX AVC 接线，真机硬解待验证）。
> 实施记录与实测数据见 §6.1 / §6.2。
> 适用代码：`jsh-rdp`（IronRDP pdu 0.11 / connector 0.12 / session 0.13，session/connector 已 vendor）、`jsh-vnc`、`app`、`ui`。
> 结论先行：**当前最值得做的不是“硬解”，而是把 RDP 从 RAW 位图切到 EGFX、把帧传输从 JSON+base64 改成二进制、把 Canvas2D 逐字节拷贝改成 WebGL 上传。** 硬解只在 RDP 走 EGFX + H.264（AVC420/AVC444）时才有意义；VNC 的 H.264 在现实中覆盖率很低。

---

## 0. 结论摘要

1. **当前 RDP 没有硬解的前提。** `build_connector_config` 里 `BitmapCodecs(vec![])`、`support_dyn_vc_gfx_protocol: false`，服务端只能发 RAW/基础位图；没有 H.264 帧可解。硬解必须先开 EGFX（MS-RDPEGFX）并让服务端选择 AVC 编码。
2. **IronRDP 上游已经具备大部分能力。** vendor 的 `ironrdp-session 0.13` 会在 `ActiveStage::process` 内自动消费 EGFX compositor；`ironrdp-egfx 0.5` 已实现 EGFX 客户端、RemoteFX、RemoteFX Progressive、ClearCodec、Planar、AVC420、AVC444/v2，并提供可插拔的 `H264Decoder` trait。缺的是：连接器接线、`H264Decoder` 实现、能力探测/降级、帧传输与上屏。
3. **AVC444 不是 4:4:4 H.264。** 按 MS-RDPEGFX，AVC444 是两路 4:2:0 图像（main + auxiliary）在客户端重组为 4:4:4；因此**硬件解码器可以解每一路**，但每帧要解码两次，再做 CPU/GPU 重组。不要按“H.264 High 4:4:4”去找硬解，大多数 GPU 不支持那个 profile。
4. **VNC 的 H.264 是厂商扩展且碎片化。** TigerVNC 1.16.2 定义了 `encodingH264 = 50` 并有解码器，但 TigerVNC 服务端没有 H.264 编码器；KasmVNC 用另一组伪编码（-1026..-1029）做 H.264/H.265/AV1；RealVNC SDK、QEMU/libvncserver 没有；noVNC 2024 起用 WebCodecs 支持 encoding 50。现实覆盖率低且互不兼容。
5. **VNC 现实可用的有损路径是 Tight JPEG。** 当前 `jsh-vnc` 已实现 Tight（含 JPEG 子编码）；继续优化 JPEG/zlib/像素转换的 CPU 成本，比等 H.264 更实际。
6. **最大瓶颈在“帧搬运”，不在解码。** RDP 的 `try_emit_frame` 用 `data_for_rect` 返回**整帧 stride 的切片**：200×100 的脏矩形实际发送 743 KiB（紧凑只需 78 KiB，9.5×）；随后 EventBus broadcast 克隆、`app.emit` JSON+base64（+33% 体积）、JS `atob` + 逐字节循环、`putImageData`。1080p 全帧在 Node 上仅 base64/JSON/atob/逐字节就约 20 ms；WebView 通常更慢。
7. **P0 的顺序应是：** 二进制帧通道 → RDP EGFX（先不接 H.264 解码器，先吃 RemoteFX Progressive/ClearCodec 的带宽收益）→ RDP 脏矩形紧排 → WebGL 上屏 → VNC CPU 解码优化。硬解放 P1。
8. **硬解的收益边界：** 高分辨率/高帧率/弱 CPU/省电场景明显；在高端 CPU 上，“GPU 解码 + 下载到 CPU + YUV→RGBA”未必比优化过的软件解码更快。本机 1080p H.264 4:2:0：FFmpeg 软件解码约 1.6–2.3 ms/帧；D3D11VA 解码+下载 NV12 约 0.87 ms/帧，但再加 3.0 ms 的 YUV→RGBA 后约 3.9 ms/帧。**硬解主要省 CPU 和电，不保证降延迟；零拷贝上屏（P3）才同时降两者。** 另外，当前 RDP 会话固定 1280×720（`app/src/runtime.rs:1874-1885`），1080p/4K 的收益要先做尺寸可配置或 DisplayControl 动态 resize。
9. **推荐路线：** P0 不引入原生依赖；P1 在 Windows 先做“FFmpeg D3D11VA + CPU 下载”与“Media Foundation MFT”两个 spike，按体积/许可/实测二选一；macOS 用 VideoToolbox，Linux 用 VA-API/FFmpeg；P3 再做原生纹理直通。
10. **产品决策（已定，2026-12-08）：**
    - **优先级是流畅，不是画质。** 不追求 4:4:4 / ClearCodec 级别的文本锐利度，默认走硬件友好的路径。
    - **默认画质档：`fluent`（流畅）** —— 优先 AVC420（4:2:0，硬解覆盖最广），允许轻微的色度溢出与有损压缩。`sharp`（清晰，RemoteFX Progressive / AVC444）作为可选档，不默认启用、不做死磕。
    - **分辨率与帧率做成可选**：`1280×720` / `1600×900` / `1920×1080` / `跟随窗口`，并可设帧率上限（如 30 / 60）。内网带宽通常不是瓶颈，**高分辨率反而是渲染与解码的负担**，因此默认 `1600×900@30`，大屏用户自行上调；4K 不设为默认。
    - **接受 FFmpeg 动态库，且所有分发形态默认携带**（2026-12-08 定稿；绿色版同样携带，30 MB 体积可接受）：
      - **体积预算**：主程序 exe 维持 ~16 MB；`plugins/ffmpeg/<platform>/` 组件 8–14 MB（最小 LGPL 构建：仅 h264/hevc 解码 + `d3d11va`/`videotoolbox`/`vaapi`；禁用编码器、avformat、avfilter、网络协议）。**整包目标 ≤ 30 MB**；安装包压缩后约 20–24 MB。
      - **始终走 shim + 运行时加载**，即使组件随包分发：`plugins/ffmpeg/<platform>/jsh_gfx_ffmpeg.dll`（我们自己的 Rust cdylib，链 FFmpeg，导出稳定 C ABI：`probe/create/decode/destroy`），主程序用 `libloading` 加载并校验版本与哈希。理由：绿色版用户可能只拷部分文件、组件也可能损坏，**缺失时自动回 CPU，不让主程序启动失败**；同时动态链接满足 LGPL 可重链接要求，exe 不受 FFmpeg ABI 变化影响。
      - **一套代码覆盖三平台**：同一个 `H264Decoder` 实现按平台选 hwaccel，避免维护三套系统 API 适配。
      - 三种形态：**绿色版**（exe + `plugins/ffmpeg` + `data/`，解压即用）、**安装包**（同样携带，无需用户勾选）、**应用内更新组件**（后期，可热替换 `plugins/ffmpeg`）。
      - 许可：只使用 **LGPL 构建**（禁止 `--enable-gpl`），随组件附 LICENSE 与源码获取地址。
    - **不做 WebCodecs 方案**（macOS 10.15 不可用、需改 IronRDP 暴露 AVC payload、跨平台一致性差）；解码保留在 Rust 侧。
    - **不做原生子窗口零拷贝（P3）**，除非实测 `present_ms` 成为瓶颈。
    - **不自行分发 OpenH264**，使用 FFmpeg / 系统解码器；本项目不对外销售，专利实际风险可忽略。
    - **目标规格：1080p30 为上限基线，1600×900@30 为默认**；尺寸可配置与 DisplayControl resize 纳入 P0。

---

## 1. 现状与瓶颈

### 1.1 当前数据流

```text
RDP:
  TCP/TLS
    -> ironrdp_blocking::Framed::read_by_hint
    -> ActiveStage::process(&mut DecodedImage, ...)
    -> ActiveStageOutput::GraphicsUpdate(rect)
    -> try_emit_frame()                  // image.data_for_rect(rect).to_vec()
    -> RdpEvent::Frame { rect, stride, rgba }
    -> tokio mpsc (容量 64)
    -> AppRuntime 转发任务
    -> EventBus::publish(Event::FrameUpdated { rgba: Vec<u8> })   // broadcast + Clone
    -> app/src/bridge.rs: base64::encode + app.emit("gfx:frame", JSON)
    -> WebView: listen -> JSON parse -> atob -> 逐字节循环 -> createImageData
    -> ctx.putImageData(img, left, top)
```

```text
VNC:
  TCP/TLS
    -> VncClient::read_update()
    -> read_rectangle(): Raw / CopyRect / Hextile / ZRLE / Tight(+JPEG)
    -> Framebuffer::put_rect()           // BGRX -> RGBA，逐像素
    -> dirty rect 合并
    -> 每 33 ms 节流一次
    -> Framebuffer::rgba_rect()          // 紧凑行
    -> EventBus::publish(Event::FrameUpdated)
    -> 同上（base64 + JSON + Canvas2D）
```

### 1.2 关键代码事实

| 事实 | 位置 | 影响 |
|---|---|---|
| RDP 未宣告任何位图编解码器：`BitmapCodecs(vec![])` | `crates/jsh-rdp/src/client.rs:1075` | 只能走 RAW 位图，没有 RemoteFX/AVC |
| 未宣告 EGFX：`support_dyn_vc_gfx_protocol: false` | `crates/jsh-rdp/src/client.rs:1070` | 服务端不会建立 `Microsoft::Windows::RDS::Graphics` DVC |
| RDP 帧缓冲是 `PixelFormat::RgbA32` | `crates/jsh-rdp/src/client.rs:480-484`、`910` | 解码后是 RGBA；后续所有路径都按 4 B/px 处理 |
| `try_emit_frame` 发送整帧 stride 的切片 | `crates/jsh-rdp/src/client.rs:802-823` | 小脏矩形携带大量行间空隙；见 §1.3 |
| RDP 帧事件无显式帧缓冲尺寸 | `crates/jsh-rdp/src/client.rs:110-118` | app 用 `max(rect.right/bottom)` 推断；EGFX 局部更新/分辨率变化时可能偏小 |
| app 用 `fb_w.max(...)` 推断帧尺寸，只增不减 | `app/src/runtime.rs:1912-1932` | 同上；需要显式 `fb_width/fb_height` |
| EventBus 是 `broadcast::Sender<Event>`，`Event` 派生 `Clone` | `crates/jsh-protocol/src/bus.rs:20,74-77`；`schema.rs:112` | 每帧至少多一次 Vec 克隆；慢订阅者会撑大广播队列 |
| 桥接层 base64 + JSON | `app/src/bridge.rs:298-325` | +33% 文本体积、JSON 转义、JS 解析 |
| 前端逐字节 `atob` 循环 + `createImageData` | `ui/src/components/Workspace.tsx:2126-2161` | 主线程 O(n) 拷贝；1080p 全帧 8.29 MB |
| RDP 会话尺寸硬编码 1280×720 | `app/src/runtime.rs:1874-1885` | 未接 DisplayControl 动态 resize；1080p/4K 硬解收益需先解决桌面尺寸 |
| VNC `CopyRect` 每次 `framebuffer.rgba()` 克隆整屏 | `crates/jsh-vnc/src/client.rs:1039` | 8.29 MB/次；这是 P0 应直接修掉的低效点 |
| VNC `put_rect` 逐像素带边界检查 | `crates/jsh-vnc/src/client.rs:311-339` | BGRX→RGBA 可用 u32 swizzle/行级拷贝提速 |
| VNC Hextile 每 tile 分配 `Vec` 再 `put_rect` | `crates/jsh-vnc/src/client.rs:1281-1291`、`1308-1318` | 大量小分配 + 多次加锁 |
| VNC 帧节流 33 ms | `app/src/runtime.rs:1733` | 约 30 fps 上限；对文本够用，对视频会限制帧率 |

### 1.3 每帧成本模型（先算账，再谈硬解）

1080p RGBA 全帧 = `1920 * 1080 * 4` = **8.29 MiB**。30 fps 时原始像素吞吐 = **249 MiB/s**；base64 后文本约 **331 MiB/s**，再叠加 JSON 转义、UTF-16 字符串、`atob` 分配和逐字节循环。

**RDP 脏矩形浪费**（来自 `scripts/research/bench_gfx_convert.rs` 的实测/计算）：

| 脏矩形 | 当前 `data_for_rect` 切片 | 紧凑打包 | 倍数 |
|---|---:|---:|---:|
| 200×100 | 743.3 KiB | 78.1 KiB | **9.51×** |
| 800×600 | 4.39 MiB | 1.83 MiB | **2.40×** |
| 1920×1080 | 8.10 MiB | 8.10 MiB | 1.00× |

原因：`data_for_rect` 返回从 `(left, top)` 开始、到最后一行的 `width` 结束的连续切片，中间包含**每一整行的其余像素**。前端按 `stride = 全帧宽*4` 读取，画面正确，但网络/IPC 传了大量无用字节。文本办公场景的脏矩形通常很小，这个放大倍数最伤。

**JS 侧成本**（`scripts/research/bench_frame_path.mjs`，Node 26，仅代表量级）：

| 步骤（1080p 全帧） | 中位数 |
|---|---:|
| base64 编码 | 4.28 ms |
| JSON.stringify（含 base64） | 4.21 ms |
| JSON.parse | 2.16 ms |
| `atob` + 逐字节循环 | 9.00 ms |
| `Uint8Array` 零拷贝视图 | ~0 ms |
| `Uint8Array` 拷贝 | 2.12 ms |

也就是说，**当前路径仅“编码→JSON→解析→atob→逐字节”就约 20 ms/全帧**，还没算 Tauri IPC、`createImageData`、`putImageData` 和合成。WebView 的 JS 引擎通常比 Node 慢，实际更差。二进制通道 + WebGL 的目标是把这段压到 **≤ 3–5 ms**。

**CPU 侧拷贝**（同一台机器，标量 Rust）：

| 操作 | 中位数 |
|---|---:|
| YUV420→RGBA 1080p（IronRDP 风格标量） | 3.02 ms |
| AVC444 重组 + RGBA 1080p（简化标量） | 4.08 ms |
| BGRX→RGBA 逐像素 1080p | 1.02 ms |
| BGRX→RGBA u32 swizzle 1080p | 0.60 ms |
| 紧凑打包 800×600 | 0.024 ms |
| memcpy 1080p RGBA | 0.18 ms |

结论：**纯 memcpy 很便宜；贵的是 JS 字符串/逐字节路径、base64、以及“整帧 stride”造成的无效搬运。** 先修这些，收益比硬解确定得多。

### 1.4 为什么“先别上硬解”

- 文本/办公场景的帧往往是小脏矩形，瓶颈是固定开销和无效字节，不是 H.264 解码。
- 当前没有 EGFX/AVC，硬解没有输入。
- 硬解会引入动态库/平台代码/许可/打包复杂度，且“GPU 解码 → 下载 → YUV 转换 → RGBA 拷贝”可能比软件解码更慢（见 §5）。
- 只有在 P0 把传输和上屏修好之后，硬解的收益才可测量、才不会被其他瓶颈淹没。

---

## 2. 协议可行性

### 2.1 RDP 图形管道对比

| 管道 | 编码/压缩 | 服务端何时使用 | 客户端解码 | 硬件解码 | IronRDP 现状 |
|---|---|---|---|---|---|
| Legacy Bitmap（RAW） | 无压缩/位图缓存 | 未宣告 codec、老服务器 | CPU 像素拷贝 | 无 | **当前唯一路径** |
| Legacy RemoteFX（`CODEC_ID_REMOTEFX`） | DWT + RLGR 熵编码 | 宣告 RemoteFX codec 且服务端支持 | CPU（`ironrdp-graphics::rfx`） | 无 | 已支持解码；当前未宣告 |
| EGFX RemoteFX | 同上，走 Surface | EGFX + 服务端选择 RFX | CPU | 无 | `ironrdp-egfx 0.5` 已支持 |
| EGFX RemoteFX Progressive | 分层 tile，渐进刷新 | EGFX + 服务端选择 Progressive | CPU | 无 | 已支持（`WireToSurface2`） |
| EGFX ClearCodec | 文本/图形专用，缓存字形 | EGFX + 服务端选择 ClearCodec | CPU | 无 | 已支持 |
| EGFX Planar | 平面位图 | EGFX | CPU | 无 | 已支持 |
| **EGFX AVC420** | H.264 4:2:0 | EGFX + 客户端宣告 AVC420 | H.264 解码器 | **是**（4:2:0 广泛支持） | 已支持，需自带 `H264Decoder` |
| **EGFX AVC444 / AVC444v2** | 两路 H.264 4:2:0，重组 4:4:4 | EGFX + 客户端宣告 V10.x/AVC444 | 两次 H.264 + 重组 | **是**（每路 4:2:0） | 已支持，需 `decode_yuv420` |
| MS-RDPEVOR（视频重定向） | H.264 | 服务端视频播放重定向 | H.264 | 是 | 未实现；与桌面图形无关 |
| WebCodecs（客户端路径） | H.264 | 由我们转发压缩帧 | 浏览器 `VideoDecoder` | 取决于 WebView/OS | 需要改 IronRDP 接线或 VNC 专用路径 |

关键事实：

- **AVC 只在 EGFX 里出现。** Legacy 位图 codec 没有 H.264；想硬解必须开 EGFX。大致上 Windows 8.1 服务端提供 AVC420，Windows 10/11 才提供 AVC444；具体以服务端能力协商为准。
- **RemoteFX/Progressive/ClearCodec 没有硬件解码器。** 它们是 RDP 私有 codec；浏览器/OS 不提供 GPU 解码。它们能大幅降带宽，但 CPU 照旧。
- **AVC444 的两路都是 4:2:0。** `ironrdp-egfx-0.5.0/src/avc444.rs` 明确写了 main view 携带 luma + 子采样 chroma，auxiliary view 携带剩余 chroma；因此不要把它当成 H.264 High 4:4:4。硬件解码器只要支持 4:2:0 就能解每一路，但每帧要调用两次 `decode_yuv420`。
- **MS-RDPEVOR 是视频播放专用**，不是桌面图形管道；当前产品不需要。

### 2.2 IronRDP 支持矩阵（基于本仓库 vendor + crates.io 0.5/0.13）

| 能力 | 版本/位置 | 状态 | 说明 |
|---|---|---|---|
| EGFX 客户端（DVC） | `ironrdp-egfx 0.5` | ✅ 已实现 | `GraphicsPipelineClient`，能力协商 V8–V10.7 |
| EGFX 输出合成到 `DecodedImage` | `vendor/ironrdp-session 0.13`，`ActiveStage::process` → `drain_graphics_pipeline` | ✅ 已实现 | `ActiveStageOutput::GraphicsUpdate`；`take_damage_regions` 可取精确脏区 |
| EGFX AVC420 | `ironrdp-egfx 0.5` | ✅ 协议解析 + 解码调度 | 需要 `H264Decoder::decode` |
| EGFX AVC444/v2 | `ironrdp-egfx 0.5` | ✅ 协议解析 + 重组 | 需要 `H264Decoder::decode_yuv420` + `supports_yuv420() == true` |
| RemoteFX / Progressive | `ironrdp-egfx 0.5` | ✅ CPU 解码 | 无硬件路径 |
| ClearCodec / Planar / 位图缓存 | `ironrdp-egfx 0.5` | ✅ | 文本场景带宽/画质收益明显 |
| 连接器宣告 EGFX | `vendor/ironrdp-connector 0.12`，`support_dyn_vc_gfx_protocol` | ✅ 字段存在，默认 `false` | 当前 jsh 显式 `false` |
| DVC 注册 | `ironrdp_dvc::DrdynvcClient::with_dynamic_channel` | ✅ | 需要新增 `ironrdp-dvc 0.10` 依赖 |
| Legacy RemoteFX 宣告 | `ironrdp-pdu 0.11`，`client_codecs_capabilities(&[])` | ✅ | 返回含 RemoteFX 的 `BitmapCodecs` |
| 内置硬件 H.264 解码 | — | ❌ | 上游只提供 trait；`OpenH264Decoder` 是软件解码 |
| OpenH264 软件解码 | `ironrdp-egfx` feature `openh264` / `openh264-bundled` | ✅ | `openh264 0.9`，YUV420，单线程，4:2:0 |
| MS-RDPEVOR | — | ❌ | 未实现 |

> 结论：**“上游未实现需自己补”的部分主要是 `H264Decoder` 的硬件实现和连接器接线；“已支持可直接用”的部分是 EGFX/RemoteFX/Progressive/ClearCodec/AVC 协议与合成。** 这比很多旧资料描述的 IronRDP 状态好得多（0.13 在 2026-10 才加入 EGFX 合成）。

### 2.3 具体接线方式

#### 2.3.1 开 EGFX（推荐 P0）

```rust
use ironrdp_dvc::DrdynvcClient;
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};

struct NoopGfxHandler;
impl GraphicsPipelineHandler for NoopGfxHandler {}

// h264: Option<Box<dyn ironrdp_egfx::decode::H264Decoder>>
let gfx = GraphicsPipelineClient::new(Box::new(NoopGfxHandler), h264);
let drdynvc = DrdynvcClient::new().with_dynamic_channel(gfx);

connector = connector.with_static_channel(drdynvc);
config.support_dyn_vc_gfx_protocol = true;
```

注意：

- 必须先注册 EGFX-capable DVC，再宣告 `RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL`；否则服务端可能把图形路由到无人处理的通道，桌面会黑屏（`vendor/ironrdp-connector/src/lib.rs:332-352` 的注释明确警告）。
- `GraphicsPipelineClient` 的 `on_bitmap_updated` 不是必须的；`ActiveStage` 会通过 compositor 把像素写进 `DecodedImage` 并产生 `GraphicsUpdate`。no-op handler 足够。
- 没有 H.264 解码器时，`GraphicsPipelineClient` 会自动过滤掉 AVC 能力集；但**默认 handler 的能力列表里 V10.x 都隐含 AVC**，过滤后可能只剩 V8，反而拿不到 V10 的 Progressive/ClearCodec。P0 若先不接 H.264，必须用自定义 handler 显式宣告 `AVC_DISABLED` 的 V10.7/V10.4：

  ```rust
  use ironrdp_egfx::pdu::{
      CapabilitySet, CapabilitiesV8Flags, CapabilitiesV104Flags, CapabilitiesV107Flags,
  };

  struct NoAvcHandler;
  impl GraphicsPipelineHandler for NoAvcHandler {
      fn capabilities(&self) -> Vec<CapabilitySet> {
          vec![
              CapabilitySet::V10_7 {
                  flags: CapabilitiesV107Flags::SMALL_CACHE | CapabilitiesV107Flags::AVC_DISABLED,
              },
              CapabilitySet::V10_4 {
                  flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_DISABLED,
              },
              CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
          ]
      }
  }
  ```

  这样既保留 V10 的 RemoteFX Progressive/ClearCodec，又不会让服务端发 AVC。接入 H.264 后再去掉 `AVC_DISABLED`（或按解码器能力选择）。**注意：** 服务端在 `AVC_DISABLED` 下是否仍发 Progressive/ClearCodec 需要真机确认；若不发，就退回 V8 或提前接 OpenH264。该 handler/`DrdynvcClient` 接法已在本轮用 `ironrdp-egfx 0.5` + `ironrdp-dvc 0.10` 离线 `cargo check` 验证可编译。
- EGFX 在 Windows 8.1+ 才支持；Win7 服务器会拒绝 DVC，继续 legacy 位图。必须保留 `JSH_RDP_EGFX=0` 逃生开关。

#### 2.3.2 开 Legacy RemoteFX（P0 兜底/对照）

```rust
use ironrdp_pdu::rdp::capability_sets::client_codecs_capabilities;

let codecs = client_codecs_capabilities(&[])?; // 默认包含 RemoteFX
bitmap: Some(ironrdp_connector::BitmapConfig {
    lossy_compression: true,
    color_depth: u32::from(color_depth_bits.max(16)),
    codecs,
})
```

- 这会同时宣告 Surface Commands / Bitmap Codecs / Frame Acknowledge（`vendor/ironrdp-connector/src/connection_activation.rs:656-670`）。
- 老服务器/不支持的服务器可能忽略；需要在 Win7 SP1 + KB2984972、Windows Server 2012R2、Windows 10/11 上验证。
- 与 EGFX 同时宣告通常没问题：服务端优先 EGFX；EGFX 不可用时 legacy 仍可工作。但必须做真机矩阵，避免服务端选择异常。

#### 2.3.3 H.264 解码器接口

`ironrdp-egfx 0.5` 的 trait（本机 registry 源码 `src/decode.rs:306-354`）：

```rust
pub trait H264Decoder: Send {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame>;
    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        Err(DecoderError::msg("this decoder does not return YUV 4:2:0 planes"))
    }
    fn supports_yuv420(&self) -> bool { false }
    fn wait_until_ready(&mut self) -> bool { true }
    fn reset(&mut self) {}
}
```

- `decode` 返回 RGBA，适用于 AVC420；`decode_yuv420` 返回 Y/U/V 平面，适用于 AVC420 和 AVC444。
- 若 `supports_yuv420() == false`，`GraphicsPipelineClient` 会在能力协商时过滤掉 AVC444，只保留 AVC420；服务端不会发它不能画的 AVC444。
- 输入可能是 **Annex B**（`00 00 00 01` 起始码）或 **AVC 格式**（4 字节大端长度前缀）。解码器要兼容两种；`ironrdp_egfx::pdu::is_avc_format` / `avc_to_annex_b_into` 可用。
- `decode_yuv420` 必须返回“本次 `data` 对应的那一帧”，不能缓存/延迟返回；AVC444 依赖两次调用的顺序配对。
- **单实例/多 surface 风险**：`GraphicsPipelineClient` 只持有一个 `H264Decoder`，但 EGFX 可能有多个 surface（多显示器/RemoteApp）同时更新。上游默认假设一个解码器能处理交错的流；若服务端真的交错多个 surface 的 H.264 流，单实例解码器可能状态错乱。实现时先按“单 surface/单流”验证；多 surface 场景需要按 `surface_id` 分实例（要改 `ironrdp-egfx` 或在外层做路由）。VNC 的 encoding 50 本来就是每矩形独立上下文，`jsh-gfx` 要支持“一个 context 一个 decoder”的池。

### 2.4 VNC 编码现实

| 编码 | 编号 | 当前支持 | 硬件解码 | 现实覆盖率 | 说明 |
|---|---:|---|---|---|---|
| Raw | 0 | ✅ | 无 | 所有服务器 | 兜底 |
| CopyRect | 1 | ✅ | 无 | 常见 | 当前实现整屏克隆，P0 修 |
| Hextile | 5 | ✅ | 无 | 很常见 | CPU 小块填充，P0 优化 |
| ZRLE | 16 | ✅ | 无 | 很常见 | zlib + tile，P0 优化 |
| Tight | 7 | ✅ | 无 | 很常见 | 含 Basic/Fill/JPEG 子编码 |
| Tight JPEG | 7 子编码 9 | ✅ | 无（JPEG 硬解不通用） | 很常见 | 现实可用的有损路径 |
| JPEG | 21 | ❌ | 无 | 少数 | TigerVNC/部分服务器 |
| H.264 | 50 / KasmVNC -1026.. | ❌ | **是** | **低且碎片化** | TigerVNC encoding 50 与 KasmVNC 伪编码不同；见下 |
| JPEG 2000 | — | ❌ | 无 | 非主流 | RFB 无标准编码；不要投入 |

VNC H.264 的事实：

- TigerVNC 1.16.2 `common/rfb/encodings.h`：`encodingH264 = 50`。
- TigerVNC 有 `H264Decoder.cxx` / `H264LibavDecoderContext.cxx` / `H264WinDecoderContext.cxx`；**服务端没有 H.264 编码器**（仓库内搜索 `encodingH264` 只出现在 decoder/viewer）。
- 线格式（TigerVNC `H264Decoder.cxx`）：每个矩形 payload = `u32 len` + `u32 reset flags` + H.264 字节流；`reset flags` 的 bit0 重置当前矩形 context，bit1 重置所有 context；每个矩形维护独立 decoder（最多 64 个）。
- noVNC 2024 起用 **WebCodecs `VideoDecoder`** 实现 encoding 50（`core/decoders/h264.js`），输出 `VideoFrame` 后 `drawImage`；这说明“前端 WebCodecs”是可落地的。
- **KasmVNC** 也提供 H.264/H.265/AV1 视频模式，但它用的是另一组伪编码（`-1026`..`-1029`，见 KasmVNC 文档），不是 TigerVNC 的 encoding 50；线格式/协商都不同。也就是说 VNC 的 H.264 是**碎片化的厂商扩展**，实现一个不等于覆盖另一个。
- RealVNC VNC SDK 的编码枚举只有 `JPEG/JRLE/ZLIB/ZRLE/ZRLE2/TRLE/HEXTILE/RAW`，没有 H.264（RealVNC 文档）。
- QEMU/libvncserver 的编码列表没有 H.264。
- 真正会发 H.264 的常见服务器：PiKVM/BliKVM 等 KVM 设备、KasmVNC VDI、少数定制 TigerVNC 服务端。企业桌面 VNC（RealVNC/TightVNC/TigerVNC 默认）基本不发。

**结论：VNC 的硬解是“机会主义路径”，而且碎片化。** 不要为它做 P1；把 `VideoPipeline` 设计成可接收 H.264 帧即可，encoding 50 与 KasmVNC 视频模式需要分别适配，等真有服务器/客户需求再接线。

### 2.5 收益边界结论

| 场景 | 硬解是否有意义 | 原因 |
|---|---|---|
| 只有 RAW 位图 | **没有** | 没有视频解码；GPU 只能帮上屏 |
| Legacy RemoteFX | **没有** | 私有 DWT codec，无 GPU 解码器；收益是带宽 |
| EGFX RemoteFX/Progressive/ClearCodec | **没有** | 同上；文本场景画质/带宽很好，但 CPU 解码 |
| EGFX AVC420 | **有，内容相关** | 4:2:0 硬解广泛；文本边缘会有色度溢出 |
| EGFX AVC444 | **有，但成本翻倍** | 两路 4:2:0 解码 + 重组；画质最好，硬件解码可行 |
| VNC Tight JPEG | **没有** | JPEG 硬解不跨平台；CPU 解码已够快 |
| VNC H.264 50 | **理论有，现实很少** | 服务器覆盖率低；可用 WebCodecs/原生解码 |
| 1080p60/4K、弱 CPU、省电 | **明显有** | 固定功能解码器的能效优势 |
| 高端 CPU + 1080p30 文本 | **不明显** | 软件解码已很快；GPU 下载/转换可能更慢 |

**一句话：硬解的真实收益边界 = “EGFX + AVC + 高负载/弱 CPU/高分辨率”三者同时成立。** 其余情况，P0 的传输/上屏/CPU 优化收益更大、更确定。

---

## 3. 方案矩阵

### 3.1 解码后端

| 方案 | 成熟度 | 集成成本 | 跨平台 | 与 Tauri/WebView 适配 | 许可 | 维护活跃度 | 结论 |
|---|---|---|---|---|---|---|---|
| **FFmpeg + `ffmpeg-next 9.1` / `ffmpeg-sys-next 9.1`** | 很高（libavcodec） | 中高：`ffmpeg-next` **不包装 hwaccel**，要直接用 `ffmpeg-sys-next` 的 `AVHWDeviceContext`/`av_hwframe_transfer_data` | Win/macOS/Linux 全 | 解码后仍需下载/上传；零拷贝需自己做 | 绑定 WTFPL；FFmpeg 库 LGPL（需无 GPL 构建） | 活跃（2026-11） | **P1 首选“快速验证”**；是否随包分发需决策 |
| **FFmpeg sidecar 2.7** | 高 | 低：spawn 进程，传 Annex B，读 rawvideo | 全 | 进程 + 管道拷贝；无零拷贝 | MIT；FFmpeg 二进制另算 | 活跃（2026-11） | 原型/基准可用，产品不推荐 |
| **OpenH264 0.9.10** | 高（软件） | 低 | 全 | CPU RGBA/YUV；无硬解 | BSD-2；Cisco 二进制有专利许可，源码构建需法务确认 | 活跃 | **P0/P1 软件兜底**；4:2:0、单线程；1080p AVC444 两路可能达不到 30fps，需实测 |
| **GStreamer 0.25.4** | 高 | 高：运行时/插件分发 | Linux 最佳，Win/macOS 重 | `appsink` 下载；GL 可做但复杂 | 绑定 MIT/Apache；插件 LGPL 等 | 活跃 | Linux 可选后端，不作为跨平台主方案 |
| **Windows Media Foundation / D3D11VA（`windows 0.101`）** | 高（OS 内置） | 中高：MFT/COM/DXGI 样板多 | Windows | 输出 NV12/DXGI surface；可下载或 P3 直通 | MIT/Apache 绑定；OS 组件 | OS 生命周期 | **Windows 无 FFmpeg 依赖的备选** |
| **macOS VideoToolbox（`objc2-video-toolbox 0.3.2`）** | 高 | 中高：需从 Annex B 提取 SPS/PPS 建 `CMVideoFormatDescription`，再喂 `CMSampleBuffer`；输出 `CVPixelBuffer` | macOS | `CVPixelBuffer`/IOSurface；可 P3 直通 | Zlib/Apache/MIT | 活跃 | **macOS P2 首选** |
| **Linux VA-API（`cros-libva 0.0.13`/`libva 0.1.5`）** | 中 | 高：surface/config/context/slice 参数 | Linux | DRM PRIME/DMA-BUF；可 P3 直通 | BSD-3/MIT | 一般 | 复杂；优先 FFmpeg/GStreamer |
| **NVDEC（`nvidia-video-codec-sdk 0.4`/`cudarc`）** | 中 | 高：CUDA 上下文/驱动 | NVIDIA only | 设备间拷贝 | MIT 绑定；驱动闭源 | 一般 | 不作为主方案 |
| **WebCodecs（前端 `VideoDecoder`）** | 高（Chromium/Safari 16.4+） | 中：需要把压缩帧转发到前端；AVC444 重组复杂 | WebView2 好；macOS 10.15 不支持 | `VideoFrame` → `drawImage`/`texImage2D`，浏览器内部硬解 | Web 标准 | 活跃 | **Windows P1 的备选**；需 patch `ironrdp-egfx` 暴露 AVC payload，见 §3.3 |
| **wgpu 31 / naga** | 高 | 中 | 全 | **只做上屏/合成，不做解码** | MIT/Apache | 活跃 | P3 合成可用；不是解码方案 |
| **vulkano 0.35** | 中 | 高 | Vulkan | 视频扩展支持有限 | MIT/Apache | 一般 | 不推荐 |
| **rav1e** | 高 | — | — | AV1 **编码器** | BSD-2 | 活跃 | 与解码无关 |

补充事实：

- `ffmpeg-next 9.1.0` 的源码中没有 `hwaccel` 模块；`ffmpeg-sys-next 9.1.1` 才有 `av_hwdevice_ctx_create`、`av_hwframe_transfer_data`、`AV_PIX_FMT_D3D11` 等 FFI。若选 FFmpeg 硬解，必须接受“Rust 绑定 + 手写 unsafe FFI”的组合。
- `openh264 0.9` 的文档明确是 4:2:0、单线程；它不能解原生 4:4:4 H.264，但**可以解 AVC444 的两路 4:2:0**。
- `gstreamer-rs 0.25` 要求 Rust 1.92；本项目工具链满足，但 Windows/macOS 分发 GStreamer 运行时是主要成本。
- `wgpu` 不能直接导入 `ID3D11Texture2D`/`IOSurface`/DMA-BUF 作为外部纹理（需要 backend-specific unsafe/hal），所以它不是“零拷贝解码上屏”的现成答案。

### 3.2 上屏方案

| 方案 | 成熟度 | 成本 | 跨平台 | 优点 | 坑 | 结论 |
|---|---|---|---|---|---|---|
| Canvas2D `putImageData`（当前） | 高 | 低 | 全 | 简单、兼容 | 逐字节/整帧拷贝；主线程慢；`putImageData` 不走 GPU 快路径 | 仅兜底 |
| **WebGL1 `texSubImage2D`** | 高 | 低中 | WebView2/WKWebView/WebKitGTK 基本可用 | 直接上传纹理；无逐像素 JS；局部更新 | WebGL1 无 `UNPACK_ROW_LENGTH`，要求紧凑行；Y 翻转；上下文丢失 | **P0 默认** |
| WebGL2 + `UNPACK_ROW_LENGTH` | 高 | 低中 | 新版 WebView | 可直接带 stride 上传 | macOS 10.15/WKWebView 不保证 WebGL2 | 有则用，无则 WebGL1 |
| WebCodecs `VideoFrame` → `drawImage`/`texImage2D` | 高（新 WebView） | 中 | WebView2 好；macOS 13+；WebKitGTK 待验证 | 浏览器内硬解；少一个 Rust 解码器 | 需要转发压缩帧；AVC444 重组难；老 WebView 不支持 | Windows P1 备选 |
| 原生子窗口 + D3D11 swapchain（Windows） | 中 | 高 | Windows only | 可零拷贝；独立呈现 | z-order/输入/DPI/多显示器/窗口裁剪 | P3，仅在实测需要时 |
| 原生 `NSView` + `CAMetalLayer`/IOSurface（macOS） | 中 | 高 | macOS only | VideoToolbox 零拷贝 | AppKit 层级/事件穿透/Retina | P3 |
| GTK `GtkGLArea` + DMA-BUF（Linux） | 低中 | 很高 | Linux only | 理论零拷贝 | WebKitGTK 合成器/X11/Wayland 差异大 | P3 最后 |
| WebView2 Composition/DComp | — | 很高 | Windows | 真正纹理共享 | Tauri/wry 当前使用 windowed `ICoreWebView2Controller`，未暴露 composition controller；需 fork wry | 不推荐 |
| WebGPU | 中 | 中 | 新 WebView | 未来可编程合成 | macOS 10.15 不支持；WebView 支持不一 | 不作为基线 |

**关键结论：** 在 Tauri 的“WebView 内嵌 Canvas”模型下，**GPU 解码帧无法直接零拷贝进 WebGL 纹理**：WebGL 纹理在 WebView 的 GPU 进程/合成器里，D3D11/IOSurface/DMA-BUF 没有标准的 JS 导入 API。要真正零拷贝，只能走原生子窗口叠加；否则必须“下载到 CPU → 上传纹理”。这也是为什么“解码”和“上屏”必须分开设计。

### 3.3 推荐组合

- **P0（不引入原生依赖）**：二进制帧通道 + WebGL1 纹理上传 + Canvas2D 兜底；RDP 开 EGFX（无 H.264 解码器）+ Legacy RemoteFX；CPU 优化。
- **P1（Windows 硬解）**：
  - 方案 A（快速验证）：FFmpeg `d3d11va` + `av_hwframe_transfer_data` 下载 NV12 → `yuv`/`swscale` 转 RGBA → 现有帧通道。1–2 天可出数据；缺点是 FFmpeg 动态库。
  - 方案 B（无 FFmpeg 依赖）：Media Foundation `CLSID_CMSH264DecoderMFT` + DXGI device manager；代码多，硬件路径依驱动/MFT 而定。
  - 方案 C（前端硬解）：把 AVC420 压缩帧转发到 WebView，用 WebCodecs 解码；不增加 Rust 依赖，但需要改 IronRDP 的 AVC 接线，且 macOS 10.15 不可用。
  - 建议先做 A 的 spike 量化收益，再决定是否投入 B/C。
- **P2**：macOS VideoToolbox；Linux 先 FFmpeg VA-API，GStreamer 作为可选。
- **P3**：原生纹理直通；只有 P1/P2 的 `present_ms` 或拷贝次数证明上屏是瓶颈时才做。

---

## 4. 双路径架构设计

### 4.1 分层原则

1. **协议层只负责“拿到编码帧”**：`jsh-rdp` 继续用 IronRDP 解析 EGFX/AVC PDU；`jsh-vnc` 继续解析 RFB 矩形。不要把 H.264 解码塞进协议循环。
2. **`jsh-gfx` 负责“解码 + 策略 + 统计”**：不依赖 Tauri/UI，不依赖 `jsh-rdp`/`jsh-vnc` 的具体类型；用泛型 `EncodedFrame` 输入。
3. **`app` 负责“帧枢纽 + IPC”**：每会话一个 `GfxFrameHub`，把解码结果编码成二进制包，通过 Tauri Channel 推给前端；生产路径不再走 EventBus 的 `Vec<u8>` 广播，但保留 `FrameUpdated` 作为 selftest/legacy 回退路径（`app/src/selftest.rs` 仍依赖它）。
4. **`ui` 负责“上屏”**：`GfxRenderer` 接口，WebGL1 默认、Canvas2D 兜底；渲染循环用 `requestAnimationFrame` 合并。
5. **CPU 路径永远是默认可用路径**：硬件解码失败、被用户关闭、驱动黑名单、远程桌面/虚拟机环境，都必须无感回落到 CPU。

### 4.2 目录/模块划分建议

```text
crates/
  jsh-gfx/                         # 新增：与协议无关的图形管线
    Cargo.toml                     # features: h264-openh264, hw-d3d11, hw-videotoolbox, hw-vaapi, ffmpeg
    src/
      lib.rs
      types.rs                     # Codec / EncodedFrame / DecodedFrame / Rect / PixelData
      pipeline.rs                  # VideoPipeline / DecodePolicy / 降级状态机
      probe.rs                     # 启动时能力探测
      stats.rs                     # GfxStats / 直方图 / 计数器
      decoders/
        mod.rs                     # DecoderId / DecoderCaps / VideoDecoder trait
        openh264.rs                # 软件兜底（AVC420/AVC444 两路）
        d3d11.rs                   # Windows D3D11VA（P1）
        mft.rs                     # Windows Media Foundation（备选）
        videotoolbox.rs            # macOS（P2）
        vaapi.rs                   # Linux（P2）
        ffmpeg.rs                  # 可选：libavcodec 软/硬解（P1 spike）
      present/
        mod.rs                     # FramePacket 编码（二进制）
      vnc_h264.rs                  # RFB encoding 50 的辅助（可选）
  jsh-rdp/
    src/gfx.rs                     # impl ironrdp_egfx::decode::H264Decoder for jsh_gfx 适配器
  jsh-vnc/
    src/h264.rs                    # encoding 50 解析 + 调 jsh-gfx（可选）

app/src/
  gfx_hub.rs                       # 每会话帧枢纽、合并、背压
  commands.rs                      # gfx_subscribe / gfx_unsubscribe / gfx_report_stats
  bridge.rs                        # 移除 gfx:frame 的 base64 路径（保留旧开关）

ui/src/
  lib/gfx/
    FrameStream.ts                 # Tauri Channel -> ArrayBuffer -> 解析包头
    GfxRenderer.ts                 # 接口
    WebGLRenderer.ts               # WebGL1/2，局部 texSubImage2D
    Canvas2DRenderer.ts            # 兜底
    stats.ts                       # 前端 present 耗时上报
  components/Workspace.tsx         # 用 useGfxSurface 替换 gfx:frame 监听
```

依赖方向：

```text
app -> jsh-rdp / jsh-vnc / jsh-gfx
jsh-rdp -> jsh-gfx (feature "rdp")
jsh-vnc -> jsh-gfx (feature "vnc", optional)
jsh-gfx -> jsh-core (仅错误/ID 类型) + 平台 crate
jsh-core 不依赖 jsh-gfx
```

### 4.3 Rust 数据结构与 trait 草案

```rust
// jsh-gfx/src/types.rs

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// 一帧编码数据。生命周期借用自协议层缓冲区，解码器不得保存。
pub struct EncodedFrame<'a> {
    pub codec: Codec,
    pub data: &'a [u8],
    /// 目标区域（RDP surface rect / VNC rect）
    pub dst: Rect,
    /// 会话内唯一的 surface/rect 标识；H.264 解码器按它维护上下文
    pub surface: u32,
    /// 采集/接收时间，用于统计
    pub received_at: std::time::Instant,
    /// 是否关键帧（Annex B 中 SPS/IDR）
    pub keyframe: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderId {
    OpenH264,
    FfmpegSoftware,
    D3D11Va,
    MediaFoundation,
    VideoToolbox,
    VaApi,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DecoderCaps {
    pub hardware: bool,
    pub avc420: bool,
    pub avc444: bool,
    pub max_width: u16,
    pub max_height: u16,
}

/// 解码结果。CPU 路径返回紧凑行；GPU 路径返回平台句柄。
pub enum PixelData {
    Rgba8 {
        data: Vec<u8>,
        stride: usize, // 字节
    },
    Yuv420 {
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        y_stride: usize,
        uv_stride: usize,
    },
    Nv12 {
        data: Vec<u8>,
        stride: usize,
    },
    Gpu(GpuFrame),
}

pub struct DecodedFrame {
    pub pixels: PixelData,
    pub width: u16,
    pub height: u16,
    pub dst: Rect,
    pub decoder: DecoderId,
    pub decode_time: std::time::Duration,
}

/// 平台相关；用 feature 隔离，未启用时该变体不存在。
pub enum GpuFrame {
    #[cfg(windows)]
    D3D11 {
        texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        subresource: u32,
        format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    },
    #[cfg(target_os = "macos")]
    IoSurface {
        surface: objc2_io_surface::IOSurfaceRef,
    },
    #[cfg(target_os = "linux")]
    DmaBuf {
        fd: std::os::fd::OwnedFd,
        offset: u32,
        stride: u32,
        modifier: u64,
    },
}
```

```rust
// jsh-gfx/src/decoders/mod.rs

pub trait VideoDecoder: Send {
    fn id(&self) -> DecoderId;
    fn caps(&self) -> DecoderCaps;

    /// 同步解码。RDP 会话本身在 spawn_blocking 线程，VNC 需在专用线程调用。
    fn decode(&mut self, frame: &EncodedFrame<'_>) -> Result<DecodedFrame, DecodeError>;

    /// 冲刷延迟帧（B 帧/硬件队列）。实时场景通常不需要。
    fn flush(&mut self) -> Result<Vec<DecodedFrame>, DecodeError> {
        Ok(Vec::new())
    }

    /// 丢弃参考帧状态；下一次必须等关键帧。
    fn reset(&mut self);
}

#[derive(Debug)]
pub enum DecodeError {
    UnsupportedProfile,
    DeviceLost,
    DriverError(String),
    InvalidData(String),
    Timeout,
    OutOfMemory,
}
```

```rust
// jsh-gfx/src/pipeline.rs

pub enum DecodePolicy {
    /// 探测后用硬件；失败自动回落。
    Auto,
    /// 强制 CPU（低功耗/兼容/用户设置）。
    CpuOnly,
    /// 强制硬件；不可用时返回错误而不是静默回落（调试用）。
    ForceHardware,
}

pub struct VideoPipeline {
    primary: Box<dyn VideoDecoder>,
    fallback: Option<Box<dyn VideoDecoder>>,
    state: PipelineState,
    policy: DecodePolicy,
    stats: Arc<GfxStats>,
}

enum PipelineState {
    Hardware,
    Software,
    Failed,
}

impl VideoPipeline {
    pub fn decode(&mut self, frame: &EncodedFrame<'_>) -> Option<DecodedFrame> {
        let started = std::time::Instant::now();
        match self.primary.decode(frame) {
            Ok(decoded) => {
                self.stats.record_decode(started.elapsed(), self.primary.id());
                Some(decoded)
            }
            Err(err) => {
                self.stats.record_error(self.primary.id(), &err);
                if self.should_fallback(&err) {
                    self.switch_to_fallback();
                    // 关键：H.264 丢失参考帧后不能继续解 delta；等关键帧。
                    None
                } else {
                    // 坏帧不切换解码器，丢帧即可。
                    None
                }
            }
        }
    }
}
```

**设计要点：**

- `VideoPipeline` 不直接做上屏；它只产出 `DecodedFrame`。上屏由 `app` 的 hub 或 VNC 的 framebuffer 写入完成。
- 对 RDP，`jsh-rdp` 里再包一层适配器实现 `ironrdp_egfx::decode::H264Decoder`，把 `DecodedFrame` 转成 `ironrdp_egfx::decode::DecodedFrame` / `Yuv420Frame`。这样 IronRDP 的 compositor 保持不变。
- **最省事的 P1 起步**：先启用 `ironrdp-egfx` 自带的 `openh264-bundled`（或 `openh264-libloading` + Cisco DLL）feature，直接用 `OpenH264Decoder` 验证 AVC420/444 的协议/画面；确认无误后，再把 `VideoPipeline` 作为可替换实现接进去。不要一上来就写硬件解码器。
- 对 VNC，`jsh-vnc` 在 encoding 50 分支调用 `VideoPipeline`，把 `Rgba8` 写入 `Framebuffer`；若未来支持 GPU 上屏，则把 `GpuFrame` 交给 presenter。
- `PixelData::Gpu` 只在 P3 使用；P1 的硬件解码仍然 `hwdownload` 成 CPU 帧，保持现有链路不变。

### 4.4 RDP 适配：`H264Decoder` 实现

```rust
// jsh-rdp/src/gfx.rs

use ironrdp_egfx::decode::{DecodedFrame as EgfxFrame, DecoderResult, H264Decoder, Yuv420Frame};

pub struct GfxH264Decoder {
    pipeline: jsh_gfx::VideoPipeline,
}

impl H264Decoder for GfxH264Decoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<EgfxFrame> {
        let frame = jsh_gfx::EncodedFrame {
            codec: jsh_gfx::Codec::H264,
            data,
            dst: jsh_gfx::Rect { x: 0, y: 0, width: 0, height: 0 },
            surface: 0,
            received_at: std::time::Instant::now(),
            keyframe: false,
        };
        let decoded = self
            .pipeline
            .decode(&frame)
            .ok_or_else(|| jsh_gfx::DecodeError::InvalidData("decode failed".into()))?;
        match decoded.pixels {
            jsh_gfx::PixelData::Rgba8 { data, .. } => Ok(EgfxFrame::new(
                data,
                u32::from(decoded.width),
                u32::from(decoded.height),
            )),
            _ => Err(ironrdp_egfx::decode::DecoderError::msg(
                "decoder returned non-RGBA for decode()",
            )),
        }
        // 注意：EgfxFrame::new 要求 data.len() == width*height*4（紧凑），
        // 所以这里的 Rgba8 必须是紧排的；有 stride 时先按行打包。
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        // 同上，把 PixelData::Yuv420 转成 ironrdp_egfx::decode::Yuv420Frame。
        // Yuv420Frame::new(width, height, y, y_stride, u, v, uv_stride) 会校验长度。
        // 硬件路径通常是 NV12：先拆成 Y/U/V 三个平面，再构造。
        Err(ironrdp_egfx::decode::DecoderError::msg(
            "YUV420 path not implemented yet",
        ))
    }

    fn supports_yuv420(&self) -> bool {
        false // 实现 decode_yuv420 并验证 AVC444 后改为 true；否则不要宣告 AVC444
    }

    fn reset(&mut self) {
        self.pipeline.reset();
    }
}
```

**RDP 侧需要同步修的 3 件事：**

1. **显式帧尺寸**：`RdpEvent::Frame` 增加 `fb_width`/`fb_height`（来自 `image.width()/height()`），app 不再用 `max(rect)` 推断。EGFX `ResetGraphics` 后尺寸可能变化。
2. **重激活后补全帧**：`run_reactivation` 重建 `DecodedImage` 后，主动 `try_emit_frame` 一个全屏矩形；否则服务端若只发局部更新，客户端会保留旧尺寸/旧内容。
3. **精确脏区**：`ActiveStage::take_damage_regions()` 可拿多个矩形；P1 把 `RdpEvent::Frame` 改成 `Frame { rects: Vec<Rect>, ... }` 或每帧多个 packet，避免 union 造成的过绘。

> 颜色：MS-RDPEGFX AVC420/444 使用 **BT.709 full range**。让 IronRDP 的 `Yuv420Frame::to_rgba` 做转换，或自己转换时显式用 BT.709 full；不要用 BT.601 limited，否则颜色会偏。硬件解码器输出的 NV12 颜色元数据不可全信，以 RDP 规范为准。

> 尺寸前提：当前 `app/src/runtime.rs:1874-1885` 把 RDP 桌面固定为 1280×720。要在 1080p/4K 上评估硬解，必须先让尺寸可配置，或接 `DisplayControlClient`（`ActiveStage::encode_resize`）做动态 resize；否则所有 RDP 硬解收益都被 720p 限制。

紧排示例（直接替换 `try_emit_frame` 里的 `image.data_for_rect(rect).to_vec()`）：

```rust
fn pack_rect(image: &DecodedImage, rect: &InclusiveRectangle) -> Vec<u8> {
    let w = usize::from(rect.width()) * 4;
    let h = usize::from(rect.height());
    let stride = image.stride();
    let src = image.data_for_rect(rect);
    let mut out = Vec::with_capacity(w * h);
    for row in 0..h {
        out.extend_from_slice(&src[row * stride..row * stride + w]);
    }
    out
}
```

这样 `RdpEvent::Frame.stride` 就可以改成 `width*4`，前端 WebGL1 直接上传；代价是每帧多一次紧凑拷贝（实测 800×600 仅 0.024 ms）。

### 4.5 VNC 适配：encoding 50（可选）

VNC H.264 的矩形上下文与 RDP surface 类似，但更简单：

```rust
// 伪代码：read_rectangle() 的 encoding 50 分支
let len = read_u32().await?;
let flags = read_u32().await?;
if flags & 0x2 != 0 { reset_all_contexts(); }
if flags & 0x1 != 0 { reset_context(x, y, w, h); }
let data = read_exact(len).await?;
if len == 0 { return Ok(()); } // 只 reset，不解码
let decoded = pipeline.decode(EncodedFrame {
    codec: Codec::H264,
    data: &data,
    dst: Rect { x, y, width: w, height: h },
    surface: context_id(x, y, w, h),
    received_at: Instant::now(),
    keyframe: is_idr(&data),
})?;
framebuffer.put_rgba_rect(x, y, w, h, &decoded.rgba)?;
```

- VNC 的 H.264 是**每个矩形独立上下文**，不要把 RDP 的 surface 模型直接套过来；用 `context_id = hash(x,y,w,h)`。
- `len == 0` 的 reset 包必须处理；否则后续 delta 会参考旧帧。
- 只有真的遇到 encoding 50 才启用；默认 `SetEncodings` 不要宣告 50，避免服务器发我们未充分验证的流。
- 如果未来只想支持 VNC H.264，**WebCodecs（像 noVNC）可能比 Rust 解码器更省事**：Rust 只转发 `u32 len + u32 flags + payload`，前端 `VideoDecoder` 解码并 `drawImage`。代价是 macOS 10.15/老 WebView 不可用，且 AVC444 式重组不适用（VNC H.264 是单流）。
- VNC 最多 64 个矩形上下文；如果每个都建硬件解码器，会耗尽 GPU 资源。实现时限制并发硬件实例（如 4），其余用软件解码或共享同一解码器（若服务器流允许）。

### 4.6 能力探测

启动时异步探测，带 300–500 ms 超时，不阻塞连接；结果缓存到 `GfxCapabilities`，设置页可显示。

| 平台 | 探测 API | 判定 |
|---|---|---|
| Windows D3D11VA | `D3D11CreateDevice`（`D3D11_CREATE_DEVICE_VIDEO_SUPPORT`）→ `ID3D11VideoDevice::GetVideoDecoderProfileCount/GetVideoDecoderProfile` → `CheckVideoDecoderFormat(DXGI_FORMAT_NV12)` → `GetVideoDecoderConfigCount`（1920×1080） | 找到 `D3D11_VIDEO_DECODER_PROFILE_H264_VLD_NOFGT` 且 NV12 可解码 |
| Windows MFT | `MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_HARDWARE, ...)` 找 H.264 MFT；`MF_SA_D3D11_AWARE` | 有硬件 MFT 且能 `SetOutputType(NV12)` |
| macOS | `VTIsHardwareDecodeSupported(kCMVideoCodecType_H264)`；创建 1080p session，读 `kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder` | 返回 true |
| Linux VA-API | `vaInitialize` + `vaQueryConfigProfiles` 含 `VAProfileH264High`；`vaCreateConfig`/`vaCreateContext` 1080p | 创建成功 |
| Linux NVDEC | `cuInit` + `cuvidGetDecoderCaps(cudaVideoCodec_H264)` | `bIsSupported` |
| 软件 | `openh264::decoder::Decoder::new()` 或 FFmpeg `avcodec_find_decoder(H264)` | 总能成功（兜底） |

探测结果：

```rust
pub struct GfxCapabilities {
    pub hardware: Vec<DecoderId>,
    pub software: Vec<DecoderId>,
    pub avc444_software: bool, // 是否支持 YUV420 两路
    pub max_width: u16,
    pub max_height: u16,
    pub probed_at: std::time::Instant,
}
```

> 输入归一化：在 `jsh-gfx` 入口统一判断 Annex B / AVCC，必要时转 Annex B；不要让每个平台解码器各自实现一遍。Windows MF/VideoToolbox 对格式更挑剔，FFmpeg/OpenH264 相对宽松。

用户设置（新增）：

```text
图形加速：自动 / 仅 CPU / 强制硬件（调试）
画质偏好：自动 / 优先清晰（AVC444/RFX） / 优先流畅（AVC420）
```

### 4.7 降级状态机

```text
Probing
  ├─ 硬件可用 & policy=Auto/Force -> Hardware
  └─ 否则 -> Software

Hardware
  ├─ 成功 -> Hardware（累计错误窗口清零）
  ├─ DeviceLost/DriverError -> 重建一次 -> 仍失败 -> Software
  ├─ UnsupportedProfile -> Software（下次连接不再宣告该 profile）
  ├─ InvalidData -> 丢帧，不切换（等下一个关键帧）
  └─ 连续 N 次超时（N=3，窗口 5s） -> Software

Software
  ├─ 成功 -> Software
  └─ 连续失败 -> Failed（提示用户；保留最后一帧）

Failed
  └─ 用户重连/切换设置 -> Probing
```

**H.264 参考帧问题：** 解码器失败后，后续 delta 帧无法独立解码。切换解码器后必须**丢弃到下一个 SPS/IDR**；如果 10 秒内没有关键帧，标记会话“图形降级”，并在下一次重连时不宣告 AVC（或只宣告 AVC420）。不要试图用 `RequestFullFrame` 让服务端重发 IDR——它只重发当前像素，不是编码关键帧。EGFX V10.3+ 的 `request_protocol_reset` 可触发能力重协商，但会清空 surface/缓存，需单独验证。

**错误分类原则：**

- `InvalidData`：服务器码流/实现问题，换解码器也没用；只丢帧 + 计数。
- `UnsupportedProfile`：能力问题，永久降级。
- `DeviceLost`：驱动/GPU 问题，重建设备一次；再失败降级。
- `Timeout`：可能是 GPU 挂起；连续多次才降级，避免误杀。
- `OutOfMemory`：降分辨率/降并发/降级。

### 4.8 帧传输：从 JSON+base64 到二进制 Channel

#### 4.8.1 为什么用 Tauri Channel

Tauri 2.12.6 的 `tauri::ipc::Channel` 支持 `InvokeResponseBody::Raw`；大于 1 KiB 的 raw payload 会走内部 `fetch` 命令，而不是 JSON/base64。前端 `Channel<ArrayBuffer>` 直接收到 `ArrayBuffer`（本机 `tauri-2.12.6/src/ipc/channel.rs:143-187,292-321`）。这正好替代 `app.emit("gfx:frame", { data: base64 })`。如果实测发现每帧一次 `fetch` 在高帧率下成为瓶颈，再评估本地 WebSocket/自定义协议；P0 不需要。注意：**小于 1 KiB 的 raw 包会走 `eval` + JSON 数字数组**，对极小的文本脏矩形可能不划算；实现时把小 rect 合并到 ≥1 KiB，或这类更新继续走旧 JSON 事件。

#### 4.8.2 二进制包格式

建议固定 40 字节头 + payload（小端）：

```text
offset  size  field
0       4     magic = "JGF1"（按字节比较；小端读作 0x3146474A）
4       2     version = 1
6       2     kind: 0=rect_rgba, 1=full_rgba, 2=stats, 3=resize
8       4     session_id
12      4     seq
16      2     left
18      2     top
20      2     width
22      2     height
24      2     fb_width
26      2     fb_height
28      4     stride (bytes, 紧凑行 = width*4)
32      2     format: 0 = RGBA8 紧凑
34      2     flags: bit0 = full_refresh
36      4     at_ms 低 32 位（Unix 毫秒；0 = 诊断关闭；前端 (Date.now() - at) >>> 0 还原）
40      N     payload (RGBA)
```

> 实现（`app/src/gfx_hub.rs`）当前只发 `kind=0`；头里不放 `payload_len`
> （= `buffer.byteLength - 40`），时间戳只放低 32 位以保持 40 字节定长头。
> 前端解析见 `ui/src/lib/gfx.ts`。

- 对 RDP/VNC 的 RGBA 路径，`stride = width*4`，payload 紧凑；前端 WebGL1 可直接 `texSubImage2D`。
- 若要支持多矩形，`kind=rect_rgba` 可在 payload 前加 `rect_count`，每个 rect 一个小头；P1 再做。
- `seq` 用于前端检测丢包/乱序；Channel 保证顺序，但丢帧合并时 seq 会跳。
- `flags.full_refresh` 表示前端应清空/重建纹理（尺寸变化、丢帧后的全量重发）。

Rust 侧组包（示意）：

```rust
fn encode_frame_packet(
    seq: u32,
    sid: u32,
    rect: (u16, u16, u16, u16),
    fb: (u16, u16),
    pixels: &[u8],
    flags: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(40 + pixels.len());
    out.extend_from_slice(b"JGF1");
    out.extend_from_slice(&1u16.to_le_bytes()); // version
    out.extend_from_slice(&0u16.to_le_bytes()); // kind = rect_rgba
    out.extend_from_slice(&sid.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&rect.0.to_le_bytes());
    out.extend_from_slice(&rect.1.to_le_bytes());
    out.extend_from_slice(&rect.2.to_le_bytes());
    out.extend_from_slice(&rect.3.to_le_bytes());
    out.extend_from_slice(&fb.0.to_le_bytes());
    out.extend_from_slice(&fb.1.to_le_bytes());
    out.extend_from_slice(&(u32::from(rect.2) * 4).to_le_bytes()); // stride
    out.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(pixels);
    out
}
```

#### 4.8.3 Rust 侧命令与帧枢纽

```rust
#[tauri::command]
pub async fn gfx_subscribe(
    state: tauri::State<'_, AppState>,
    sid: String,
    channel: tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>,
) -> Result<(), String> {
    let sid = parse_sid(&sid)?;
    let hub = state.runtime.gfx_hub(sid).ok_or("session not found")?;
    let mut rx = hub.subscribe();
    // 后台任务持有 channel；命令立即返回，避免阻塞前端 invoke。
    tokio::spawn(async move {
        while let Some(packet) = rx.recv().await {
            if channel.send(tauri::ipc::InvokeResponseBody::Raw(packet)).is_err() {
                break;
            }
        }
    });
    Ok(())
}
```

```rust
pub struct GfxFrameHub {
    // 每会话一个订阅者（单窗口）；多窗口场景改成每窗口一个 hub 或 broadcast。
    // 容量 3：允许 1 个在发、2 个排队；满时由生产者合并/请求全帧。
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    stats: Arc<GfxStats>,
}

impl GfxFrameHub {
    pub fn subscribe(&self) -> tokio::sync::mpsc::Receiver<Vec<u8>> {
        // 实现上可用 Mutex<Option<Sender>> 替换旧订阅；这里只示意。
        let (tx, rx) = tokio::sync::mpsc::channel(3);
        // self.tx = tx; ...
        rx
    }
}
```

**背压策略：**

- 每会话保留**最多 2–3 个未发送包**；超过时丢最旧。
- 丢包时设置 `needs_full_refresh = true`；通过 `RdpInput::RequestFullFrame`（VNC 用 `request_full_update`）让客户端重发当前完整画面，下一包带 `full_refresh`。不要假设 app 的 hub 能直接访问 `DecodedImage`。
- 文本/小脏矩形不能简单丢：如果队列满，合并脏区（像当前 RDP 的 `pending_repaint`），或在下一包中带 `union` 区域。
- 视频/大帧可以丢：丢帧只影响流畅度，不影响最终一致性。
- 永远不要在解码线程里 `blocking_send` 到 WebView；这会卡住 RDP 会话循环并饿死输入（当前代码已经用 `try_send` 避免这个问题）。
- 多窗口（标签拆出）时，每个窗口一个订阅；hub 需要 fan-out（broadcast 或每窗口一个 mpsc）。不要假设只有一个 WebView。

#### 4.8.4 前端接收

```ts
import { Channel, invoke } from "@tauri-apps/api/core";

const channel = new Channel<ArrayBuffer>();
channel.onmessage = (buf) => {
  const view = new DataView(buf);
  const magic = view.getUint32(0, true);
  // "JGF1" 的小端 u32 = 0x3146474A
  if (magic !== 0x3146474a) return;
  const kind = view.getUint16(6, true);
  const seq = view.getUint32(12, true);
  const left = view.getUint16(16, true);
  const top = view.getUint16(18, true);
  const width = view.getUint16(20, true);
  const height = view.getUint16(22, true);
  const fbWidth = view.getUint16(24, true);
  const fbHeight = view.getUint16(26, true);
  const stride = view.getUint32(28, true);
  const format = view.getUint16(32, true);
  const flags = view.getUint16(34, true);
  const atMsLo = view.getUint32(36, true);
  if (format !== 0 || stride !== width * 4 || buf.byteLength - 40 !== width * height * 4) {
    // 协议错误或非紧凑包：丢弃并请求全帧；不要直接 texSubImage2D
    return;
  }
  const pixels = new Uint8Array(buf, 40, len); // 零拷贝视图
  renderer.draw({ seq, left, top, width, height, fbWidth, fbHeight, stride, flags }, pixels);
};

await invoke("gfx_subscribe", { sid, channel });
```

注意：

- `Channel<ArrayBuffer>` 的 `onmessage` 收到的是 `ArrayBuffer`，不是 `Uint8Array`；用 `new Uint8Array(buf, offset, len)` 建视图，避免 `slice`。
- `channel` 必须在组件卸载时 `gfx_unsubscribe(sid)`；否则 Rust 任务会一直持有 channel，WebView 销毁后 `send` 失败才退出。
- 不要把 `invoke("gfx_subscribe")` 的 Promise 放在渲染关键路径上；命令应尽快返回。

#### 4.8.5 预估收益

| 项目 | 当前 | 二进制 Channel | 说明 |
|---|---:|---:|---|
| 1080p 全帧体积 | 8.29 MiB RGBA + base64 ≈ 11.06 MiB 文本 | 8.29 MiB + 40 B | 体积 −25% |
| Rust 侧编码 | base64 ~1–4 ms | 0（直接发送 Vec） | 取决于实现 |
| JS 侧解析 | JSON.parse + atob + 逐字节 ≈ 11–15 ms | ArrayBuffer 视图 ≈ 0 ms | 主要收益 |
| 主线程 | 逐字节循环阻塞 | 仅 `texSubImage2D` | 避免掉帧/输入卡顿 |
| RDP 200×100 脏矩形 | 743 KiB + base64 ≈ 991 KiB | 78 KiB + 40 B | 紧排后 −92% |

### 4.9 上屏：WebGL1 默认，Canvas2D 兜底

#### 4.9.1 WebGL1 渲染器

```ts
export class WebGLRenderer implements GfxRenderer {
  private gl: WebGLRenderingContext;
  private tex: WebGLTexture;
  private fbW = 0;
  private fbH = 0;
  private program: WebGLProgram;
  private quad: WebGLBuffer;

  resize(fbW: number, fbH: number) {
    if (fbW === this.fbW && fbH === this.fbH) return;
    this.fbW = fbW;
    this.fbH = fbH;
    this.gl.bindTexture(this.gl.TEXTURE_2D, this.tex);
    this.gl.texImage2D(this.gl.TEXTURE_2D, 0, this.gl.RGBA, fbW, fbH, 0,
      this.gl.RGBA, this.gl.UNSIGNED_BYTE, null);
    this.gl.viewport(0, 0, fbW, fbH);
  }

  draw(h: FrameHeader, pixels: Uint8Array) {
    const gl = this.gl;
    gl.bindTexture(gl.TEXTURE_2D, this.tex);
    // WebGL1：pixels 必须紧凑；Rust 已按 width*4 打包
    gl.texSubImage2D(gl.TEXTURE_2D, 0, h.left, h.top, h.width, h.height,
      gl.RGBA, gl.UNSIGNED_BYTE, pixels);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
  }
}
```

细节：

- **Y 翻转**：RDP/VNC 的 RGBA 是 top-down；WebGL 纹理原点在左下。不要用 `UNPACK_FLIP_Y_WEBGL` 做局部更新（它只翻转子矩形，会错位）；在顶点着色器/纹理坐标里翻转 V。
- **sRGB**：不要给纹理加 `SRGB8_ALPHA8`，否则颜色会变；保持 `RGBA8` 直接采样。
- **Alpha**：RDP 正常更新路径会把 alpha 写成 255；但 `DecodedImage` 初始为 0，未覆盖区域/异常路径可能仍是 0。WebGL 关闭混合（`gl.disable(gl.BLEND)`）时 alpha 不影响显示；Canvas2D 路径建议把 alpha 统一成 255（或使用不透明合成），避免透明区域。
- **纹理过滤**：1:1 显示用 `NEAREST`，缩放时用 `LINEAR`；`image-rendering: pixelated` 只影响 CSS，不影响 WebGL。
- **上下文丢失**：监听 `webglcontextlost`，重建纹理并请求全帧；这是 Windows 休眠/驱动更新后的常见问题。
- **WebGL2 优化**：若 `getContext("webgl2")` 成功，可用 `UNPACK_ROW_LENGTH = stride/4` 直接上传带 stride 的数据；但为了统一，仍建议 Rust 紧排，WebGL1/2 共用。

#### 4.9.2 Canvas2D 兜底

```ts
const img = ctx.createImageData(width, height);
img.data.set(pixels); // pixels 必须是紧凑 RGBA
ctx.putImageData(img, left, top);
```

- `ImageData` 构造要求 `Uint8ClampedArray` 长度 = `w*h*4`；如果 `pixels` 是 `Uint8Array` 视图，先 `new Uint8ClampedArray(pixels.buffer, pixels.byteOffset, pixels.byteLength)`。
- `putImageData` 不受 CSS 缩放影响；Canvas 的 `width/height` 必须等于帧缓冲尺寸，CSS 负责显示缩放。
- 仅在 WebGL 不可用/上下文丢失且重建失败时使用。

#### 4.9.3 渲染循环

- 收到 packet 只更新“最新帧槽”，不要每条消息都 draw。
- `requestAnimationFrame` 每帧取最新槽，合并同一帧的多个 rect，然后一次 draw。
- 对文本小更新，rAF 合并可把多次 `texSubImage2D` 合并为一次（如果 rect 不重叠；重叠则按顺序）。
- 前端统计 `present_ms = performance.now() - packet_received_at`，每 1 秒批量上报 `gfx_report_stats`。

### 4.10 CPU 兜底优化清单

按收益/风险排序：

| 优先级 | 优化 | 位置 | 预期 |
|---|---|---|---|
| P0 | RDP 脏矩形紧排（按行 copy，不再发整帧 stride） | `jsh-rdp/client.rs::try_emit_frame` | 小矩形 payload −50%~−90% |
| P0 | VNC `CopyRect` 用 `copy_within`，不再 `rgba()` 克隆整屏 | `jsh-vnc/client.rs:1039` | 每次 CopyRect 省 8 MB；注意重叠区域按方向选择 `copy_within` 的遍历顺序 |
| P0 | VNC `put_rect` 行级 + u32 swizzle | `jsh-vnc/client.rs:311-339` | 1080p 全屏 1.02→0.60 ms（实测） |
| P0 | Hextile 直接 `fill_rect`，去掉每 tile `Vec` | `jsh-vnc/client.rs:1281-1318` | 减少分配/加锁 |
| P0 | 帧缓冲锁粒度：每矩形锁一次，而不是每 tile/子矩形 | `Framebuffer` | 减少锁开销 |
| P1 | ZRLE tile 并行（rayon，按 64×64 tile；zlib inflate 仍串行，因为流有状态） | `jsh-vnc/codec.rs` | 大矩形 2–4×（核数相关） |
| P1 | `flate2` 切 `zlib-rs` backend | `jsh-vnc/Cargo.toml` | zlib 解压更快，纯 Rust |
| P1 | Tight JPEG 换 `zune-jpeg 0.5.15`（SIMD） | `jsh-vnc/codec.rs` | JPEG 解码更快；需回归画质 |
| P1 | JPEG 输出行级转换，避免逐像素 | `jsh-vnc/codec.rs::decode_tight_jpeg` | 减少边界检查 |
| P1 | RDP 精确脏区（`take_damage_regions`） | `jsh-rdp/client.rs` | 避免 union 过绘 |
| P1 | YUV→RGBA 用 `yuv` crate SIMD / 手写 SIMD | `jsh-gfx` / IronRDP 适配 | 3.02 ms → 约 1 ms |
| P1 | AVC444 重组 + RGBA 用 GPU shader 或 SIMD | `jsh-gfx` | 4.08 ms → 1–2 ms |
| P1 | VNC 解码移到 `spawn_blocking`/专用线程 | `app/runtime.rs` | 避免阻塞 async 读循环/输入 |
| P1 | 自适应帧率：静态降频、运动升频 | `app/runtime.rs` | 省 CPU/带宽 |
| P2 | RDP 16bpp/有损压缩开关 | profile options | 带宽/画质权衡 |
| P2 | VNC Fence/ContinuousUpdates（若服务器支持）✅ 已实现（声明 -312/-313、消息 248/150、请求节流） | `jsh-vnc` | 减少请求-响应 RTT；不属于硬解 |
| P2 | VNC Tight JPEG 质量伪编码按网络调整 | `jsh-vnc` | 带宽/画质权衡 |
| P2 | 相同帧去重（hash 脏区） | `app` | 静态桌面省 IPC |

**不要做的“优化”：**

- 不要为了省拷贝而把 `Vec<u8>` 在 EventBus 里传来传去；直接走专用帧通道。
- 不要在 JS 里用 `Array.prototype.slice`/`concat` 拼接帧；用视图。
- 不要在解码线程 `blocking_send` 到 UI；用有界队列 + 合并/丢帧。
- 不要把 JPEG 解码放在 async 任务里同步跑；会阻塞其他会话事件。

### 4.11 可观测性

```rust
pub struct GfxStats {
    pub session_id: u64,
    pub decoder: DecoderId,
    pub frames_in: AtomicU64,
    pub frames_out: AtomicU64,
    pub frames_dropped: AtomicU64,
    pub fallback_count: AtomicU64,
    pub hw_errors: AtomicU64,
    pub decode_ms: Histogram,      // p50/p95/p99
    pub convert_ms: Histogram,
    pub ipc_bytes: AtomicU64,
    pub ipc_ms: Histogram,
    pub present_ms: Histogram,     // 前端上报
    pub last_keyframe_age_ms: AtomicU64,
}
```

输出：

- 每 1 秒发一次 `gfx:stats`（小 JSON，不走二进制通道）或前端主动 `gfx_get_stats`。
- 设置 → 关于/诊断 增加“图形”小节：当前解码器、硬件/软件、分辨率、帧率、p50/p95 解码/上屏、丢帧、回落次数。
- 调试快捷键（如 Ctrl+Shift+G）显示角落 overlay：`dec=d3d11va 4.2ms p95 | ipc=8.1MB/s | present=3.1ms | drop=2`。
- `JSH_GFX_LOG=1` 时写 `data/logs/gfx.log`（JSON Lines，含时间/会话/事件/耗时，不含像素）。
- 指标定义：
  - **decode_ms**：`VideoDecoder::decode` 前后。
  - **convert_ms**：YUV→RGBA/AVC444 重组（如果不在 decode 内）。
  - **ipc_ms**：Rust 组包到 `channel.send` 返回；前端 `onmessage` 时间戳可估算传输。
  - **present_ms**：前端收到包到 `texSubImage2D`/`drawImage` 返回。
  - **e2e_frame_ms**：服务端接收时间（RDP `framed.last_read_at()`）到前端 present；需要把时间戳放进包头（`received_at_micros` 相对会话起点），前端用 `performance.now()` 对齐有误差，只用于趋势。
  - **input_to_photon_ms**：需要高速相机/光电传感器，实验室手动测量；CI 不做。

---

## 5. 收益评估

### 5.1 测试机与基准方法

本机（用于本轮基准）：

- CPU：Intel Core Ultra 9 275HX
- GPU：NVIDIA RTX 5070 Laptop + Intel iGPU
- OS：Windows 11
- FFmpeg：9.0.1-full_build（gyan.dev，GPL 构建，仅用于研究）
- Rust：1.100.0；Node：26.8.1

基准脚本（均在 `scripts/research/`）：

- `bench_gfx_convert.rs`：YUV→RGBA、AVC444 重组、BGRX→RGBA、rect 打包、memcpy。
- `bench_frame_path.mjs`：base64/JSON/atob/逐字节 vs ArrayBuffer 视图。
- `ffmpeg_hwaccel_bench.ps1`：CPU vs D3D11VA，decode-only vs hwdownload。

### 5.2 FFmpeg 解码基准（本机，1080p/720p，90 帧，3 次中位数）

| 用例 | CPU 时间/帧 | 估算 fps | 说明 |
|---|---:|---:|---|
| 720p420 CPU 1 thread | 1.04 ms | 957 | libavcodec 单线程 |
| 720p420 CPU default | 1.21 ms | 826 | 多线程开销/调度 |
| 720p420 D3D11VA decode-only | 0.18 ms | 5625 | GPU 异步，数字偏低 |
| 720p420 D3D11VA + hwdownload NV12 | 0.52 ms | 1915 | 更接近 CPU 合成器 |
| 1080p420 CPU 1 thread | 2.26 ms | 443 | 简单合成内容 |
| 1080p420 CPU default | 1.57 ms | 638 | 多线程 |
| 1080p420 D3D11VA decode-only | 0.34 ms | 2903 | GPU 异步，数字偏低 |
| 1080p420 D3D11VA + hwdownload NV12 | 0.87 ms | 1154 | 含下载/同步 |
| 1080p420 D3D11VA + hwdownload + BGRA | 2.96 ms | 338 | 含 swscale 颜色转换 |
| 1080p444 CPU 1 thread | 2.78 ms | 360 | 原生 4:4:4（RDP AVC444 不是这个） |
| 1080p444 CPU default | 2.26 ms | 443 | 同上 |
| 1080p444 D3D11VA decode-only | 3.99 ms | 251 | 耗时与软件同量级；未显示硬件解码路径，说明 4:4:4 未被 D3D11VA 接管 |

解读：

- `testsrc2` 是低复杂度合成内容，真实桌面/视频可能更重；这些数字是**下限**。
- D3D11VA decode-only 不等待 GPU 完成，不能直接当端到端延迟；`hwdownload` 行更可信。
- **1080p420 硬解 + 下载 NV12 0.87 ms，但再加 3.0 ms YUV→RGBA，约 3.9 ms/帧；软件解码 1.57 ms + 同样转换 3.0 ms ≈ 4.6 ms/帧。** 在这颗高端 CPU 上，硬解只省约 0.7 ms/帧，主要收益是 CPU 占用/功耗，不是延迟。
- **原生 4:4:4 没有 D3D11VA 硬解**（3.99 ms 与软件同量级）；这再次说明 AVC444 必须按“两路 4:2:0”处理，而不是找 4:4:4 硬解。
- 上表是 **FFmpeg libavcodec** 软件解码，不是 OpenH264；OpenH264 单线程通常更慢，1080p AVC444（两路）可能达不到 30fps。P1 必须单独测 OpenH264，不能直接套用上表。

### 5.3 端到端估算模型

设：

- `T_decode`：H.264 解码（CPU 或 GPU）。
- `T_xfer`：GPU→CPU 下载（硬件路径）或 0（软件路径）。
- `T_convert`：YUV→RGBA / AVC444 重组。
- `T_compose`：写入 `DecodedImage`/framebuffer。
- `T_ipc`：组包 + Tauri Channel + JS 解析。
- `T_present`：纹理上传 + draw。

当前路径（RAW/CPU，1080p 全帧）：

```text
T_total ≈ T_decode(0) + T_copy(0.2) + T_eventbus_clone(0.2)
        + T_base64(4.3) + T_json(4.2) + T_parse(2.2) + T_atob(9.0)
        + T_imagedata(2–5) + T_putimagedata(5–10)
        ≈ 27–35 ms
```

P0 路径（CPU 解码 + 二进制 + WebGL）：

```text
T_total ≈ T_decode(1.5–3) + T_convert(1–3) + T_pack(0.02)
        + T_ipc(0.5–1) + T_texsub(1–3)
        ≈ 4–10 ms
```

P1 路径（硬件解码 + 下载 + WebGL）：

```text
T_total ≈ T_decode_gpu(0.3–0.9) + T_xfer(0.5–1.7)
        + T_convert(1–3) + T_ipc(0.5–1) + T_present(1–3)
        ≈ 3.3–9.6 ms
```

**结论：** 在 1080p30 文本场景，P0 就能把端到端从 30 ms 级降到 10 ms 级；P1 硬解的边际收益取决于 CPU 和内容。若目标是 1080p60/4K 或低功耗，P1 才有明显价值。

### 5.4 成功标准（建议写入验收）

| 阶段 | 指标 | 目标 |
|---|---|---|
| P0 | 1080p 全帧 JS 主线程耗时 | ≤ 5 ms（当前 ~20 ms） |
| P0 | RDP 200×100 脏矩形 IPC 字节 | ≤ 100 KiB（当前 ~991 KiB base64） |
| P0 | 1080p30 文本 RDP 端到端 p95 | 比基线 −30% |
| P0 | 1080p30 全屏视频 RDP 带宽 | 比 RAW 基线 −50%（EGFX/RemoteFX） |
| P0 | CPU（单核） | 不高于基线 |
| P1 | 1080p30 AVC420 硬件解码 | decode p95 ≤ 3 ms；present p95 ≤ 8 ms |
| P1 | 1080p30 AVC444 硬件解码 | decode p95 ≤ 6 ms（两路）；present p95 ≤ 12 ms |
| P1 | CPU（单核） | 硬件路径 ≤ 软件路径的 60% |
| P1 | 稳定性 | 2 小时无崩溃；强制失败后 2 s 内回落 |
| P2 | macOS/Linux | 同 P1，且 WebGL 上屏正常 |
| P3 | 零拷贝上屏 | 每帧 CPU 像素拷贝 ≤ 1 次；present p95 ≤ 4 ms |

### 5.5 iGPU/低端机判断

> 前提：当前 RDP 会话固定 1280×720（`app/src/runtime.rs:1874-1885`）。如果目标是 1080p/4K，必须先做桌面尺寸可配置或 DisplayControl 动态 resize；否则下面的 1080p 收益只适用于 VNC 或未来改造后的 RDP。

- **仅有核显的机器**：固定功能解码器仍然比 CPU 省电/省核；但 GPU 与 CPU 共享内存，`hwdownload` 的拷贝成本相对低（同一内存），硬解优势更明显。
- **独显 + 核显混合本**：如果 WebView 由核显驱动，而解码器选了独显，帧要跨 GPU 拷贝，可能比软件解码更慢。探测时应优先选择**驱动 WebView 的适配器**（通常是核显/主显示器适配器），或允许用户指定。
- **虚拟机/远程桌面/无 GPU**：探测失败，直接 CPU；不要尝试加载驱动。
- **老 Intel HD**：H.264 4:2:0 支持通常没问题，但 4K/10bit 可能不支持；按 profile 探测。

---

## 6. 分期落地计划

### P0 — 低风险高收益（不依赖硬解，1–2 周）

| 任务 | 交付 | 验收 | 回滚 |
|---|---|---|---|
| P0.1 二进制帧通道 | `gfx_subscribe` + 40B 包头 + `Channel<InvokeResponseBody>`；前端 `FrameStream.ts` | 1080p 全帧 JS 耗时 ≤ 5 ms；无 base64 | 设置 `JSH_GFX_TRANSPORT=legacy` 恢复 `gfx:frame` |
| P0.2 RDP EGFX | 加 `ironrdp-dvc 0.10` / `ironrdp-egfx 0.5`；`DrdynvcClient` + `GraphicsPipelineClient`（无 H.264，自定义 `AVC_DISABLED` handler）；`support_dyn_vc_gfx_protocol=true` | Win10/11 真机 EGFX 建立；RemoteFX Progressive/ClearCodec 画面正确；Win7 回退 legacy | `JSH_RDP_EGFX=0` |
| P0.3 RDP Legacy RemoteFX | `client_codecs_capabilities(&[])` 填入 `BitmapConfig` | 支持的服务端带宽下降；不支持的服务端无回归 | 空 codecs 回退 |
| P0.4 RDP 紧排 + 尺寸 | `try_emit_frame` 按行打包；`Frame` 带 `fb_width/fb_height`；重激活后补全帧；桌面尺寸从 profile/窗口读取（至少不再硬编码 1280×720） | 200×100 脏矩形 ≤ 100 KiB；EGFX 分辨率变化不漏画；可配置 1080p | 保留旧字段/开关 |
| P0.5 WebGL 上屏 | WebGL1 renderer + Canvas2D 兜底；rAF 合并 | 1080p30 无逐字节循环；上下文丢失可恢复 | 设置 `gfx_renderer=canvas2d` |
| P0.6 VNC CPU 优化 | CopyRect `copy_within`；put_rect u32；Hextile 直接 fill；锁粒度 | 1080p CopyRect 不再 8 MB 克隆；Hextile 帧时间下降 | 代码回滚 |
| P0.7 统计 | `GfxStats` + `gfx:stats` + 设置页/overlay | 能看到 decode/ipc/present/丢帧/回落 | 无 |

**P0 完成判据：** 在不引入任何原生依赖的情况下，1080p30 文本 RDP（需先完成 P0.4 的尺寸可配置/DisplayControl）的端到端 p95 比当前下降 ≥30%；全屏视频 RDP 带宽比 RAW 下降 ≥50%；所有现有测试通过；Win7 RDP 真机不回归。

### 6.1 P0 实施记录（2026-12）

| 任务 | 状态 | 落地位置 | 实测/说明 |
|---|---|---|---|
| P0.1 二进制帧通道 | ✅ | `app/src/gfx_hub.rs`、`gfx_subscribe`/`gfx_unsubscribe` 命令、`ui/src/lib/gfx.ts`、`Workspace.tsx` | 40B 头 + 紧凑 RGBA 经 `Channel<InvokeResponseBody>`；`gfx:frame` 保留回退；`JSH_GFX_TRANSPORT=legacy` 强制旧路径 |
| P0.2 RDP EGFX | ✅ 代码 / ⏳ 真机 | `crates/jsh-rdp/src/client.rs`（`DrdynvcClient` + `GraphicsPipelineClient` + `NoAvcGfxHandler`） | `AVC_DISABLED` 的 V10.7/V10.4 + V8；`JSH_RDP_EGFX=0` 回退。本机只有 Win7 目标（不支持 EGFX），未能验证带宽收益 |
| P0.3 RDP Legacy RemoteFX | ✅ | 同上 `BitmapConfig.codecs` | `client_codecs_capabilities(&[])`；服务端不支持时忽略 |
| P0.4 RDP 紧排 + 尺寸 | ✅ | `try_emit_frame`/`pack_rect`、`RdpEvent::Frame{fb_width,fb_height}`、`GraphicsSettings`、DisplayControl resize | 200×100 脏矩形：1920 宽 743.3 KiB → 78.1 KiB（9.51×），1280 宽 495.8 KiB → 78.1 KiB（6.34×）；Win7 真机单帧 1024×716 = 2,932,736 B（rect 面积×4） |
| P0.5 WebGL 上屏 | ✅ 代码 / ⏳ 真机 | `ui/src/lib/gfx.ts`（`GfxSurface`） | WebGL1/2 纹理 + `texSubImage2D`；Canvas2D 兜底；rAF 合批；帧率上限；上下文丢失恢复后请求全帧 |
| P0.6 VNC CPU 优化 | ✅ | `crates/jsh-vnc/src/client.rs`、`codec.rs` | CopyRect 原地 `copy_within`（不再克隆整屏）；行级 + u32 混淆；Hextile 直接填充；ZRLE 行带并行（≤4 线程）；Tight JPEG 换 `zune-jpeg` |
| P0.7 统计 | ✅ | `JSH_RDP_LATENCY` 后端三段 + 前端解析/上屏/端到端日志 | 前端每 2 秒输出 `frames/bin/avgProcess/avgPresent/avgE2E/maxE2E` |

**未完成 / 待验证：**

- 本机没有支持 EGFX 的服务端（只有 Win7 SP1），P0.2 的带宽收益、Progressive/ClearCodec 画面正确性未实测。
- WebGL 上屏在真实 WebView 中的像素正确性与耗时需要用户在 GUI 里验证（本环境只做了 TypeScript 构建与逻辑审查）。
- DisplayControl 三档分辨率/跟随窗口只在 Win7（不支持）上验证了「不回归、保持原尺寸」，动态 resize 需支持它的服务器。

### P1 — Windows 硬解（2–4 周，含 spike）

| 任务 | 交付 | 验收 | 回滚 |
|---|---|---|---|
| P1.0 Spike | FFmpeg D3D11VA vs Media Foundation 两个最小程序；测 1080p420/444 的 decode/download/convert/CPU | 有对比数据；决定主方案 | 不合并产品代码 |
| P1.1 `jsh-gfx` | `VideoPipeline` + `OpenH264` 软件兜底 + 能力探测 + 降级 | 强制 CPU/硬件失败回落可用 | feature flag |
| P1.2 硬件解码器 | D3D11VA（FFmpeg 或 MF）实现 `H264Decoder`；`decode_yuv420` | AVC420/444 画面正确；decode p95 达标 | 设置 `gpu_decode=off` |
| P1.3 RDP 接线 | EGFX + H.264；AVC444 能力过滤；关键帧恢复 | 1080p30 AVC420/444 稳定 2h | 重连不宣告 AVC |
| P1.4 统计/设置 | 解码器显示、回落计数、GPU/CPU 占用 | 用户可切换自动/CPU | 无 |

**P1 完成判据：** 1080p30 AVC420 硬件路径 CPU ≤ 软件 60%；decode p95 ≤3 ms；present p95 ≤8 ms；强制拔掉/禁用 GPU 后 2 s 内回落；无崩溃/花屏。

### 6.2 P1 实施记录（2026-12）

| 任务 | 状态 | 落地位置 | 实测/说明 |
|---|---|---|---|
| P1.1 `jsh-gfx` 管线 | ✅ 代码/单测 | `crates/jsh-gfx`（`types`/`probe`/`pipeline`/`stats`/`yuv`/`h264`） | 能力矩阵选择、GPU 失败回落、强制 CPU、连续 3 次超时降级、坏帧只丢不切换、切换后等 IDR；解码耗时 p50/p95 直方图 |
| P1.1 能力探测 | ⚠️ 骨架 | `plugin.rs` probe | 组件 probe 报告 D3D11VA / VideoToolbox / VA-API 是否可建；无组件时明确 `no-decoder`，AVC 保持关闭 |
| P1.2 FFmpeg 组件 | ⚠️ 骨架/未构建 | `crates/jsh-gfx-ffmpeg`、`plugins/ffmpeg/` | 稳定 C ABI + stub 可编译；`ffmpeg` feature 走 `ffmpeg-sys-next 9.1`（本机无开发库，未编译真解码路径）；LGPL 构建脚本/许可/哈希清单已文档化 |
| P1.2 运行时加载 | ✅ 代码/单测 | `jsh-gfx::plugin` | `libloading` + ABI 校验 + SHA-256 清单；缺失/损坏/版本不符 → 自动 CPU/无 AVC，不阻塞启动 |
| P1.3 RDP 接线 | ✅ 代码/单测 | `crates/jsh-rdp/src/gfx.rs`、`client.rs` | `H264Decoder` 适配；AVC420 仅在解码器可用时宣告；AVC444 需 `supports_yuv420()` 且两路验证（当前常量 false，不宣告）；失败保留最后一帧并标记降级 |
| P1.4 设置 | ✅ | `app/src/settings.rs`、`ui/src/components/SettingsDialog.tsx` | 「界面 → 图形」新增解码偏好 auto / gpu / cpu（默认 auto），旧配置缺字段回落 auto |
| P1.4 统计 | ✅ 日志 | `jsh-gfx::stats`、`gfx.rs` | 每秒/每 120 帧输出 decoder、path(gpu/cpu/none)、backend、fallback、p50/p95/max；`JSH_GFX_LOG=1` 提升为 info |

**P1 未完成 / 未验证：**

- 本机没有 FFmpeg 开发库，`ffmpeg` feature 的真实解码路径**未编译、未运行**；组件只能产出 stub DLL。产出真 DLL 需要：FFmpeg LGPL 开发库（见 `plugins/ffmpeg/README.md`）+ `cargo build -p jsh-gfx-ffmpeg --features ffmpeg`。
- 没有支持 EGFX AVC 的服务器：AVC420/AVC444 的真实画面、颜色、2 小时稳定性均未实测；AVC444 两路配对只有假解码器单测。
- 硬件解码耗时/present p95 未测（验收指标仍待真机）。
- UI 尚未消费 `GfxStatsSnapshot`（当前只在日志/诊断输出）；降级原因已用稳定字符串供后续展示。


### P2 — macOS/Linux（2–4 周）

| 平台 | 方案 | 验收 | 回滚 |
|---|---|---|---|
| macOS | VideoToolbox（`objc2-video-toolbox`）+ `CVPixelBuffer` 下载 | 1080p30 AVC420/444；WebGL 上屏；macOS 10.15/Apple Silicon | feature `hw-videotoolbox` 关闭 |
| Linux | FFmpeg VA-API（优先）/GStreamer（可选） | Intel/AMD/NVIDIA 至少各一台；X11/Wayland | feature `hw-vaapi` 关闭 |
| 通用 | CI 构建矩阵；动态库打包/签名 | 三平台安装包可启动 | 保留 CPU 版本 |

### P3 — 原生纹理直通（按需，4+ 周）

| 平台 | 方案 | 验收 | 回滚 |
|---|---|---|---|
| Windows | 子 HWND + D3D11 swapchain；输入穿透 | 零 CPU 像素拷贝；1080p60 present ≤4 ms；输入正常 | `gfx_present=webgl` |
| macOS | `NSView` + `CAMetalLayer`/IOSurface | 同上；Retina/多显示器 | 同上 |
| Linux | `GtkGLArea` + DMA-BUF | 仅特定发行版验证 | 同上 |

**P3 触发条件：** P1/P2 的 `present_ms` p95 > 8 ms，或每帧 CPU 像素拷贝 > 2 次，或用户明确要求 4K60 零拷贝。否则不做。

---

## 7. 风险与依赖

| 风险 | 概率 | 影响 | 缓解 |
|---|---|---|---|
| FFmpeg LGPL/GPL 合规 | 中 | 高 | 只构建 LGPL 最小解码器（无 x264/x265/GPL）；动态链接；提供许可/源码；法务审核；或改用平台原生 |
| FFmpeg 动态库分发/签名 | 高 | 中高 | Windows MSVC 构建/vcpkg；macOS `Frameworks` + 签名/公证；Linux AppImage/Flatpak；或 sidecar/原生替代 |
| OpenH264 专利许可 | 中 | 高 | Cisco 二进制专利许可 vs 源码构建；法务确认；保留切换 FFmpeg/平台解码的能力 |
| H.264 专利池（解码端） | 中 | 高 | 商业分发前做专利/许可评估；Cisco/Fraunhofer 等许可路径；本文不是法律意见 |
| EGFX 兼容性（Win7/老服务器/第三方） | 中 | 高 | `JSH_RDP_EGFX=0`；真机矩阵；EGFX 失败自动重连 legacy；日志 |
| IronRDP 0.x API 不稳定 | 高 | 中 | 精确 pin 版本；vendor 已用；升级前跑集成测试；适配层隔离 |
| AVC444 关键帧/重激活 | 中 | 高 | 丢弃到下一个 IDR；重激活后全帧；必要时重连不宣告 AVC |
| SPS/PPS/格式描述 | 中 | 中 | VideoToolbox/MF 需要自己解析 Annex B 的 SPS/PPS 建格式描述；FFmpeg 内部处理；加 NAL 解析单测 |
| WebView WebGL 差异 | 中 | 中 | WebGL1 基线；Canvas2D 兜底；上下文丢失重建；真机矩阵 |
| Tauri Channel 行为差异 | 低中 | 中 | 已在 2.12.6 源码确认 raw/fetch 路径；加协议版本号；回退 `gfx:frame` |
| 原生子窗口 z-order/输入/DPI | 高 | 高 | 仅 P3；opt-in；每平台独立验证；默认 WebGL |
| 硬件解码器安全 | 中 | 高 | 限制尺寸/分配（如 8192×8192、每帧 ≤ 64 MiB、并发解码器 ≤ 4）；及时更新驱动/解码库；fuzz 码流；不要把不可信码流交给未审计的 C 库 |
| 多会话 GPU 资源 | 中 | 中 | 限制并发硬解会话（如 4）；超出回落 CPU；统计 GPU 内存 |
| 混合 GPU 拷贝 | 中 | 中 | 选主显示器适配器；允许用户指定；实测 |
| 测量误差/内容差异 | 高 | 中 | 固定测试语料（文本/图片/视频）；记录服务器/编码器；p50/p95；实验室相机测输入延迟 |

---

## 8. 附录

### A. 版本/许可证矩阵

| 组件 | 本轮建议版本 | 许可证 | 备注 |
|---|---|---|---|
| `ironrdp-session` | 0.13.0（已 vendor） | MIT OR Apache-2.0 | EGFX 合成 |
| `ironrdp-egfx` | 0.5.0 | MIT OR Apache-2.0 | EGFX/AVC/RFX |
| `ironrdp-dvc` | 0.10.0 | MIT OR Apache-2.0 | Drdynvc |
| `ironrdp-connector` | 0.12.0（已 vendor） | MIT OR Apache-2.0 | `support_dyn_vc_gfx_protocol` |
| `ironrdp-pdu` | 0.11.0 | MIT OR Apache-2.0 | `client_codecs_capabilities` |
| `openh264` | 0.9.10 | BSD-2-Clause | 软件 4:2:0；Cisco 二进制专利许可 |
| `ffmpeg-next` | 9.1.0 | WTFPL（绑定） | 无 hwaccel 包装 |
| `ffmpeg-sys-next` | 9.1.1 | WTFPL（绑定） | FFI |
| FFmpeg 库 | 7.x/8.x/9.x LGPL 构建 | LGPL-2.1+ | 需无 GPL 组件 |
| `ffmpeg-sidecar` | 2.7.1 | MIT | 原型 |
| `gstreamer` | 0.25.4 | MIT OR Apache-2.0（绑定） | 插件许可各异 |
| `windows` | 0.101.0 | MIT OR Apache-2.0 | MF/D3D11 |
| `objc2-video-toolbox` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | macOS |
| `objc2-core-video` | 0.3.2 | 同上 | CVPixelBuffer |
| `objc2-io-surface` | 0.3.2 | 同上 | IOSurface |
| `cros-libva` | 0.0.13 | BSD-3-Clause | Linux VA-API |
| `wgpu` | 31.0.1 | MIT OR Apache-2.0 | 仅上屏/合成 |
| `flate2` | 1.1.11 | MIT OR Apache-2.0 | 可切 `zlib-rs` |
| `zune-jpeg` | 0.5.15 | MIT OR Apache-2.0 OR Zlib | JPEG |
| `rayon` | 1.12.0 | MIT OR Apache-2.0 | ZRLE 并行 |

### B. 基准数据与运行方式

```powershell
# 1) Rust 侧 CPU 转换/打包
rustc -O scripts/research/bench_gfx_convert.rs -o target/bench_gfx_convert.exe
.\target\bench_gfx_convert.exe

# 2) JS 侧 base64/JSON/atob vs 二进制
node scripts/research/bench_frame_path.mjs

# 3) FFmpeg CPU vs D3D11VA（需 ffmpeg 在 PATH）
pwsh -NoProfile -File scripts/research/ffmpeg_hwaccel_bench.ps1
# 输出 ffmpeg_hwaccel_bench.csv
```

本机结果见 §5.2；脚本会生成 `scripts/research/clips/`（testsrc2 合成内容），可替换为真实桌面录制以得到更接近实际的数字。

### C. 未核实项

以下结论本轮**未联网核实或未在目标平台实测**，实施前需要补：

1. **真实 RDP 服务器的 EGFX/AVC 行为**：Windows 10/11、Server 2012R2/2016/2019/2022、Win7 SP1 + KB2984972 是否在宣告 EGFX 后选择 RemoteFX Progressive/AVC420/AVC444；不同 Windows 版本/GPU/策略的差异。需真机抓包 + `RDPGFX` 日志。
2. **EGFX 在 Deactivate-All 重激活后的状态**：`GraphicsPipelineClient` 是否能在 `ActiveStage::reactivate` 后继续工作；是否需要重建 DVC/请求协议重置。
3. **Win7 + EGFX**：DVC 创建是否被拒绝、是否影响 legacy 位图；需要真机验证。
4. **macOS VideoToolbox**：`VTDecompressionSession` 对 AVC444 两路 4:2:0 的顺序/输出格式；`CVPixelBuffer` 的 IOSurface 共享；macOS 10.15 兼容性。
5. **Linux VA-API**：Intel/AMD/NVIDIA 的 H.264 4:2:0 支持、DMA-BUF 导出、Wayland/X11 差异；WebKitGTK WebGL 表现。
6. **WebView 性能**：WebView2/WKWebView/WebKitGTK 的 `texSubImage2D`、`drawImage(VideoFrame)`、`putImageData` 实际耗时；Node 基准只代表量级。
7. **WebCodecs H.264**：WebView2/Edge 版本、Windows N 版、企业策略、`VideoFrame` → WebGL 的实际路径；AVC444 的 YUV 平面获取（`copyTo`）是否可行。
8. **FFmpeg 构建/许可**：LGPL 最小构建的 configure 选项、Windows MSVC 构建、macOS 公证、Linux 发行版兼容；需实际打包验证。
9. **OpenH264 构建/分发**：`openh264-bundled` 在 Windows 需要 C++/nasm 工具链；`openh264-libloading` 需要 Cisco DLL 及哈希校验；两者都未在本轮验证。
10. **硬件解码器质量**：不同 GPU 驱动对 H.264 4:2:0 的错误隐藏/颜色矩阵；AVC444 两路解码的时间戳/顺序。
11. **VNC H.264 服务器覆盖率**：除 PiKVM/BliKVM、KasmVNC 外，哪些企业 VNC 服务器会发 encoding 50 或 KasmVNC 伪编码；需要用户环境采样。
12. **Tauri Channel 在 WebView2/WKWebView/WebKitGTK 的 raw 路径**：本机只读了 2.12.6 源码；未在三平台实测大帧吞吐/内存。
13. **原生子窗口方案**：Windows WebView2 子窗口 z-order、macOS WKWebView 子视图、WebKitGTK 合成器；未做原型。

### D. 参考链接

- IronRDP 仓库/文档：<https://github.com/Devolutions/IronRDP>
- `ironrdp-egfx` 0.5 docs：<https://docs.rs/ironrdp-egfx/0.5.0/>
- `ironrdp-session` 0.13 docs：<https://docs.rs/ironrdp-session/0.13.0/>
- MS-RDPEGFX：<https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/>
- MS-RDPBCGR：<https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/>
- RFC 6143（RFB）：<https://www.rfc-editor.org/rfc/rfc6143>
- TigerVNC `encodings.h`：<https://github.com/TigerVNC/tigervnc/blob/v1.16.2/common/rfb/encodings.h>
- TigerVNC H.264 解码器：<https://github.com/TigerVNC/tigervnc/blob/v1.16.2/common/rfb/H264Decoder.cxx>
- noVNC H.264/WebCodecs：<https://github.com/novnc/noVNC/blob/master/core/decoders/h264.js>
- KasmVNC 视频流模式：<https://docs.kasmvnc.com/docs/video_streaming_mode>
- RealVNC SDK 编码枚举：<https://www.realvnc.com/en/developer/docs/latest/api/python/Server-Encoding.html>
- Tauri 2 IPC Channel：<https://v2.tauri.app/develop/calling-rust/#channels>
- Tauri `ipc::Response`：<https://docs.rs/tauri/2.12.6/tauri/ipc/struct.Response.html>
- FFmpeg hwaccel 总览：<https://trac.ffmpeg.org/wiki/HWAccelIntro>
- Microsoft D3D11 video decoding：<https://learn.microsoft.com/en-us/windows/win32/direct3d11/direct3d-11-video-decoders>
- VideoToolbox：<https://developer.apple.com/documentation/videotoolbox>
- VA-API：<https://github.com/intel/libva>
- WebGL2 `UNPACK_ROW_LENGTH`：<https://registry.khronos.org/webgl/specs/latest/2.0/>
- WebCodecs：<https://w3c.github.io/webcodecs/>

### E. 待用户决策

1. **FFmpeg 动态库是否可接受？** 若可接受，P1 用 FFmpeg D3D11VA 最快；若不可，P1 用 Media Foundation（Windows）并接受更多平台代码。
2. **画质偏好**：AVC420（硬件友好、4:2:0、文本边缘有色度溢出）vs AVC444（两路解码、清晰、CPU 重组成本高）vs RemoteFX（CPU、文本好、无硬解）。默认建议 `auto`，由服务端选择；设置页给“优先清晰/优先流畅”。
3. **是否接受 WebCodecs 方案？** Windows WebView2 可行，macOS 10.15 不可用；需要改 IronRDP 的 AVC 转发路径。若接受，可显著降低 Rust 侧硬解依赖。
4. **是否接受原生子窗口（P3）？** 零拷贝的唯一现实路径，但 z-order/输入/DPI/多平台维护成本高；建议默认不做，只在 4K60 需求出现时做。
5. **OpenH264 专利路径**：Cisco 预编译二进制（有专利许可）还是源码构建（需法务确认）？这决定 P0/P1 软件兜底的分发方式。
6. **目标会话规格**：主流 1080p30 还是需要 4K60/多会话？这决定 P1 硬解的优先级和 GPU 资源限制。

---

## 9. 实施检查清单（给下一个执行者）

- [x] 先跑 `scripts/research/` 三个基准，记录本机基线（数据见 §1.3 / §5.2）。
- [x] 读 `vendor/ironrdp-session/src/active_stage.rs` 的 `drain_graphics_pipeline` 和 `composite_graphics_pipeline`，确认 EGFX 输出路径。
- [x] 在 `jsh-rdp` 加 `ironrdp-dvc`/`ironrdp-egfx`/`ironrdp-displaycontrol` 依赖，先接 no-op handler + 无 H.264。
- [x] 开 `support_dyn_vc_gfx_protocol=true`（`JSH_RDP_EGFX=0` 可回退）；Win7 真机确认不回归。
- [ ] Win10/11 真机确认 DVC 建立、RemoteFX Progressive/ClearCodec 画面正确（本机无该目标）。
- [x] 修 `try_emit_frame` 紧排 + `fb_width/fb_height`；重激活后补全帧。
- [x] 加二进制 Channel，前端 WebGL1；先用 RAW/RemoteFX 验证（WebGL 真机显示待用户确认）。
- [x] `H264Decoder` 适配器 + `jsh-gfx` 双路径管线（能力协商/失败降级/统计）；AVC444 默认不宣告。
- [ ] 用真实解码组件验证 AVC420/444 画面（需 FFmpeg 开发库或 OpenH264，本机无）。
- [x] FFmpeg 组件 shim（C ABI + stub 可编译）、运行时加载/哈希校验、LGPL 构建脚本与许可文档。
- [ ] 产出并签名真实 FFmpeg DLL，做 Windows 硬解 spike，按 §5 指标决定是否进入产品化。
- [x] 每个阶段保留 `JSH_RDP_EGFX`/`JSH_GFX_TRANSPORT`/`JSH_RDP_AVC`/`JSH_GFX_FORCE_HW` 回滚开关。

---

> 本文只做设计与调研，未修改产品主链路；基准脚本在 `scripts/research/`，可独立运行。所有“实测”数字均来自本机合成内容，真实环境需按 §5/§C 复测。
