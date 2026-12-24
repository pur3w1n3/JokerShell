# 继续用 WebView2，还是迁移 Slint？第二轮验证

2026-12-21 · Windows 11 实机。延续[首轮迁移研究](08-slint-migration-study.md)，不改变[技术决策](00-DECISION.md)。

**建议保留 Tauri + React + xterm.js，优先在当前界面做局部优化。** 单独给终端保留一个 WebView2，仍要付出浏览器运行时的基础开销。要真正消除这笔开销，可以评估新发现的 `slint-term`，但它仍是预览版。此次只在测试宿主里切换样式和参数，产品没有改版。

## 1. WebView2 能减到什么程度

WebView2 公开接口提供浏览器控件和运行环境。微软支持 Evergreen 与 Fixed Version 两种运行时分发方式，未提供通过勾选 DOM、V8、排版或合成模块来裁剪引擎的发行方案。Fixed Version 用于锁定版本。现有窗口的标签共用一张页面，可避免为每个终端都创建控件。独立窗口可按数据隔离要求评估复用环境与用户数据目录；即使共享环境，渲染进程数也由运行时决定。

真实 WebView2 环境中，下表为进程树私有提交量相对 WinForms 空宿主的增量，单位 MiB。空页保留测试脚本；裸终端为 xterm.js 5.5.0、100×30、短横幅。后三行使用当前生产前端和本地预览数据，按首页 → 1 → 5 个标签依次测量。每次取样包含宿主均为 7 个进程。

| 场景 | 第 1 轮 | 第 2 轮 | 第 3 轮 | 中位数 |
|---|---:|---:|---:|---:|
| 空 HTML | 125.9 | 128.3 | 127.4 | 127.4 |
| 仅 xterm.js | 152.2 | 152.1 | 151.4 | 152.1 |
| 当前连接首页 | 249.2 | 182.6 | 196.7 | 196.7 |
| 工作区 1 个终端 | 252.2 | 214.3 | 227.0 | 227.0 |
| 工作区 5 个终端 | 282.1 | 243.1 | 255.0 | 255.0 |

空页已占裸终端中位数约 84%。裸终端和完整单终端工作区相差约 74.9 MiB；混合架构还需要加载 Slint 窗口、控件和字体。两个场景功能差别较大，不能把差额算作迁移净收益。第一轮首页波动明显，另三轮空闲对照的首页为 194.6 / 192.1 / 180.5 MiB。

**官方低内存接口。** 5 标签后将 `MemoryUsageTargetLevel` 设为 `Low`，约 2.75 秒后复测，三轮私有提交量分别减少 12.8 / 2.8 / 2.9 MiB；等时等待对照为 1.0 / 1.7 / 1.4 MiB。进程树工作集总和减少的中位数分别为 102.9 和 1.6 MiB。工作集可能重复统计共享页，缓存逐出或换页还会造成恢复成本，不能宣称释放了 103 MiB 私有内存。仅建议在整个窗口长期不活跃时再验证 Low。`TrySuspendAsync` 会暂停脚本，不能直接用于仍在接收输出的同页后台标签。

**标签切换。** 普通空闲对照组 60 次切换，点击到目标终端有宽度后下一次 `requestAnimationFrame` 的 P50 / P95 为 10.65 / 12.9 ms；从 Low 调回 Normal 的组为 10.5 / 14.1 ms。包含每轮 20 次切换，无法单独评估恢复首帧。测量结束于浏览器回调，未测屏幕呈现、输入回显或远端延迟。

## 2. 哪些视觉效果值得保留

[设置窗口](../ui/src/components/SettingsDialog.tsx)同时叠加全屏遮罩、背景模糊、透明度渐入及面板缩放。[当前 CSS](../ui/src/index.css) 中遮罩动画 160 ms，面板动画 200 ms。沿用原页面，注入临时样式逐项对比。三轮，每轮按正序和逆序测试四种样式，每组开关 6 次。CPU 列为 6 个分组均值的中位数，包含宿主和子进程的累计 CPU 时间，可并行消耗多个核心。最后一列为每种样式 36 次点击至关闭按钮出现后下一次动画帧回调的 P95。

| 样式 | 每次开关 CPU，ms | 首次响应代理指标 P95，ms |
|---|---:|---:|
| 当前样式 | 235.7 | 18.2 |
| 只停遮罩和面板入场动画，保留模糊 | 96.4 | 19.4 |
| 只去模糊，保留入场动画 | 255.2 | 19.3 |
| 同时去掉两项 | 80.7 | 18.7 |

保留玻璃效果、关闭入场动画，开关过程 CPU 时间约少 59%。仅去模糊未见收益。各组首次响应没有相应缩短。渲染节奏、显示器刷新率和测试顺序都会影响回调时间。该结果支持在低配置环境优先简化大面积动效，保留主题、排版、阴影和模糊，不足以承诺全应用提速。当前系统减少动态效果的 CSS 还会移除模糊及部分阴影，范围更大。

**视觉核对。** 同一宿主分别打开默认和仅停入场动画的「外观与主题」，等待字体就绪再等 700 ms，以 WebView2 CapturePreview 抓取。单对截图 1206×720，共 868,320 个像素，3 个像素有差异，RGB 各通道最大绝对差均为 1（0–255）。该结论仅适用于这张深色静态页面，打开时会失去约 0.2 秒的渐入与缩放。

## 3. 终端的两项独立测试

**回滚行数。** [工作区](../ui/src/components/Workspace.tsx)让标签常驻，隐藏标签仍保留历史。用裸 xterm.js 建 5 个 100×30 终端，1 个可见，4 个隐藏。各写入相同的 6000 行带中文和 ANSI 颜色的日志，等待 `write` 回调、验证实际缓冲行数，约 950 ms 后采样。表中为本轮写入后的私有提交量减去写入前的值，包含解析阶段可能尚未回收的临时内存。

| 每个终端回滚上限 | 3 轮写入增量，MiB | 中位数 |
|---|---|---:|
| 5000 行（当前默认） | 80.3 / 78.1 / 84.0 | 80.3 |
| 1000 行 | 42.4 / 41.9 / 41.8 | 41.9 |

两组中位数差 38.4 MiB。适合在内存小、经常刷日志的设备上使用已有的「设置 → 终端 → 回滚行数」。代价是每个终端少保留 4000 行，查找范围同步缩短。空闲短会话不应预期同等收益。此处未启动 Rust 端的网格和会话服务。

**输出解码。** [后端](../app/src/bridge.rs)已按 16 ms 合批、空闲后首包可立即发出；[前端](../ui/src/lib/bridge.ts)使用 `atob` 后逐字节复制。用标准 Base64 数据，在相同 WebView2 里将该实现与 `Uint8Array.fromBase64` 比较，每轮按原实现、原生、原生、原实现交替，各取 3 轮共 6 组均值的中位数。

| 解码后字节数 | 当前实现，微秒/次 | 原生 API，微秒/次 |
|---|---:|---:|
| 64 B | 0.278 | 0.411 |
| 4 KiB | 7.825 | 2.149 |
| 64 KiB | 158.985 | 39.649 |

大块数据存在优化空间，64 KiB 每块少约 0.12 ms，短包优势相反。改动时需检测浏览器支持并回退，验证跨包中文、ANSI、纯文本着色和多窗格一致性。仅测解码，未测 IPC、终端解析、布局和绘制。高速输出若有积压，更值得按 xterm `write` 回调记录待处理字节数，再决定是否对生产端做流量控制；不能丢弃隐藏标签的控制序列。

## 4. Slint 和 xterm.js 的兼容性

`Terminal.open(parent: HTMLElement)` 依赖有布局尺寸的 DOM 元素。Slint 本身不提供浏览器 DOM。`@xterm/headless` 可以在无界面环境维护终端状态，仍需 JS 运行环境与独立绘制、输入法、选择和剪贴板适配。

| 候选方案 | 已有能力 | 对 JokerShell 的判断 |
|---|---|---|
| Slint + WebView2 子窗口 | Slint 提供窗口句柄，Wry 可创建子 WebView，在其中继续运行 xterm.js | Windows 上有集成路径；要处理层叠、焦点、分屏及 DPI。仍需 WebView2，未实现混合原型。Wry 的该接口还存在 Wayland 限制 |
| [slint-term 0.1.0-alpha.3](https://docs.rs/crate/slint-term/0.1.0-alpha.3) | 可导入 `TerminalView`，基于 `alacritty_terminal 0.26`，有按行图像渲染、键盘、鼠标、IME、剪贴板与焦点接口 | **若要求完全去除 WebView2，优先验证这一项。** 可通过 `feed` 或 `external_channel` 对接原会话，避免另起 SSH 栈 |
| [alacritty_terminal](https://docs.rs/alacritty_terminal/) / [wezterm-term](https://github.com/wezterm/wezterm/tree/main/term) / [libghostty-vt](https://docs.rs/libghostty-vt/) | Rust 终端核心或 Rust 绑定，可处理终端状态和转义序列 | 仍需开发 Slint 显示层及交互，适合作为核心库备选 |
| [iced_term](https://docs.rs/iced_term/) / [egui_term](https://docs.rs/egui_term/) | 有现成的可视终端控件 | 各自依赖 Iced / egui；换用这些框架仍需改写当前 UI |

`slint-term` 本次核对到发布包源码和 API，未编译和实机接入。其清单要求 Rust 1.97，启用了 `renderer-femtovg` 与 `unstable-winit-030`。上轮 Skia CPU 卡片的结果不能外推到这个控件。上游称已测试 Windows x64，仍待实体微软拼音、跨屏 DPI、Linux CI 和长时间压力测试。还要验证搜索、复制粘贴、TUI 备用屏幕、中文宽字符及多分屏。控件为 MIT 或 Apache-2.0，字体、调色板和 Slint 运行时另有条款。发现该控件降低了从零实现的可能性；未核实关键能力前，保留上轮 Windows 27–49 人周的粗估。

## 5. 选型与实施顺序

1. **保留当前主界面与单窗口共享 WebView。** 低配置优先试只减少大弹窗入场动画，保留配色、排版和玻璃效果。回滚行数沿用现有配置，按历史需求选择。用相同机器验证首次打开、长时间运行和焦点恢复。
2. **按实际瓶颈优化。** [App.tsx](../ui/src/App.tsx) 静态引入设置与工作区，可试延迟加载设置并在空闲时预取，核对启动与首次打开两端耗时。高速输出先测积压再考虑二进制通道。后台窗口仅在会话连续性得到验证后考虑 Low。`app/src/main.rs` 已有 V8 老生代 256 MiB 参数，它不能限制整个进程树。微软不建议依赖生产浏览器参数，尤其不应以关闭安全功能换性能。
3. **满足条件再投入原生验证。** 若目标 VM 无法部署 WebView2，或实测换页卡顿且局部优化无效，再做 `slint-term` + Skia CPU 与现版的同机回放。按相同字号、回滚、1/5/10 个会话、中文输入与 1080p 远程画面测试，记录按键至呈现 P95、滚动掉帧、工作集、私有提交量与硬缺页。可沿用首轮建议门槛：P95 降低至少 20% 或解决真实换页卡顿，同时无中文、交互和画面回归。若唯一硬要求是无 WebView2，混合方案直接排除。

## 环境、复现与资料

Windows 11 物理机，24 逻辑处理器，约 64 GB RAM；WebView2 Runtime 159.0.4402.72，SDK 1.0.4402.50，WinForms x64，100% 缩放，1206×720；`ui/dist/assets/index-C32dIzRE.js`。独立本地宿主，未复刻 Tauri 的额外浏览器参数、后台轮询、Rust 事件或远端会话。每组 3 轮保留首次启动，奇偶轮反序。内存绝对值受缓存、驱动、窗口大小和 GC 时点影响。未在目标虚拟机上验证，未直接测量键入至屏幕的延迟。不同场景的节省量不能相加。

- [测试代码及复现说明](../scripts/research/webview/README.md) · [WebView2 进程模型](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/process-model) · [分发模式](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/distribution) · [性能与内存管理](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/performance) · [浏览器参数的适用范围](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/webview-features-flags)
- [xterm.js 显示接口](https://xtermjs.org/docs/api/terminal/classes/terminal/) · [无界面版本](https://github.com/xtermjs/xterm.js#nodejs-support) · [输出流控](https://xtermjs.org/docs/guides/flowcontrol/) · [Uint8Array.fromBase64](https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Uint8Array/fromBase64)
- [Slint 窗口](https://docs.rs/slint/latest/slint/struct.Window.html) · [Wry 子窗口](https://docs.rs/wry/latest/wry/struct.WebViewBuilder.html#method.build_as_child) · [slint-term 依赖](https://docs.rs/crate/slint-term/0.1.0-alpha.3/source/Cargo.toml) · [绘制实现](https://docs.rs/crate/slint-term/0.1.0-alpha.3/source/src/render.rs) · [终端绑定](https://docs.rs/slint-term/0.1.0-alpha.3/slint_term/struct.TerminalBinding.html) · [外部通道](https://docs.rs/slint-term-transport/0.1.0-alpha.3/slint_term_transport/fn.external_channel.html)
