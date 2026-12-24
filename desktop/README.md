# JokerShell 原生桌面预览（desktop/）

Rust + Slint 1.19.1（`backend-winit` + `renderer-skia-software`，Skia CPU）实现的独立原生桌面入口。
首页 / 工作区 / 设置弹窗沿用原视觉，数据与业务逻辑已接入真实共享服务 **`jsh-app-service`**（SQLite + 保险库 +
Local PTY + 事件总线）与 **`jsh-prefs`**（`native-preferences.json`）。

> 独立 `[workspace]`：不改根 `Cargo.toml`、`app/**`、`ui/**` 等其它目录；当前多窗格分屏仍只改 `desktop/**`
> （读取 `crates/jsh-prefs` 现有 `PaneTemplate/PaneLayoutPrefs` API 与 `ui/src/lib/paneTree.ts` 语义，未修改其它 crate）。
> 终端画布已接入 `jsh-terminal-view`（Slint 1.19.1 + `slint-term 0.1.0-alpha.3`）：
> `TerminalView` 真实渲染行列图、中文、颜色、光标、回滚、搜索高亮，输入/IME/Resize/主题/字号/历史上限连接到共享服务与 `jsh-pty`；
> RDP / VNC 会话已接入 `jsh-frame-view` 原生图形画布：真实远端帧经 `GfxHub` JGF1 二进制通道进入 `FrameSurface` CPU 合成，
> 以 Slint `Image`（`SharedPixelBuffer<Rgba8Pixel>`，`image-fit: contain`）显示，并接通鼠标/键盘/剪贴板/缩放/焦点路径；
> 连接中 / 失败 / 无帧状态显示对应提示。
> 工作区右侧「监控 / AI 助手 / 端口转发」与「设置 → AI 助手」均已接入真实服务：实时会话指标、
> AI 对话事件流（思考/流式 token/工具卡片/确认/停止/按会话隔离）、端口转发规则 + Agent 转发开关，
> 以及真实 `AppSettings.ai` 表单（供应商/端点/Key 掩码/模型/预设/Thinking/访问策略/自动工具/测试连接/获取模型）。
> 工作区支持原生两窗格分屏（左右 / 上下）：工具栏列/行按钮分屏、可拖动分隔条（20%–80%）、空窗格选择器
> （新建本地终端或移入其它已打开标签会话）、窗格标题状态与活动高亮、焦点/输入/搜索/几何/PTY 尺寸独立路由；
> 图形会话保持单窗格并明确禁用分屏；布局按 profile 模板保存到 `native-preferences.json`。

## 构建与运行

```powershell
# 依赖全部来自本机 cargo cache；target 目录放在临时目录，避免污染根 target
$target = "C:/Users/user/AppData/Local/Temp/opencode/jsh-desktop-target"
# Windows 上 rustc 命令行接近 32K 限制时（Cargo/rustc 卡顿），可设置 Cargo 内部参数文件开关后冷构建：
# $env:__CARGO_TEST_FORCE_ARGFILE = "1"
cargo build --release --offline --manifest-path desktop/Cargo.toml --target-dir $target
cargo test  --offline --manifest-path desktop/Cargo.toml --target-dir $target
cargo test  --release --offline --manifest-path desktop/Cargo.toml --target-dir $target

$exe = "$target/release/jokershell-desktop.exe"
& $exe                      # 交互运行（默认数据目录：<exe 同级>/data/，可用 JSH_DATA_DIR 覆盖）
& $exe --selftest           # 真实服务 + UI 回调 + 真实终端 + 合成图形帧自测（自动使用临时 demo 数据目录）
& $exe --help
```

> 本轮新增：图形帧合成自测不依赖真实 RDP/VNC 服务器（用 `Event::FrameUpdated` 合成帧走完整
> `AppService` 帧桥 → `GfxHub` → `GfxInbox` → `FrameSurface` → Slint `Image` 路径）；
> `--gfx-test-frame` 是仅用于测试/截图的显式钩子，正常启动/正式数据目录不会注入测试帧。

### 数据目录与模式

| 场景 | 数据目录 | 演示种子 |
|---|---|---|
| 交互运行（无 `--data-dir`，无 `JSH_DATA_DIR`） | `<exe 同级>/data/` | 否；仅在显式 `--seed-demo`/`--demo` 时向空库写入 3 条示例连接 |
| `--data-dir <path>` 或 `JSH_DATA_DIR` | 指定目录 | 仅显式 `--seed-demo`/`--demo` |
| `--selftest` / `--screenshot` 且无 `--data-dir` | `%TEMP%/jokershell-desktop-preview-<pid>-<ns>`（每次全新） | 自动写入同一套 demo 种子，绝不触碰真实 `data/` |
| `--screenshot` 显式 `--data-dir` | 指定目录 | 仅显式 `--seed-demo` |

- 交互默认数据目录首次启动时允许把旧版本 `%LOCALAPPDATA%` 应用数据迁移进新库；
  `--data-dir` 显式目录、demo/selftest/screenshot 临时目录不执行旧端数据拷贝。
- `--import-preferences <json>`：调用 `jsh_prefs::migrate_file_with_options` 将旧 WebView 偏好导出合并进
  `native-preferences.json`，在控制台打印接受 / 缺失 / 无效回退 / 丢弃 / 解释差异 / 合并报告，并继续启动；
  失败只告警并继续启动。

### 常用参数

| 参数 | 说明 |
|---|---|
| `--data-dir <path>` | 数据目录（SQLite `jokershell.db`、`vault.key`、`native-preferences.json`、`workspaces/`；默认 `JSH_DATA_DIR` 或 `<exe>/data`） |
| `--seed-demo` / `--demo` | 仅显式指定时向空库写入 3 条示例连接（`prod-web-01` / `win-dc01` / `Local Shell`），并初始化 demo 保险库（主口令 `jokershell-demo`，仅用于 demo/临时目录） |
| `--import-preferences <json>` | 导入旧端偏好 JSON（`jsh-prefs`），报告缺失/丢弃项后继续启动 |
| `--view <name>` | 启动视图：`home` / `workspace`（真实 Local Shell）/ `workspace-local` / `workspace-monitor` / `workspace-ai` / `workspace-forward` / `workspace-transfers`（真实 Local 复制任务预览）/ `workspace-split-horizontal` / `workspace-split-vertical` / `workspace-split` / `workspace-split-empty`（测试/截图用真实 Local 双窗格或空窗格选择器）/ `command-palette`（命令面板预览）/ `workspace-ssh` / `workspace-rdp` / `settings-appearance` / `settings-shortcuts` / `settings-terminal` / `settings-graphics` / `settings-ai` / `settings-mcp` / `settings-vault` / `settings-known-hosts` / `settings-audit` / `settings-cleanup` / `settings-about` / `editor` / `editor-file`（原生文件编辑器预览） |
| `--size <WxH>` | 初始逻辑尺寸（`1440x903` 或 `960x600`，小于最小值会被钳制） |
| `--scale <factor>` | 设置 `SLINT_SCALE_FACTOR`（验证 1 / 1.25 / 1.5 高 DPI 渲染） |
| `--theme <bg-id>` | 应用背景预设（`joker` / `tokyo` / `lightwarm` / `lightpaper` …，浅色切换时联动推荐强调色与终端主题；仅预览，不写库） |
| `--screenshot <path.png>` | 显示窗口 → 等待（工作区视图先等待真实会话就绪/输出/文件）→ `Window::take_snapshot()` 保存 PNG → 退出 |
| `--screenshot-delay <ms>` | 截图前等待毫秒数（默认 450） |
| `--gfx-test-frame` | 测试/截图钩子：通过真实服务 EventBus 向临时标签注入一张 1280×720 合成 RDP 帧（不连接真实远端、不写默认数据） |
| `--selftest` | 真实服务持久化 + Slint 回调 + 终端 + 合成图形帧 + 文件/编辑器/传输/SUDO + 监控/AI/转发 + 图形/MCP/安全设置/关于 + 两窗格分屏 + 原生文件对话框/命令面板/快捷键/关闭策略/托盘 自测，不进入交互事件循环 |
| `--list-views` / `--help` | 列出视图名 / 帮助 |

> `--view workspace*` 使用真实 Local Shell 会话（`prod-web-01` 示例 SSH 地址 `192.168.31.20` 在 demo 环境不可达）；
> `workspace-ssh` / `workspace-rdp` 会用真实服务尝试连接演示地址，不可达时显示「连接失败」状态与 Toast。
> `--view workspace-transfers` 仅用于预览：会在本次数据目录 `preview-transfer/` 生成 1 个真实 Local 复制任务
> （完成）与 1 个失败任务（目标目录不存在），不会写入默认交互数据目录之外的位置；
> `--view editor-file` 会在本次数据目录生成 `preview-notes.txt` 并用真实 `read_local_file` 打开原生编辑器。
> `--view workspace-split-horizontal` / `workspace-split-vertical` 会打开两个真实 Local Shell 会话并进入两窗格分屏
> （仅测试/截图钩子，正常启动不会自动分屏）；`workspace-split-empty` 打开主窗格 + 空窗格选择器用于预览；
> `--view command-palette` 在真实 Local 工作区上直接打开命令面板用于截图/预览（仅测试钩子）。

### 已生成截图（`desktop/screenshots/`，已用真实服务临时 demo 目录重拍）

- `workspace-graphics-test.png`：**合成帧测试截图**（`--gfx-test-frame` + 临时 demo 数据目录）：
  原生图形画布经真实服务 `EventBus(FrameUpdated)` → JGF1 → `FrameSurface` → Slint `Image` 显示 1280×720 合成测试桌面；
  标签/标题条/等待状态/输入区域均为正式 UI 路径，画面内容明确标有 `JOKERSHELL SYNTHETIC RDP FRAME 1280-720`，不是真实 RDP/VNC 服务器验收。
- `home.png`、`workspace.png`、`settings-appearance.png`、`settings-ai.png`、`settings-mcp.png`（1440×903，默认 Joker 主题；
  `settings-ai.png` / `settings-ai-1440x903.png` / `settings-ai-960x600.png` 为真实 AI 表单：供应商/Base URL/Key 掩码状态/
  模型/思考强度/提示词预设/系统提示/测试连接/访问控制与自动工具）
- 设置中心真实页面截图：`settings-graphics-1440x903.png`（分辨率/帧率/解码/RDP 共享目录安全确认）、
  `settings-mcp.png`（外部 MCP 列表/编辑器、内置 stdio 服务信息与当前 exe 的客户端 JSON、内置 HTTP 服务与 Token/审计）、
  `settings-vault-1440x903.png`（保险库状态 + 修改主口令 + 加密导出）、`settings-about-1440x903.png`（真实版本/构建信息/数据目录/更新说明）；
  另有 960×600 的 `settings-mcp-960x600.png`、`settings-graphics-960x600.png`、`settings-vault-960x600.png` 验证可滚动无溢出，
  以及 `settings-known-hosts-1440x903.png`、`settings-audit-1440x903.png`、`settings-cleanup-1440x903.png`。
- `workspace-monitor-1440x903.png` / `workspace-monitor-960x600.png`：真实 Local 会话指标（系统/主机/时区/运行时间、CPU 总量与
  每核占用、内存、磁盘读写/文件系统、网络；300px 面板内滚动，960×600 不溢出）
- `workspace-ai-1440x903.png` / `workspace-ai-960x600.png`：真实 AI 面板（未启用时显示引导到「设置 → AI 助手」、欢迎空态、
  快捷提问、单/多行输入与发送/停止/清空布局；会话消息与工具卡片支持思考折叠、风险色、pending-confirm 允许/拒绝与自动滚底）
- `workspace-forward-1440x903.png`：端口转发面板（Agent 转发切换卡片、SSH 未就绪说明与禁用表单、转发规则列表；
  demo SSH 不可达时真实显示「端口转发当前不可用」并禁用表单）
- `workspace-transfers-1440x903.png` / `workspace-transfers-960x600.png`：真实传输中心（local_copy 完成 + 失败任务、进度/大小/错误/重试/清除）
- `workspace-split-horizontal-1440x903.png` / `workspace-split-vertical-1440x903.png`：真实双 Local Shell 左右 / 上下分屏
  （两窗格各自真实输出、标题条协议/会话名/连接状态、活动窗格 2px 强调色边框、可拖动 20%–80% 分隔条；
  `--scale 1` 拍摄的 1440×903 像素）
- `workspace-split-960x600.png` / `workspace-split-horizontal-960x600.png`：最小尺寸 960×600 下垂直 / 水平双窗格布局可滚动区域/标题栏无溢出
- `workspace-split-empty-1440x903.png`：空窗格选择器（“此窗格为空”说明、“新建本地终端”按钮、已打开其它标签列表为空态）
- `command-palette-1440x903.png`：全局命令面板覆盖层（560px 居中搜索框、过滤后的命令列表、图标/分类/说明/快捷键提示、
  `Ctrl+K` 选中条高亮与底部 `↑↓ 选择 / Enter 执行 / Esc 关闭 / 36 项命令` 提示）；960×600 布局也已临时截图确认无溢出
- `editor-file-1440x903.png` / `editor-file-960x600.png`：原生文件编辑器（行号、等宽文本、已保存状态、取消/保存）
- `*-1440x903.png`：另含 `settings-terminal`、`settings-vault`（真实已解锁状态 + 锁定按钮）、`editor`（含密码字段）、
  `workspace-monitor`、`workspace-ai`、`settings-shortcuts`、`settings-about`
- `*-960x600.png`：最小尺寸下 `home` / `workspace` / `settings-appearance` / `settings-terminal` / `settings-ai` / `editor` / `workspace-monitor` / `workspace-ai` / `workspace-transfers` / `editor-file`
- `*-lightwarm-1440x903.png`、`settings-appearance-lightpaper-1440x903.png`、`home-tokyo-1440x903.png`：主题切换验收
- `home-1440x903-dpi150.png`、`workspace-1440x903-dpi150.png`：1.5 倍 DPI（2160×1350 物理像素）
- 首页变化：`Local Shell` 按真实服务分组为空（自定义分组 `生产环境` 计数为 2）；工作区文件面板显示真实 `@drives`
  盘符列表（如 `C:\ D:\ E:\`），终端区域由 `TerminalView` 渲染真实 Local Shell 输出（`cmd.exe` 中文横幅/提示符/颜色/光标）。
  另含 `workspace-1440x903-dpi125.png`（1.25 倍 DPI）及上述 1.5 倍 DPI 截图。
- 新增截图：`settings-mcp-editor-1440x903.png`（MCP 外部服务器新建表单与资源范围）、`settings-ai-models-1440x903.png`（模型列表回填）、`update-modal-1440x903.png`（在线更新弹框）、`activity-center-1440x903.png`（Toast 堆叠/撤销 + 活动中心）。
- 本轮新增截图：`workspace-term-picker-1440x903.png`（终端配色快选面板）、`editor-json-tree-1440x903.png`（JSON 可折叠树）、`editor-csv-table-1440x903.png`（CSV 真实表格网格）、`editor-markdown-1440x903.png`（Markdown 富预览）；以及 `workspace-local/ssh/rdp-1440x903.png`。
- 近期原生交互：连接编辑器「测试连接」异步结果与逐步日志、附加私钥/证书、跳板机链（手填/profileRef）与一次性 OTP；SSH 断联指数退避自动重连与内联错误横幅（重试/编辑连接/关闭/忽略）；RDP 自动剪贴板每秒轮询/去重/回声抑制、会话录像开关与 REC 状态条、标签 OS 图标与双击返回连接管理、系统拖入动态提示/本地与远端文件拖出/编辑器彩色词法高亮。

## 真实协议联调（WSL docker + RDP 虚拟机）

`--selftest` 在设置 `JSH_IT=1` 时会追加真实协议阶段（未设置时完全跳过，离线计数不变）：

```powershell
wsl -e bash desktop/tests/lab/build.sh   # 启动 SSH/FTP/SMB/VNC 测试容器（仅 127.0.0.1）
$env:JSH_IT='1'
$env:JSH_IT_SSH='127.0.0.1:2222'; $env:JSH_IT_SSH_USER='tester'; $env:JSH_IT_SSH_PASS='testpass'
$env:JSH_IT_FTP='127.0.0.1:2121'; $env:JSH_IT_FTP_USER='tester'; $env:JSH_IT_FTP_PASS='testpass'
$env:JSH_IT_SMB='127.0.0.1:1445'; $env:JSH_IT_SMB_USER='tester'; $env:JSH_IT_SMB_PASS='testpass'; $env:JSH_IT_SMB_SHARE='jsh'
$env:JSH_IT_VNC='127.0.0.1:5903'; $env:JSH_IT_VNC_PASS='vncpass'
$env:JSH_IT_RDP='192.168.90.139:3389'; $env:JSH_IT_RDP_USER='administrator'; $env:JSH_IT_RDP_PASS='123456'
jokershell-desktop.exe --selftest
```

覆盖内容：

- **SSH/SFTP**：真实连接、SFTP 读远端文件、写文件并读回、终端命令回显、SUDO 密码提权、
  服务端审计面对话框（真实查询 + 注释 `pam_lastlog` + 回滚，两段式确认）、目录压缩上传/下载。
- **FTP**：真实列目录、读文件、写文件、回读一致、删除、目录递归上传/下载。
- **SMB**：真实连接指定共享、列目录、读文件、写文件、回读、目录递归上传/下载；
  `JSH_IT_SMB_RAM=host:445` 时对真实 Windows 目标做受限管理员状态只读查询。
- **VNC**：真实帧到达 + 键盘输入事件。
- **RDP**：真实 Windows 虚拟机（`192.168.90.139`），真实帧到达 + 键盘输入事件。
- **LLM**：设置 `JSH_IT_OLLAMA=http://127.0.0.1:11434` 与 `JSH_IT_OLLAMA_MODEL=qwen2.5:0.5b` 时，用真实本地 Ollama（OpenAI 兼容端点）验证测试连接与 AI 提示词流式响应；再加 `JSH_IT_AI_TOOLS=1` 会以 `--mcp-server` stdio 模式启动自身作为 MCP 服务，验证模型真实调用 `list_sessions` 工具。云端厂商需要用户自备 API Key。
- **在线更新**：设置 `JSH_IT_UPDATE=1`、`JSH_UPDATE_REPO=pur3w1n3/JokerShell` 与 `HTTPS_PROXY=http://127.0.0.1:7890` 时，真实查询 GitHub Release、下载当前平台 NSIS 安装包并用官方 `SHA256SUMS.txt` 校验 SHA-256；不执行安装。

容器构建脚本与 Dockerfile 在 `desktop/tests/lab/`；这些是隔离的一次性测试容器，凭据仅用于本地自动化。
设置 `JSH_IT_REPORT=<文件>` 可把每项真实联调结果追加写入 UTF-8 报告文件。
真实 Windows 剪贴板往返测试默认跳过（当前自动化会话的剪贴板被其它进程占用，`OpenClipboard` 返回 ACCESS_DENIED）；在交互式桌面设 `JSH_IT_CLIPBOARD=1` 可启用。

最近一次真实联调报告（全部通过）：

```
SSH 127.0.0.1:2222 user=tester sftp-read/write/echo sudo audit-dialog compressed-up/down OK
FTP 127.0.0.1:2121 user=tester list/read/write/readback/remove dir-up/down OK
SMB 127.0.0.1:1445 share=jsh list/read/write/readback OK
SMB-RAM 192.168.90.139:445 user=administrator share=C$ status=Enabled label=已启用
CLIPBOARD skipped (env JSH_IT_CLIPBOARD not set)
VNC 127.0.0.1:5903 frame+keyinput OK
RDP 192.168.90.139:3389 user=administrator frame+keyinput OK
LLM ollama http://127.0.0.1:11434/v1 model=qwen2.5:0.5b test-reply-bytes=102 prompt-reply-bytes=83 tool=list_sessions status=success result-bytes=147
UPDATE github JokerShell-windows-x86_64-setup.exe bytes=6537378 sha256=verified
```

## 文件结构

```
desktop/
├─ Cargo.toml / Cargo.lock / build.rs（Windows 目标新增 offlines 缓存的 `windows-sys 0.59` 依赖用于原始 Win32 托盘 API）
├─ src/
│  ├─ main.rs        入口、CLI、数据目录策略、Winit + Skia CPU 选择、截图/自检/关闭流程、OS 窗口关闭策略回调
│  ├─ backend.rs     AppService 封装：tokio runtime、事件泵 + 有界队列、映射、demo 种子、偏好读写/导入
│  ├─ app.rs         UI 控制器：回调接线、会话/设置草稿状态、Theme 全局应用、事件消费与 Slint 投影（监控/AI/转发/分屏/命令面板/关闭策略）
│  ├─ file_dialog.rs 原生文件/保存/文件夹对话框（Win32 comdlg32/shell32/ole32 原始 FFI；macOS osascript；Linux zenity/kdialog；测试可注入 fake picker）
│  ├─ tray.rs        Windows 系统托盘（独立线程隐藏 Win32 消息窗口 + Shell_NotifyIconW，双击显示/右键菜单显示或退出，事件经原子标志回 UI 泵）
│  ├─ terminal.rs    每会话 TerminalSession 管理：两窗格槽位绑定/焦点/输入/Resize 去重/独立搜索/剪贴板/历史设置/逐窗格 DPI fit/归档诊断/宿主全局快捷键
│  ├─ graphics.rs    每会话 FrameSurface 管理：GfxInbox/GfxFrameSink 有界队列、JGF1 合成、Slint Image、输入/剪贴板/焦点/几何、合成测试帧
│  ├─ model.rs       纯 Rust 首页模型（连接/分组/筛选/排序），由服务快照填充 + 单元测试
│  ├─ presets.rs     16 套背景 / 20 个强调色 / 28 套终端主题 / 6 个快捷套装 + Settings 默认值
│  └─ selftest.rs    `--selftest` 真实服务持久化 + UI 回调 + 终端 + 合成图形帧 + 文件/编辑器/传输/SUDO + 监控/AI/转发 + 图形/MCP/安全设置 + 分屏 + 文件对话框/命令面板/关闭策略断言
├─ ui/
│  ├─ app.slint      根窗口（1440×903、min 960×600、no-frame、resize-border-width 5px）与全局状态/回调
│  ├─ theme.slint    `global Theme`：颜色/字号缩放/密度/终端配色 + 纯函数协议图标与颜色
│  ├─ types.slint    Rust ↔ Slint 传输结构（ListRow/GroupItem/TabItem(含状态)/PaneChoice/CommandItem/FileRow/TermLine/TransferRow/MetricsView/AiItemRow/ForwardRow/AiFormView/…）
│  └─ components/
│     ├─ icon.slint           矢量 Icon（24×24 SVG path）、LogoMark、BrandBadge
│     ├─ title_bar.slint      36px 自绘标题栏（WindowMoveArea 原生拖拽 + 最小化/最大化/关闭）
│     ├─ home.slint           首页（分组栏/搜索/排序/密度/协议 tabs/卡片/更多菜单含工作区列表/底部栏）
│     ├─ workspace.slint      工作区（活动栏 + 标签状态圆点 + 文件面板工具栏/路径/过滤/列表/传输中心 + 单/双窗格终端布局 + 分隔条/空窗格选择器 + 右侧监控/AI/端口转发面板 + Agent 转发）
│     ├─ terminal_host.slint  终端宿主：28px 标题条（分屏时显示协议/会话名/连接状态/活动高亮/关闭按钮）+ slint-term TerminalView + 紧凑搜索条；连接中/失败占位；RDP/VNC 图形画布（Image + FocusScope/TouchArea 输入）
│     ├─ command_palette.slint 全局命令面板覆盖层（遮罩、560px 面板、搜索输入、过滤列表/空结果/快捷键提示、底部计数与操作提示）
│     ├─ settings.slint       设置弹窗（尺寸来自 native-preferences，外观页/终端页 + 保险库状态 + AI/图形/MCP/安全/关于表单接线）
│     ├─ settings_pages.slint 其它设置页：AI 助手、图形远程、MCP 服务、凭证保险库（含改口令/导出）、known_hosts、审计日志、会话清理、关于与更新（含关闭策略选择/旧版偏好导入）
│     ├─ dialogs.slint        新建/编辑连接（密码、RDP 域、按协议限制认证方式）、FileEditorDialog、输入弹框、确认弹框（支持可选第三按钮用于关闭策略）
│     └─ primitives.slint     Chip / CheckRow / TextField（支持密码遮罩与焦点回调）/ TextArea / FakeInput
└─ screenshots/
```

## 架构：真实共享服务集成

### 线程与事件模型（`backend.rs` + `app.rs`）

- `Backend::start(BackendOptions { data_dir, init_logging, seed_demo, migrate_legacy_app_data })`：
  - 创建 tokio 多线程 runtime 并保存在 `Backend` 中保持存活；
  - 用 `ServiceOptions` 打开 `AppService`（`ensure_default_local_profile = true`、`respond_to_dsr = false`、
    `start_mcp_http = true`（默认关闭设置不会监听；启用后启动时自动恢复）、凭证后端默认 `Auto(vault)`），调用 `start_with_handle(&handle)`；
  - 启动事件泵任务订阅 `service.subscribe_events()`，把 `jsh_protocol::Event` 映射为 `UiEvent` 压入
    `Arc<Mutex<VecDeque<UiEvent>>>`（上限 16384，连续 `TerminalOutput` 合并，溢出丢最旧）。
  - `SessionReady` 事件不带 `profile_id`：事件泵同步查询 `service.runtime().sessions_snapshot()`，按 `session_id`
    找到 `Session.profile_id` 填入 `UiEvent::SessionReady { session_id, profile_id }`。
- 异步操作（`connect` / `new_local_session` / `close_session` / `set_active_session` / `list_dir` / 保险库
  Argon2 操作使用 `spawn_blocking`）只在 tokio 侧执行，结果以 `UiEvent::{ConnectDone, VaultDone, Error, DirListing, …}`
  回到队列，不直接触碰 Slint。
- UI 线程：交互模式启动 20 ms `slint::Timer` 调用 `app::process_backend_events()` 消费队列；`--selftest` /
  `--screenshot` 在等待循环中手动泵事件（`wait_for_view_ready`）。事件处理函数可无事件循环同步调用。
- 退出：`app::shutdown_app` 刷新未落盘的偏好 → `Backend::shutdown` 逐个 `close_session`（700 ms 超时）→
  `service.shutdown()` → runtime `shutdown_timeout(400ms)`；`Drop` 兜底。`on_win_close` / 窗口关闭请求 / 截图结束
  均走同一关闭路径。

### 首页（真实服务 CRUD + 偏好）

- 连接列表：`service.list_profiles()` → `backend::connection_from_profile`（`ProfileDto` → `Connection`，含
  service id、协议、解析后的 host/port、认证方式、额外私钥数、分组、域、OS、收藏、最近使用）。
- 收藏：`toggle_fav`；连接更新后 `mark_profile_used` 记录最近使用。新建/编辑/删除均调用
  `create_profile` / `update_profile` / `delete_profile`；`ProfileDto` 无 fav 参数，编辑后按差异补调 `toggle_fav`。
- 编辑器：密码输入（`TextField` 密码遮罩，不回填旧密码；编辑留空保存保留原凭证，输入新密码则替换凭证）；
  RDP 域字段（仅 RDP 显示）；认证方式按协议限制：SSH = 密码 / Agent，RDP/SMB = 密码 / NT hash，其余仅密码；
  旧私钥连接编辑时显示「当前凭证：密钥×N」提示。空主机 / 非法端口 / 新建缺密码等内联校验。
- 分组：侧栏分组来自 `native-preferences.json` 的 `groups` 与 `service.list_groups()` 经
  `jsh_prefs::combine_groups` 合并；`group_sel` / `density` / `file_panel_width` / `settings_dialog_size` 在启动时
  读取并校验（无效自定义分组回退 `all`；宽度 220–640；弹窗尺寸 `clamp_dialog_size`）。
  新建/重命名/删除分组持久化到 `native-preferences.json`（原子写），重命名/删除同时用 `set_profile_group`
  同步成员连接；连接卡片上的分组按钮也可设置/清除分组（`set_profile_group`）。
- 「更多」菜单：导出连接 JSON 写 `<data_dir>/export/jokershell-profiles-<unix>.json`（不含明文密码）；
  导入连接（输入 JSON 路径 → `service.import_profiles(..., "merge")`）；保存工作区
  （`service.save_workspace` 写 `<data_dir>/workspaces/<name>.json`）；工作区列表（`list_workspaces`）可点击加载
  （`service.load_workspace`）。
- 偏好写入：分组选择（`group_sel`）与密度即时保存；文件面板宽度拖拽/调整后 300 ms 防抖保存并在事件泵/退出时刷盘。

### 会话生命周期与工作区

- 点击连接或 `+`：立即创建本地标签（`state = 0` 连接中）并切到工作区；异步调用 `service.connect(profile_id)`
  或 `service.new_local_session()`。
- `SessionReady` 到达后按 `profile_id` 匹配待绑定的「连接中」标签（本地会话按 LOCAL 协议兜底），绑定真实 `sid`、
  状态置为就绪（`state = 1`），同步 `set_active_session` 并初始化文件面板；`SessionStateChanged` 更新状态：
  `failed` → 失败并 Toast，`disconnected` → 已断开并 Toast（等价 Web 端 `session:closed`）；`ConnectDone` 失败
  标记对应标签失败并显示错误。已关闭标签的迟到 `SessionReady` 通过 `cancelled_pending` 自动 `close_session` 回收。
- `TerminalOutput` 按 `session_id` 进入对应 `TerminalSession`（`slint-term-core` 字节流解析，后台标签 detach 后继续
  feed 保持解析状态）；`SessionReady` 前到达的原始字节完整暂存在 `orphan_output`，就绪后按序回放。保留 64 KiB 尾部
  仅用于旧占位状态检查；活动视图每次 UI 泵只为当前绑定刷新一次行图，输入/焦点/滚动/主题变化即时刷新。
- 关闭标签时先 `TerminalSession::detach()` 释放行图并移除会话，再调用 `close_session`（3 s 超时）；关闭最后一个标签返回首页。
- 终端架构（`terminal.rs`）：
  - 每个真实 `sid` 一个 `TerminalSession`（`new_with_binding` 由 UI 线程按设置创建；活动标签的可见窗格（单窗格 1 个/分屏 2 个）attach，隐藏标签与空窗格 detach）。
  - 单窗格 `term-pointer/motion/wheel/scroll-to/focus-changed/geometry` 与 `term-search-changed/next/prev/close/open-request`
    从 `AppWindow` 透传到 `TerminalHost`；分屏槽位另走 `pane-pointer/pane-motion/pane-wheel/pane-scroll-to/pane-focus-changed/pane-geometry/
    pane-search-*`（带 0/1 窗格参数），搜索条支持 Ctrl+F、输入计数 `n/m`、上一个/下一个、关闭、活动/全部高亮，
    归档命中显示「归档」提示。
  - 剪贴板通过 `DesktopClipboard`（`jsh-clipboard::read_text/write_text`，失败回退 `MemoryClipboard`）注入每个会话；
    拖选/复制粘贴/括号粘贴由控件与快捷键处理。
  - 键盘/IME 通过 `slint_term::install_window_input_with_host` 动态路由到当前焦点窗格的活动绑定；搜索输入/弹窗/设置打开时
    禁用终端焦点；Ctrl+F、Esc、Ctrl+0 由宿主钩子先行处理。视图几何通过 `term-geometry`（单窗格）/ `pane-geometry`（槽位 0/1）
    回调获得并用于逐窗格 `fit(width,height,scale)` 与焦点窗格 IME 定位；窗口 DPI 变化由 UI 泵检测并重新 fit 全部槽位。
  - 设置预览/取消/保存/重置/主题预设同步更新所有会话的终端主题、字号、字体、历史上限；`history_limit` 100–100000
    行全部由 vendored `vendor/slint-term-core` 原生滚动渲染（`Terminal::new_with_history` / `set_scrolling_history`），
    `HistoryPool` 字节预算按设置裁剪，不再降级到宿主归档。
- **多窗格分屏（两窗格，`app.rs` + `terminal.rs` + `workspace.slint` + `terminal_host.slint`）**：
  - **数据结构**：顶级标签 `Session.split: Option<SplitState { secondary_sid, direction, ratio, active_pane }>`；
    第二窗格绑定的 `Session` 仍保留在 `Inner::sessions` 中并标记 `pane_secondary = true`，因此服务事件匹配
    （`SessionReady`/`TerminalOutput`/`SessionState`/文件面板初始化）、`TerminalSession` 唯一拥有关系和
    `close_session` 清理全部复用现有单会话路径；标签条/`session_count` 只统计 `!pane_secondary` 的顶层标签。
    当前原生实现严格支持**两窗格**（非递归）。
  - **Slint 结构**：`AppWindow`/`WorkspacePage` 新增 `split-open/split-direction/split-ratio/active-pane/pane2-empty/
    pane2-name/pane2-protocol/pane2-user-host/pane2-state/pane2-lines/.../pane-choices` 与第二套 `term2-*` 属性；
    `WorkspacePage` 使用 `if !split-open` 单实例与 `if split-open` 双实例显式切换（不依赖 `visible:false` 占位），
    按 `split-direction`（0 左右列 / 1 上下行）与 `split-ratio` 计算两个容器和 8px 分隔条几何，分隔条 `TouchArea`
    拖动时增量更新比例并夹紧在 20%–80%，回调 `pane-ratio-changed` 与 Rust 状态同步并写入偏好。
  - **空窗格与生命周期**：点击工具栏列/行按钮创建空第二窗格（默认 50%，主窗格保持焦点）；空窗格显示“此窗格为空”选择器，
    可调用 `spawn_new_local` 新建真实本地终端（绑定第二窗格）或列出其它顶层标签会话并通过 `pane-empty-move` 移入
    （源标签从标签条消失/合并，`pane_secondary=true`，不会出现同一 `TerminalSession` 双绑定）。含分屏的源标签与图形
    （RDP/VNC）会话明确禁用/拒绝并 Toast；图形页工具栏分屏按钮禁用、标题条 hover 说明“仅支持单窗格”。
    关闭第二窗格：空窗格直接移除；已连接窗格 `close_session` + 释放 `TerminalSession`，回到单窗格。
    关闭主窗格：已连接的第二窗格提升为顶层主窗格（旧主窗格 `close_session`）；若第二窗格为空则关闭整个标签。
    关闭整个标签：同时关闭主/第二窗格两个会话并释放各自终端，已移出的会话不会误关。
  - **焦点/输入/搜索**：活动窗格槽位 0/1 决定 `active_pane_index()` / `visible_pane_indices()`；`term-focus-request` 与
    `term2-focus-request` 分槽递增，Slint 点击窗格标题/终端/空窗格经 `pane-pointer`/`pane-focus`/`pane-focus-changed`
    切换焦点；`active_binding()` 只返回焦点窗格绑定，后台标签/另一窗格失焦后再聚焦，设置/弹窗/右侧面板输入聚焦时
    返回 `None` 不抢键。`spawn_set_active` 跟随焦点窗格 `service.set_active_session`。每个 `TerminalSession` 保留
    独立 core/独立搜索状态（`TerminalManager.searches` 按 session id 分开；切换焦点关闭旧窗格高亮并清空其搜索，
    新窗格拥有自己的 query/count/highlight）；Ctrl+F / Esc / 搜索按钮作用于焦点窗格，终端主题/字号/字体/回滚设置
    预览、取消、保存对全部会话/窗格生效。
  - **几何/DPI/IME**：`pane-geometry(slot, w, h, x, y)` 分离两槽位几何；`TerminalManager` 每槽位缓存 `FitStamp`
    （含 session id、宽高、scale、字号、字体），`tick` 逐槽位 `fit()`，窗口 DPI 变化同时失效两槽位；`Resize` 事件
    以 `last_pty_size` 按 session 去重，重复相同几何/比例不重复发送 PTY resize。`position_ime` 使用焦点窗格槽位几何。
    两侧窗格同时 attach/refresh；隐藏标签两窗格 detach 但继续 feed 解析，切回后恢复布局/绑定/终端内容。
  - **模板持久化**：`jsh_prefs::PaneLayoutPrefs.by_profile` 按主窗格 profile id（无 profile 的本地会话用本机
    Local profile id；缺失时回退字符串 `"local"`）保存 `PaneTemplate::Split { direction, ratio, first: Leaf, second: Leaf }`；
    只保存方向/比例和叶占位，不保存临时 session id 或具体第二窗格会话。创建分屏、切换方向、拖动比例时更新并走
    300 ms 防抖/退出刷盘；关闭第二窗格/提升主窗格/标签关闭回到单窗格时移除该 profile 模板。新开顶层标签若同 profile
    没有其它顶层标签且存在模板，则验证 `PaneTemplate::validate` 后恢复根分屏（主窗格绑定 primary、第二窗格为空、
    焦点主窗格）；无效/越界/超过 8 层模板安全移除并回退单窗格；合法嵌套模板（>1 分屏）降级保留根方向/比例，
    不崩溃且不破坏 prefs 其它字段/旧导入数据。
- **原生文件对话框（`file_dialog.rs`，跨平台阻塞式 + 可注入测试 picker）**：
  - API：`pick_file(title, filters)` / `save_file(title, default_name, filters)` / `pick_folder(title)` 返回
    `Result<Option<PathBuf>, String>`；取消为 `Ok(None)`，平台错误明确返回并 Toast，不误报成功。
  - Windows：raw `extern "system"` 链接 `comdlg32`（`GetOpenFileNameW`/`GetSaveFileNameW`、`OPENFILENAMEW` 布局、
    `OFN_EXPLORER|OFN_FILEMUSTEXIST|OFN_PATHMUSTEXIST|OFN_NOCHANGEDIR|OFN_DONTADDTORECENT`/保存 `OFN_OVERWRITEPROMPT`）、
    UTF-16 双 NUL 过滤器编码（`名称\0*.json;*.jsonc\0...\0\0`）与 32768 UTF-16 文件名缓冲；文件夹用 `shell32`
    `SHBrowseForFolderW` + `SHGetPathFromIDListW`（`CoInitializeEx/CoTaskMemFree`，`ole32`）；取消由
    `CommDlgExtendedError()==0` 识别。macOS 用 `osascript` 的 `choose file / choose file name / choose folder`；
    Linux/BSD 检测 `zenity --file-selection`（`--save --confirm-overwrite/--directory/--file-filter`），回退 `kdialog`
    （`--getopenfilename/--getsavefilename/--getexistingdirectory`），两者均不存在时返回明确错误说明。
  - 测试：纯辅助 `effective_filters`（去控制字符/NUL、空过滤器补「所有文件 *.*」）、`encode_win_filter`、`default_extension`
    有单元测试；每线程 `set_test_picker` 可注入 fake picker（记录请求并返回路径/None/Err），selftest 用它覆盖所有调用点
    而不弹真实系统对话框。
  - 接线（替换原路径 PromptDialog；密码 PromptDialog 保持不变）：文件上传（Local/远端都选择本机文件 `pick_file`，
    确认存在后 `FileJob::Upload`）；下载/本地复制 `save_file` 默认文件名为选中文件名后 `FileJob::Download`；
    known_hosts 文件导入 `pick_file` 后调用 `service.import_known_hosts(Some(path), …)`；保险库加密导出 `save_file`
    默认 `jokershell-vault-export.json` 后后台写文件（不显示内容/口令）；更多菜单「导入连接」`pick_file` JSON 合并；
    关于页新增「导入旧版偏好文件…」按钮 `pick_file` 后调用 `backend.import_legacy_preferences` 并 Toast 迁移报告；
    命令面板「选择本地文件夹并在文件面板打开」使用 `pick_folder` 切换当前本地会话文件面板目录；打开日志/数据目录沿用
    系统文件管理器。
- **命令面板与全局快捷键（`command_palette.slint` + `app.rs` + `terminal.rs`）**：
  - 覆盖层：`Theme.scrim` 遮罩 + 居中 560px 宽/最大 430px 高圆角面板（960×600 自适应收缩并内部滚动），顶部搜索
    `TextInput`（打开/重开自动聚焦）、过滤列表（图标/标题/分类·说明/快捷键 pill/选中强调边框）、空结果提示、底部
    `↑↓ 选择 / Enter 执行 / Esc 关闭 / N 项命令`；状态栏新增「命令面板 Ctrl+K」可点击入口；`--view command-palette`
    为显式截图/测试钩子。
  - Rust `Inner` 保存 `command_open/query/selected/filtered/focus_seq`；`COMMANDS` 含 18 条真实命令：新建连接、
    连接 Local Shell、返回连接管理、打开设置、切换文件面板、终端搜索（焦点窗格）、水平分屏、垂直分屏、关闭分屏窗格、
    关闭当前标签、保存当前工作区、加载工作区、导入旧版偏好文件、选择本地文件夹并在文件面板打开、打开数据目录、打开日志目录、
    切换浅/深主题（复用现有 `apply_theme_preset` 并保存 AppSettings）、退出应用。命令执行复用现有编辑器/标签/分屏/提示框/
    设置/主题/服务函数，不重复业务逻辑。
  - 快捷键：全局宿主钩子（在终端/图形编码之前截获）`Ctrl+K` 或 `Ctrl+Shift+P` 打开命令面板，`Ctrl+,` 打开设置，
    工作区非模态且非右侧输入焦点时 `Ctrl+B` 切换文件面板；`Ctrl+F`/`Ctrl+0`/`Esc` 原有语义保持。面板打开时
    `modal_open()`/`active_binding()` 返回空，终端/图形不抢键；`handle_host_input` 在面板打开时处理 `Esc`/`↑`/`↓`/`Enter`，
    普通字符直接放行给 Slint 搜索输入框（不截获字符键）；弹窗/设置/右侧输入框聚焦时不截获快捷键。Windows/Linux 使用
    Ctrl；macOS 未接入 Cmd 映射（见限制）。命令「退出应用」在 selftest 通过 `set_quit_suppressed_for_test` 拦截，
    正常交互走真实 `perform_quit`。
- **关闭策略与系统托盘（`jsh-prefs.close_action` + `app.rs` + `tray.rs` + `main.rs`）**：
  - 关于页新增「关闭窗口时：询问 / 最小化到托盘 / 直接退出」chips 与说明，立即写入 `native-preferences.json`
    （`CloseAction::{Ask,Tray,Quit}`，`persist_prefs_now` 刷盘）；`NativePreferences::effective_close_action(has_tray)`
    在无托盘平台把 `Tray` 回退为 `Ask`。
  - 自定义标题栏关闭按钮与 `Window::on_close_requested` 统一走 `app::handle_window_close_requested`：
    `Quit` 直接 `perform_quit`（刷偏好、关托盘、释放终端、关闭服务会话/运行时、隐藏并退出事件循环）；
    `Ask` 关闭终端焦点并弹出 ConfirmDialog（标题「关闭 JokerShell」、确认「退出应用」、取消保持运行；Windows 托盘
    可用时第三按钮「最小化到托盘」，确认走 quit、取消/点遮罩恢复正常且不退出）；`Tray` 在 Windows 启动真实托盘后
    `ui.hide()` 保留进程/会话；若托盘初始化失败或非 Windows 则回退 Ask（不会无可恢复入口地隐藏窗口）。
  - Windows 托盘（`tray.rs`，`windows-sys 0.59` 已在本机离线缓存）：独立 `jokershell-tray` 线程创建隐藏 Win32 窗口类/
    消息窗口并 `Shell_NotifyIconW(NIM_ADD)` 注册图标（`NIF_MESSAGE|NIF_ICON|NIF_TIP`，`uCallbackMessage=WM_APP+1`）；
    双击图标 (`WM_LBUTTONDBLCLK`) 置位 Show 事件，右键 (`WM_RBUTTONUP`) 弹出 `TrackPopupMenu` 菜单「显示主窗口 /
    退出 JokerShell」，`TaskbarCreated` 广播时自动补注册图标；UI 20 ms 泵通过原子标志消费事件（Show 调用 `ui.show()`
    并取消最小化，Quit 走退出策略）；`WM_CLOSE`/`WM_DESTROY` 执行 `NIM_DELETE`、`DestroyWindow`、`PostQuitMessage`、
    `UnregisterClassW`，`perform_quit`/`shutdown_app` 调用 `tray::shutdown` 等待线程退出。非 Windows 明确不可用。
- 原生图形画布（RDP / VNC，`graphics.rs` + `crates/jsh-frame-view` + `crates/jsh-app-service`）：
  - **帧数据流**：`AppService::start_with_handle` 启动图形帧桥后台任务，订阅 `EventBus`；遇到
    `Event::FrameUpdated` 时仅对 `GfxHub::has_subscriber(session)` 为真的会话调用
    `GfxHub::send_frame(session_id, rect, fb, stride, &rgba, flags, at_ms)` 生成 `JGF1` 包
    （无订阅者快速跳过，不阻塞其它事件）。`seq` 由 `GfxHub` 每会话从 0 递增；
    `flags` 与前端 bridge 一致：当 `left=0 && top=0 && width>=fb_width && height>=fb_height`
    时置 `FLAG_FULL_REFRESH`，否则 0。服务测试
    `frame_updated_event_bus_bridges_to_jgf1_gfx_subscribers` 验证全帧/局部矩形/无订阅会话/注销后不再收包。
  - **桌面订阅与有界队列**：`SessionReady` 且协议为 RDP/VNC（其它协议不启用）时，通过
    `AppService::subscribe_gfx(sid, DesktopFrameSink)` 注册真实 `FrameSink`，并请求首帧
    `request_full_frame`。`GfxInbox` 按会话限制 `128` 包 / `48 MiB`、全局 `128 MiB`
    （可容纳一张 4K 全帧或数张 1080p 脏矩形）；超限时清空该会话待处理队列并标记 `overflow`，
    UI 端立即请求完整画面（不静默丢失区域）；单包超过预算直接丢弃并同样标记 overflow。
    帧包不进入通用 `UiEvent` 队列（单张 1080p ≈ 8 MB），由 20 ms UI 泵从 inbox 排空到 UI 线程
    `FrameSurface::apply_packet`；`FrameUpdated` 的 `stride` 原样透传，非法/截断包记日志并请求全帧。
  - **CPU 合成与 Slint 呈现**：每个图形会话一个 `jsh-frame-view::FrameSurface`。仅当前可见且
    Ready 的图形会话构建 `slint::Image`：`FrameSurface::rgba()` → `SharedPixelBuffer<Rgba8Pixel>`
    （每帧整帧拷贝并强制 alpha=255，使用 `Image::from_rgba8` 直通透明度），`TerminalHost`
    的 `if root.graphics` 分支以 `Image { image-fit: contain }` 等比居中显示；28px 标题条/外框/标签栏保留，
    图形模式不使用 `TerminalView`。连接中显示「正在连接 RDP/VNC 会话（TLS / NLA 认证中）…」，
    Ready 但尚未收到帧显示「等待远端画面…」。性能：每帧整帧拷贝 1080p ≈ 8.3 MB、4K ≈ 33 MB
    （Slint `Image` 无局部纹理上传 API，先正确后优化；隐藏会话不构建 Image）。
  - **隐藏/切换/关闭/动态分辨率**：非当前会话只合成到自身 `FrameSurface` 不生成 Slint `Image`；
    切换标签时 UI `gfx-image` 置空并释放隐藏会话的 Slint 图像缓冲；切回时若 `FrameSurface` 仍有像素
    则重建整帧 Image，否则请求全帧。`FrameSurface` 检测到 `fb_width/fb_height` 变化会重置表面并请求全帧
    （`ApplyOutcome::request_full_frame` 节流请求 `request_full_frame`）。画布几何经
    `gfx-geometry` 回调回传实际宽高/原点，按 300 ms 去抖调用 `set_gfx_viewport(w,h,Some(sid))`；
    返回新规格且协议为 RDP 时下发 `resize_session_display(sid, spec.width, spec.height)`（VNC 静默忽略）。
    标签关闭/失败/断开时 `unsubscribe_gfx`、释放输入、`close_gfx_input`、丢弃 inbox 队列与
    FrameSurface，并清空 UI Image/尺寸属性；窗口失焦/返回首页/设置/弹窗打开时释放焦点与按键。
  - **坐标映射**：`DisplayTransform::fit(view_w, view_h, fb_w, fb_h)` 与 Slint `image-fit: contain`
    使用同一 letterbox 几何；`gfx-pointer/motion` 的本地坐标经 `view_to_fb` 映射到远端像素
    （黑边区域返回 `None`，不发送输入；`fb_to_view` 可供回显/单测往返）。鼠标移动按 RDP 25 ms /
    VNC 16 ms 节流，避免灌满输入通道。
  - **输入覆盖**：`TouchArea` + `FocusScope` 将鼠标按下/抬起/移动/滚轮映射为 `jsh_core::InputEvent`：
    左键=0、中键=1、右键=2；VNC 滚轮发送 RFB 按钮 3（上）/4（下）按下+抬起；RDP 因现有
    `InputEvent` 无滚轮变体且 RDP mapper 仅支持 0/1/2，滚轮安全忽略（见限制）。键盘由 Slint
    `KeyEvent` 文本/修饰键映射：RDP 使用 XT Set-1 扫描码（字母/数字/标点/空格/Enter/Tab/Backspace/Esc/
    方向/Home/End/PageUp/PageDown/Insert/Delete/CapsLock/ScrollLock/Menu/F1-F12，方向与编辑键置
    `extended=true`），VNC 使用 X11 keysym（可打印字符取 US 基键 keysym + 修饰键状态）；左右
    Shift/Ctrl/Alt/Meta 作为独立 KeyDown/KeyUp 发送（右修饰键带 EXTENDED），每次按键按事件
    modifiers 同步逻辑修饰键，失焦/切标签/关闭时 `release_all` 释放所有按下的键/修饰键/鼠标键。
    输入事件经 `Backend::spawn_gfx_input` 每会话有序 channel（容量 512，鼠标移动满时丢弃、其它事件等待）
    串行调用 `AppService::send_input(sid, event, "rdp"/"vnc")`，保持按键/剪贴板/点击顺序。
  - **剪贴板 / 文件**：`Event::RdpClipboard` → `UiEvent::RdpClipboard`，仅当前活动图形会话可写入本机剪贴板
    （`jsh-clipboard::write_text`，按会话过滤防多标签串扰），并记录最近远端文本用于抑制回声；
    本地 `Ctrl+V` 在发送 V 键前通过 `InputEvent::Clipboard(text)` 同步本机剪贴板（与 `last_synced`
    去重/回声抑制；RDP 由后端 CLIPRDR 缓冲并宣告格式，VNC 走 ClientCutText），超过服务 4 MiB 上限由服务报错。
    `Event::RdpFilesReceived` → `UiEvent::RdpFiles`：记录日志并 Toast（成功写回文件数/落地目录/错误），
    不静默丢弃；本次未实现原生文件拖出按钮/OLE 拖放。
  - **测试**：`--selftest` 阶段 2 用真实 `AppService` EventBus 发布合成 `FrameUpdated` 帧注入测试用
    RDP/VNC 会话（伪 sid 990301/990302，不创建真实服务运行时，也不依赖真实 RDP/VNC 服务器），
    验证 `EventBus → GfxHub → JGF1 → GfxInbox → FrameSurface → Slint Image` 全链路、像素/alpha、
    脏矩形更新、letterbox 坐标映射与往返、viewport 上报、鼠标/键盘/滚轮回调、失焦释放、
    Ctrl+V 剪贴板去重/回声抑制、后台会话只合成不建 Image、切回重建、活动会话剪贴板过滤、
    RdpFiles Toast、关闭标签注销订阅/清空 Image、Local Shell 不进入图形订阅等 49 项断言。
### 文件面板 / 原生编辑器 / 传输中心 / SUDO

- **目录浏览与归属**：
  - Local：`@drives` 调 `service.list_local_drives()`，其他路径调 `service.read_local_dir(path)`（同步），默认路径 `@drives`；
  - SSH / SMB：调用 `service.list_dir(sid, path)` 并消费 `Event::DirListing`；`commands::list_dir` 会为
    SMB 直接发布 `DirListing`，SSH 经 `Command::ListDir` 由 runtime 发布；事件泵按 `request_id`（映射表）或
    `session_id` 关联请求并附上客户端 `client_token`，UI 只接受当前 token 的响应，过期/跨会话响应丢弃；
  - FTP：服务 `commands::list_dir` 只路由 SFTP/SMB，因此 FTP 直接调用 `service.ftp_list_dir(sid, Some(path))`，
    在后台转换为同一 `UiEvent::DirListing { session_id, client_token, path, entries }` 进入同一归属/刷新逻辑；
  - 列表加载中显示加载占位，失败通过 `UiEvent::DirListFailed` 写入面板错误并 Toast；支持路径输入、过滤、
    平铺/目录树、单击目录进入、双击文件打开编辑器、上级按钮（`@drives`/根目录边界保护）、刷新、面板显隐与宽度持久化。
- **文件操作（工具栏带 Tooltip/TouchArea）**：新建文件夹/新建文件/重命名/删除（ConfirmDialog 明确显示名称并提示
  目录递归删除风险）/上传/下载/复制路径，全部通过后台 `FileJob` → `UiEvent::{FileDone, FileContent}` 异步回传：
  - Local：`local_mkdir` / `local_rename` / `local_remove` / `write_local_file`（空文件）/ `local_copy`（上传=复制本机
    绝对路径文件到当前目录，下载=复制所选文件到本机目标路径，均进入统一传输中心）；
  - SSH：`file_mkdir` / `file_rename` / `file_remove` / `start_upload(sid, remote_dir, local_path)` /
    `start_download(sid, remote_path, local_path)`；
  - FTP：`ftp_mkdir` / `ftp_rename` / `ftp_remove`（文件）或 `ftp_remove_tree`（目录）/ `ftp_upload(sid, local_path,
    remote_path)` / `ftp_download(sid, remote_path, local_path)`；
  - SMB：`smb_mkdir` / `smb_rename` / `smb_remove` / `smb_upload_file` / `smb_download_file`；
  - 成功 Toast 并刷新当前目录；失败 Toast 并在面板显示错误条；上传/下载/本地复制成功后立即刷新传输中心；
    复制路径通过 PowerShell `Set-Clipboard`（base64 传输避免代码页问题），无剪贴板会话时明确 Toast 失败。
- **原生文件编辑器 / 预览（`FileEditorDialog`，无 WebView）**：双击文件打开深色遮罩大弹窗（标题/完整路径/大小/行数、
  等宽多行 `TextInput`、行号 gutter、已保存/未保存标记、取消/保存/关闭）。Local 同步 `read_local_file`；
  SSH `read_remote_file`；FTP `ftp_read_file`；SMB `smb_read_file`（统一返回 `FileContentDto { content, binary, size }`）。
  `binary=true` 显示「二进制文件，不支持文本编辑」与大小；超过服务 4 MiB 上限显示读取错误且只读；文本保存分别调用
  `write_local_file` / `write_remote_file` / `ftp_write_file` / `smb_write_file`，保存中显示「保存中…」，成功 Toast +
  清 dirty，失败显示错误并保留编辑内容；有未保存修改时关闭/取消弹 ConfirmDialog 确认；打开时 `terminal::clear_focus`
  且 `file_editor_open` 纳入终端/图形 `modal_open` 与 `active_binding` 判定，关闭后恢复终端焦点。
- **统一传输中心（右侧面板 `right-panel == 4`，300px / 960×600 适配）**：读取 `service.list_transfers()`
  （`TransferRecord`：id/name/protocol/direction/local/remote/state/done/total/resumable/error/speed/eta），
  在面板打开期间每 350 ms 轮询并在 `UiEvent::Transfer` 到达时立即刷新。卡片显示方向图标、名称、状态徽标
  （排队中/传输中/已暂停/已完成/失败/已取消）、协议·方向·可续传、百分比进度条、已传/总大小、速度、ETA、路径、
  错误文本；按状态提供 暂停/继续/取消/重试 按钮（`pause_transfer` / `resume_transfer` / `cancel_transfer` /
  `retry_transfer`），顶部摘要「活跃 N · 已结束 M」与「清除已结束」（`clear_transfers`），无任务显示空状态。
- **SUDO 提权**：仅 `file-mode == sftp`（SSH）显示 SUDO 徽标按钮，`sudo_enabled` 时高亮「SUDO ✓」；点击后打开
  密码遮罩 PromptDialog（留空则使用会话凭证密码；不写日志、不在 Inner 保存明文，提交后立即清空 UI 输入并关闭），
  调用 `service.enable_sudo(sid, password)`；`Event::SudoStateChanged` → `UiEvent::SudoState` 更新
  `Session.sudo_enabled` 并 Toast；非 SSH/会话未就绪直接拒绝并 Toast，服务返回错误也 Toast 且不保留口令。

### 监控 / AI 助手 / 端口转发 / Agent 转发（右侧面板与事件流）

- **事件队列与合并（`backend.rs`）**：`Backend::start` 在 `service.start_with_handle` 前调用
  `install_metrics_sink`；服务指标 sink 为进程级 `OnceLock`，桌面端用进程级 `Weak` 队列列表动态路由，
  避免 selftest 多 Backend 时后续实例收不到指标。`push_ui_event` 支持连续 `TerminalOutput` 合并、
  `UiEvent::Metrics` 同会话原地替换为最新 payload、连续同请求 `AiToken` 合并；`Event::{AiThinking, AiToken,
  AiToolCall, AiDone}` 映射到同名 `UiEvent` 并保留 `request_id` / `session_id: Option<SessionId>`。
- **监控面板**（`right-panel == 1`，300px，可滚动）：`sync_metrics_watch` 统一计算期望监听会话（页面为工作区、
  活动会话 Ready、本地/SSH 可监控且面板打开）；切换标签/关闭面板/返回首页/关闭会话时对旧 sid 调用
  `set_metrics_watch(sid, false)`，开启新 sid 时清空旧样本进入加载态。`MetricsView` 渲染
  `metrics.rs` payload：系统/主机/内核/时区/运行时间/更新时间、CPU 总占用（进度条）与 `cpuCores` 每核列表
  （C0..N + 百分比）、内存比例/已用/缓存/空闲、磁盘占用/文件系统/读写速率、网络上传/下载速率与累计流量；
  未就绪/不支持/订阅失败显示原因说明，SSH 仅支持远端 Linux `/proc`（Windows OpenSSH 无数据时显示说明）。
- **AI 助手面板**（`right-panel == 2`，300px）：每个 `Session` 独立保存 `AiChatState`（items / input / in_flight /
  streaming_request / scroll_tick），切换标签保留、关闭标签清理、事件按 `session_id` 过滤（无 sid 回退到
  流式请求匹配的会话或活动会话）。`UiEvent::{AiThinking, AiToken, AiToolCall, AiDone}` 驱动时间线：
  思考折叠/展开（`ai-thinking-toggle`）、助手流式文本追加（`ai_begin_request` 绑定占位消息 request_id）、
  工具卡片按 `call_id` 原地更新 server/tool/args/risk/status/result（风险色、状态色），`pending-confirm`
  显示允许/拒绝按钮并经 `Backend::spawn_ai_confirm` → `service.ai_confirm_tool(request_id, call_id, allow)`；
  `AiDone` 非 `completed` 显示失败/取消/最大轮数/最大调用次数提示并复位状态，取消时将等待确认工具标为已取消。
  输入支持单行（Enter 发送）与多行模式切换；消息 ScrollView 通过 `ai-scroll-request` + 40ms Timer 自动滚动到底部；
  发送按钮仅在非空、非 in-flight、无 pending-confirm 时可用，发送调用非阻塞 `service.ai_prompt(text, Some(sid), None)`；
  停止调用 `service.ai_cancel(Some(sid))` 并复位 UI；清空仅在非 in-flight 时显示；未启用/配置不完整时状态条
  与空态引导并可一键打开「设置 → AI 助手」。
- **端口转发面板**（`right-panel == 3`）：显示 `service.list_forwards(sid)`（`{id, kind, desc}`），打开期间每 500ms
  轮询并在 `UiEvent::Info/Error` 到达时立即刷新并 Toast；新增表单支持本地/远程/动态（kind 0/1/2）、监听
  `host:port`、目标 `host:port`（动态无需目标），本地校验非法输入并 Toast，校验通过调用
  `service.add_forward(sid, kind, listen, target)` 后刷新；每条规则「停止」调用 `service.remove_forward(sid, id)`；
  仅 SSH 已就绪会话启用表单与添加（非 SSH 会话隐藏/拒绝入口），未就绪/失败时显示说明并禁用表单控件；面板状态
  （类型/监听/目标/规则列表）按 Session 保存，切换面板/标签保留。
- **Agent 转发**：工作区工具栏 chip 与转发面板卡片均显示并切换 `service.get_agent_forwarding()` /
  `service.set_agent_forwarding(enabled)`，切换后 Toast「对新建连接生效」；服务端持久化，重启后保持。
- **输入焦点协调**：`TextField` / `TextArea` 暴露 `focus-changed(bool)` 回调，AI 输入与转发表单聚焦时通知
  `panel-input-focused(true)` 写入 `Inner.right_panel_input_focused`；`terminal.rs` 的 `active_binding` /
  `sync_bindings` / `handle_host_input` 与 `graphics.rs` 的焦点门控均检查该标志，终端不抢占键；切面板/标签/关闭时复位。

### 设置与凭证保险库

- 设置：`get_settings()` → `backend::settings_from_app` 映射到 `presets::Settings`（无效 preset 回退默认）；
  保存时重新读取最新 `AppSettings`，在桌面草稿中只覆盖桌面拥有的字段：外观/终端字段、AI 表单、以及 `ExtraFormState`
  的图形（resolution/fps/decode/rdpShare）、日志（logging）、清理（cleanup）、外部 MCP 服务器（mcpServers）、内置 MCP HTTP
  （mcpHttp）与授权标签/主机（mcpAllowedTags/mcpAllowedHosts）；其余未编辑字段保持不变，重启后从服务库恢复。
  设置弹窗 `dirty` 检测同时覆盖外观/终端、AI 与 Extra 草稿；取消/关闭统一回滚所有草稿；配置文本输入不会即时落库
  （MCP HTTP 的“应用并保存/停止服务”、保险库操作、known_hosts 导入、Token 轮换/查看属于显式操作型动作）。
- **AI 助手设置页**（设置 → AI 与 MCP → AI 助手，`settings_pages.slint` + `AiFormState`）：
  - 真实读写 `AppSettings.ai`：启用、供应商 OpenAI / Anthropic / Ollama / Echo、Base URL、API Key、Model、
    Anthropic `maxTokens`、系统提示词、提示词预设（`ops` / `security` / `script` / `windows` / `concise` / 自定义空串，
    保存 `prompt_preset` + `system_prompt` 沿用服务端 `preset_system_prompt` 行为）、ThinkingEffort（off/low/medium/high）、
    访问策略（允许主机逗号分隔、5 个动作勾选、写操作确认）、自动工具调用（启用/最大轮数/最大调用次数）；
    保存时保留未编辑的其余 `AppSettings` 与访问策略中非标准动作。
  - **API Key 保护**：`AiFormState` 只保存 `has_key` / `key_input` / `key_clear`，从不把已保存 Key 回填到 Slint；
    输入框为 `password` 掩码，状态行说明「已保存密钥（留空保留原 Key）/ 将保存新密钥 / 保存后将清除 / 未设置密钥」；
    支持清空新输入、清除已保存 Key 及撤销；Key 不写入日志、Toast 或截图。保存解析优先级：新输入 > 清除 > 保留原 Key。
  - **测试连接 / 获取模型**：`service.test_ai(settings)` / `service.list_ai_models(settings)` 经后台任务异步调用
    （`spawn_ai_probe` → `UiEvent::AiProbeDone`），结果显示在表单状态行（成功/失败/模型列表），不自动保存。
  - 保存经 `service.save_settings` 落库并同步 AI 状态条/面板；取消/关闭回滚草稿；与外观/终端设置保存互不覆盖。
- **图形远程设置页**（设置 → 终端与图形 → 图形远程）：
  - 真实读写 `AppSettings.graphics`：分辨率（1280x720 / 1600x903 / 1920x1080 / window，服务 `resolve` 仅支持这些档位）、
    帧率上限（1–120，常用 30/60/120）、解码偏好（auto / gpu / cpu）、RDP 共享目录（`rdpShare.{enabled,directory,readOnly}`）；
  - 显示服务当前生效规格（`runtime.gfx_spec()`），保存经 `service.save_settings` 触发 `reload_graphics` 热更新；新连接/重连消费新规格；
  - 共享目录默认关闭 + 只读：启用先内联安全风险确认，切读写需二次确认，可取消；目录留空=`<data>/rdp-share`，不存在连接时自动创建，
    校验拒绝 `..`、盘符根、数据目录/其上级、用户主目录/其上级与 UNC/设备路径（与 `jsh-rdp` 边界一致）；错误内联显示并阻止保存。
- **MCP 服务设置页**（设置 → AI 与 MCP → MCP 服务）：
  - **外部 MCP 服务器（stdio）**：`AppSettings.mcpServers`（id/name/command/args/env/enabled/autoStart/scope）真实列表；
    新增/编辑表单（名称、启动命令、参数按空白拆分且支持双引号包裹空格、环境变量每行 `KEY=VALUE` 非法行报错、启用/自动启动），
    校验必填/重复 ID/重复名称（忽略大小写）/命令非空，错误内联；删除/编辑先改草稿，统一保存/取消回滚；保存 `save_settings`
    后服务按差量热更新 MCP 自动连接（修改 command/args/env/scope 会先断开重建）。编辑现有服务器时保留其 `scope`。
  - **连接状态/工具**：打开设置异步 `mcp_status()`，行显示已连接/未连接/处理中/服务信息；连接 `mcp_connect(id)`（15s 超时）、
    断开 `mcp_disconnect(id)`、展开工具触发 `mcp_list_tools(id)`（10s 超时）均经 `UiEvent::SettingsAsync` 回 UI 并 Toast 错误；
    连接仅使用服务端已保存配置，未保存的草稿修改会提示先保存；工具列表按服务返回的 name/description 显示。
  - **内置 stdio MCP**：`mcp_server_info()` 显示真实版本、工具数、当前 GUI/MCP 进程状态、授权参数说明与当前可执行文件路径；
    按 `current_exe()` 生成 Claude Desktop / Cursor / 通用 `mcpServers.jokershell` JSON（args 自动带 `--mcp-server` 与当前授权
    `--mcp-allow` tag/host/local-fs/级别），可复制配置（失败 Toast）。
  - **内置 MCP HTTP 服务**：`mcp_http_status()` 显示运行/停止、绑定地址、URL、权限、local-fs、Token 掩码与保险库主口令要求；
    “应用并保存/停止服务”经异步 `mcp_http_apply(enabled,host,port,grant_level,allow_local_fs,allowed_tags,allowed_hosts)`
    实时生效并落盘；地址/端口/权限/local-fs 校验并内联显示错误；标签/主机白名单逗号或换行编辑；轮换 Token 异步
    `mcp_http_rotate_token()` 新 Token 仅本次显示；查看历史 Token 走 `mcp_http_reveal_token(Some(pass))`，必须先通过密码
    PromptDialog 输入保险库主口令（错误保持弹窗内联错误），显示后可复制/隐藏，Token 不写入日志/Toast/截图；审计尾部通过
    `mcp_audit_tail(Some(50))` 只读展示最近记录（可在 MCP 页与应用设置打开时刷新）。
- 设置弹窗尺寸来自 `native-preferences.json`（`settings_dialog_size`，默认 960×720，经 `clamp_dialog_size` 限位）。
- **凭证保险库页**（设置 → 安全与数据 → 凭证保险库）：
  - 显示真实 `vault_status()`：模式（vault / keyring / memory / unavailable）、是否已初始化、是否已解锁、算法说明；
  - 未初始化：密码输入（至少 8 字符）+「初始化保险库」→ 异步 `vault_initialize`（Argon2 在 blocking 线程池）；
  - 已初始化但锁定：密码输入 +「解锁保险库」→ 异步 `vault_unlock`，错误口令 Toast 报错且保持锁定；
  - 已解锁：显示「已解锁（可保存/读取凭证）」+「锁定保险库」按钮（`vault_lock`）；
  - **修改主口令**：当前/新/确认三个密码遮罩输入，前端校验 ≥8 字符与一致；异步 `vault_change_passphrase(old,new)`（blocking 池），
    错误内联+Toast，成功更新 `vault.key`；密码输入立即清空不保留临时状态；
  - **加密导出**：输入当前主口令后通过原生保存对话框（默认 `jokershell-vault-export.json`）选择目标 JSON 路径，后台 `vault_export(pass)` 后仅写文件并返回字节数/路径
    摘要（导出内容与口令不进入界面/日志/事件；Unix 设 0600），成功/失败 Toast 与内联状态，口令字段立即清空；
  - 默认 `Auto(vault)` 下空库未初始化时新建/更新带密码的连接会被服务拒绝，错误以内联/Toast 显示，**不会降级为内存凭证**。
- **主机密钥页**（known_hosts）：支持通过原生文件选择框（`pick_file`）或直接粘贴文本（TextArea）调用 `import_known_hosts(..., None)`；
  显示成功/跳过/冲突/无效计数与冲突详情（host/algorithm/新指纹/现有指纹）；冲突默认不覆盖，需点击“确认并追加冲突条目”再次调用
  `import_known_hosts(..., Some(true))` 追加；结果可清空，读取/格式错误明确提示。
- **审计日志页**：`LoggingSettings { enabled, transfer_log, command_log }` 三个真实开关映射草稿并保存；`save_settings` 内
  `audit.configure` 热更新（自测验证开启后命令写入 `logs/YYYY-MM-DD/HH/commands.log`，关闭后不再写入）；同时展示只读 MCP 审计尾部
  `mcp_audit_tail(Some(50))`、日志路径与刷新/打开日志目录（`explorer`）。
- **会话清理页**：`CleanupSettings { enabled, purge_audit, server }` 全字段映射草稿并保存（`save_settings` 调用 `audit.configure_cleanup`）；
  总开关默认关闭，启用总开关/开启服务端自动清理均先显示高危警告确认（可取消），关闭无需确认；保留不可逆/授权提示。
- **关于与更新页**：显示 `CARGO_PKG_VERSION` 实际版本与“Rust + Slint 原生桌面（原生预览）”构建信息、实际 `Backend::data_dir()`
  路径、复制/打开数据目录、导入旧版偏好文件（原生文件框 + `backend.import_legacy_preferences` 报告 Toast）、
  关闭窗口行为选择（询问 / 最小化到托盘 / 直接退出，持久化到 prefs）、开源组件许可（russh/IronRDP/rmcp/portable-pty/sysinfo/slint-term/Slint）；“检查更新”明确说明原生版
  在线更新已接入真实更新器（GitHub Release 检查/下载/校验/安装、更新弹框与横幅，见文末第二轮增量）。
- 快捷键页支持真实录制/冲突校验/恢复默认（native-preferences.json 持久化）；MCP 页支持配置/连接状态/工具查看/HTTP/Token/审计，资源范围编辑、手动调用工具、5 类客户端模板（HTTP/stdio）与 HTTP 授权热应用已在第二轮补齐（见文末）。

## 自测（`--selftest`，全部 876 项 PASS，输出 `SELFTEST_OK`）

> 既有 582 项（410 基线 + 阶段 6 设置中心 96 项 + 阶段 7 分屏 76 项；其中上传/下载/known_hosts/保险库导出/导入连接等原
> PromptDialog 路径断言已按新交互改为 fake native picker 断言）全部保留并通过；本轮新增 49 项
> 原生文件对话框 / 命令面板与快捷键 / 关闭策略与托盘断言（阶段 8）。
> 当前验证：release 构建零 warning；`cargo clippy --release --offline --all-targets -- -D warnings` 通过；
> `cargo fmt -- --check` 通过；`cargo test --release --offline --manifest-path desktop/Cargo.toml` 49 passed；
> `jokershell-desktop.exe --selftest` 876 PASS / 0 FAIL / `SELFTEST_SUMMARY passed=876 failed=0` / `SELFTEST_OK`。

- **阶段 0（纯服务，临时空库）**：Local Shell 自动创建；`Auto(vault)` 未初始化时含密码连接创建失败；
  `vault_initialize` 自动解锁；create / toggle_fav / duplicate / delete / mark_profile_used；
  锁定状态下含密码操作失败、空密码更新保留原凭证成功（`keep_credentials`）、解锁后替换密码成功；
  导出不含明文密码；旧端偏好夹具导入（接受 / 缺失 / 重复分组丢弃 / gfxRenderer 解释差异 / 合并关联分组）；
  `apply_settings_to_app` 覆盖 UI 字段并保留 `mcp_allowed_hosts`；AI 表单 provider/preset/thinking/访问策略/自动工具
  保存到真实 `AppSettings.ai` 并保留其它设置、API Key 不回显/留空保留/清除/覆盖、AI 未启用提示就绪检查；
  Agent 转发开关写入服务存储；工作区保存/加载；关闭并重开服务验证连接、收藏、分组、凭证用户名、设置、
  AI 配置与 API Key（不回显）、Agent 转发开关与 `native-preferences.json` 全部持久化。
- **阶段 1（demo 临时目录 + `wire_ui` + 手动泵事件）**：首页初始 3 连接 / 分区 / 收藏计数；搜索、协议 tab、排序；
  旧端偏好导入应用到 UI（compact / 分组选择 / 文件面板宽度 / 弹窗尺寸）并落盘；收藏切换走服务；自定义分组过滤；
  新建 / 移入成员 / 重命名 / 删除分组（同步 `set_profile_group` + prefs 落盘）；保险库页锁定 / 拒绝写入 /
  错误口令 / 正确口令解锁；编辑器协议与认证限制、新建 RDP（域 / 默认端口）、内联校验、编辑（密码替换与留空保留）、
  删除；真实 Local Shell 会话（立即出现连接中标签 → `SessionReady` 绑定真实 sid → `TerminalOutput` → 占位行保留 +
  `TerminalView` 真实终端就绪、真实 shell 输出非占位文本 → `terminal_type_text("echo JSH_NATIVE_OK", Enter)` 经
  `HostEvent::Write` → service → PTY 回显进入 `TerminalSession` → 搜索打开/命中/计数/next 高亮/prev/关闭 →
  Ctrl+F/Esc 宿主快捷键 → 设置主题/字号预览与取消回滚；`sessions_snapshot` 校验 → 真实目录浏览 / 过滤 / 平铺 /
  文件选中 / 进入子目录 / 宽度写偏好 → 第二个标签 detach/attach 切换与后台输出保留 → `close_session` 回收 →
  关闭最后一个标签回首页并释放终端）；SSH `127.0.0.1:1` 失败连接（状态 2 + Toast + 错误占位）；
  设置预览 / 取消回滚 / 保存落库 / 重开草稿 / 恢复默认；导出 JSON 写文件、提示框导入连接、保存/加载工作区、
  检查更新 Toast；新本地会话继承已保存的终端字号/字体/回滚/主题，保存 scrollback=100000 后注入 11000 行输出验证
  原生回滚 >10000 行搜索命中（不再提示归档），关闭最终标签进入 8 秒撤销窗口、到期释放终端与 shell 进程。
- **阶段 2（原生图形画布，合成帧，非真实 RDP/VNC 服务器）**：
  通过真实 `Backend`/`AppService`（`start_with_handle` 帧桥任务）向测试用伪 RDP/VNC 会话发布
  `Event::FrameUpdated`/`RdpClipboard`/`RdpFilesReceived`，不启动真实远端连接。断言覆盖：
  GfxHub 订阅与等待状态；JGF1 首帧上屏与 Image 像素尺寸/嵌入位图/alpha；脏矩形更新与脏区外像素保持；
  `gfx-geometry`、`DisplayTransform` letterbox `view_to_fb`/`fb_to_view` 往返、`set_gfx_viewport` 去抖上报；
  鼠标左/中/右键、黑边忽略、移动节流、VNC 滚轮、RDP 滚轮安全忽略；键盘回调/修饰键/失焦释放全部按键与鼠标键；
  Ctrl+V `InputEvent::Clipboard` 顺序/去重/回声抑制、VNC keysym/滚轮纯状态机；VNC 标签切换清空主视图 Image
  并保留后台 RDP FrameSurface、后台只合成不建 Image、切回重建全帧 Image；活动会话剪贴板过滤/串扰丢弃与
  RdpFiles Toast；关闭标签注销订阅/释放输入/清空 Image/无残留运行时；Local Shell 不进入图形订阅。
  本机未在 Docker 环境启动 `tests/docker` 真实 VNC/RDP 服务，真实远端验收留待后续。
- **阶段 3（文件面板 / 原生编辑器 / 传输中心 / SUDO，真实 Local 会话与临时目录）**：
  工具栏新建文件夹（含非法名称内联校验）→ 新建文件 → 重命名（预填原名）→ 删除确认（显示名称）→ 目录进入/上级返回 →
  刷新/底部所选提示；复制路径（有剪贴板则复制，无剪贴板会话明确 Toast 失败）；原生编辑器：
  `read_local_file` 加载文本/行号、编辑 dirty、`write_local_file` 保存落盘、未保存取消确认（保留编辑器/确认放弃）、
  只读文件保存失败保留内容与错误、二进制只读预览不误保存、超过 4MiB 文件读取错误只读、打开时终端焦点释放且 Ctrl+F
  不抢占、关闭后恢复焦点；Local 上传/下载通过 `local_copy` 复制真实文件并出现在传输中心（完成 100%）；
  通过真实 `TransferRegistry` 构造 paused/running/failed 任务，验证 350ms 轮询、暂停/继续（真实 local_copy 完成）/
  取消/失败重试（真实 local_copy 完成）/清除已结束；Local 与未就绪 SSH 会话启用 SUDO 安全拒绝且不弹密码框。
- **阶段 5（监控 / AI 设置 / AI 事件流 / 端口转发 / Agent 转发）**：
  转发表单校验（本地/远程/IPv6/动态忽略目标/非法类型/缺端口/端口 0/缺目标）；设置 → AI 助手真实表单：加载、
  编辑 dirty、取消回滚、Echo 供应商隐藏字段、异步 `test_ai`「连接成功」与 `list_ai_models`（echo）、OpenAI 配置 +
  Key 状态/预设/Thinking/访问策略/自动工具保存落库、保留外观/终端设置、Toast 不泄露 Key、重开不回显 Key、留空保留、
  清除 Key、切回 Echo 保存；真实 Local 会话：AI 面板打开/状态、设置入口、右侧输入聚焦不抢占终端 Ctrl+F、失焦恢复；
  监控进入加载态并订阅活动 sid、真实指标渲染（OS/CPU/每核/内存/磁盘/网络/时区）、关闭面板释放旧订阅；
  注入指标旧/新 payload 验证按会话合并最新并完整映射各字段（含 2 核 12.5/87.5、百分比/比例/读写/网络/时区）；
  AI 注入事件：思考合并+展开/折叠、连续 token 合并到单助手消息、工具卡片按 `call_id` 原地更新（running/success/
  result）、危险操作风险色、pending-confirm 拒绝回调 `service.ai_confirm_tool`（无等待者返回错误 Toast）、停止复位、
  `AiDone(cancelled/provider-error)` 非 completed 提示并标记待确认工具已取消；第二 Local 会话验证按 `session_id`
  过滤/切标签隔离/互不串台；清空、输入非空发送按钮、真实 `service.ai_prompt`（Echo）异步流式回复/清空输入/复位；
  关闭标签清理会话状态并保留剩余会话时间线；非 SSH 会话禁用端口转发面板/拒绝添加并 Toast；Agent 转发切换写服务 +
  「对新建连接生效」Toast + 可切回；合成 SSH-ready 会话打开转发面板读取列表、切换类型、非法监听/目标 Toast 拒绝、
  动态模式清空目标；结束关闭全部标签与会话。
- **阶段 6（图形 / MCP / 安全与数据 / 关于设置中心，96 项）**：
  - 纯映射/校验：`ExtraFormState` 读取图形默认值；拒绝不支持分辨率/非法帧率/非法 decode；RDP 共享拒绝 `..`/数据目录/盘符根；
    MCP 参数引号拆分、环境变量 KEY=VALUE 解析与非法行拒绝、重复 ID/重复名称（忽略大小写）校验；
  - 关于页：真实 `CARGO_PKG_VERSION`、构建信息、数据目录、组件许可；检查更新明确说明在线更新未接入；
  - 图形页：加载/当前生效规格、编辑 dirty、取消回滚、fps 校验内联错误阻止保存、错误修正清除、RDP 共享启用安全确认、
    目录非法阻止保存、读写二次确认与取消、保存到 `AppSettings.graphics`（含 `rdpShare.readOnly`/目录）、
    服务热更新 `gfx_spec()`、重开持久化与无 dirty；
  - 日志/清理页：默认值、草稿开关、清理总开关/服务端清理高危确认与取消、保存落库、重开持久化；
    真实 Local 会话 + `service.terminal_input` 验证日志开启热写入 `logs/YYYY-MM-DD/HH/commands.log`、关闭后不再写入，
    关闭会话后清理配置保持（`save_settings` 已调用 `audit.configure/configure_cleanup`）；
  - MCP 页：内置 stdio 信息/版本/工具数/当前 exe，客户端 JSON 使用当前 exe 与 `--mcp-server`，切换 Cursor 路径提示；
    新增/必填命令/环境变量格式/重复 ID/重复名称校验、参数引号、编辑预填与重命名、删除草稿、保存到 `mcpServers`（含 env/args/
    enabled/autoStart）、重开持久化、取消回滚；不存在的命令连接异步失败 Toast 并复位 busy/未连接；未保存配置连接被拒绝；
    移除失败服务器；
  - MCP HTTP：空/含空白监听地址、端口 <1024/非数字校验内联错误；默认关闭不监听；关闭状态 `mcp_http_apply` 成功并写入
    `mcpHttp`/`mcpAllowedTags`/`mcpAllowedHosts`；停止服务；客户端 JSON 写入当前 `--mcp-allow tag/host`；轮换 Token 仅本次显示
    （Toast 不回显）、隐藏清空；密码 PromptDialog 错误主口令内联失败、正确主口令显示历史 Token；状态 URL/鉴权要求；
    写入审计文件后刷新 `mcp_audit_tail` 显示最近记录；
  - known_hosts：文本导入新增计数/结果、冲突默认不覆盖并显示新/旧指纹详情、二次确认 `append_conflicts=true` 追加后再次导入
    变为跳过；PromptDialog 文件路径导入成功/不存在路径报错；结果清空；
  - 保险库：修改主口令前端校验与立即清密码、原口令错误异步失败且清密码、正确旧口令修改成功、旧口令解锁失败/新口令解锁成功；
    加密导出错误口令失败且不写文件、正确口令导出可解析 JSON（version/credentials/字节数）且文件/Toast 不含主口令、导出口令清空；
  - 结束设置关闭/无残留会话。
- **阶段 7（多窗格分屏，76 项，真实 Local 会话）**：
  - 单窗格默认无分屏/无模板、显式 `pane-geometry` 全宽 fit；左右分屏创建空第二窗格（方向 0、ratio 0.5、active 0、
    `pane2-empty`、仅主窗格 attach、顶级标签数 1）；写 `PaneTemplate`（Horizontal/0.5/双 Leaf）；关闭空窗格回单窗格并移除模板；
  - 空窗格 `pane-empty-new-local` 立即进入连接中绑定第二窗格，`SessionReady` 后两窗格各自真实服务 sid/独立输出/TerminalSession
    同时 attach，标签计数仍 1，active session 跟随第二窗格；`pane-geometry` 分离两窗格 cols/rows 小于单窗格全宽；
    `pane-ratio-changed` 0.65 同步 UI/写模板、0.95 夹紧 0.8、改回 0.65 后两窗格重新 fit 并各自递增 PTY resize 计数，
    重复相同几何/比例 8 次 pump 不重复发送 resize（去重）；方向切 Vertical 保留比例/绑定并写模板、切回 Horizontal；
  - 焦点切换（`pane-focus`）同步 active session 且输入只进入对应 shell（互不串台）；`Ctrl+F` 宿主快捷键打开第二窗格搜索条、
    关闭保持焦点；第二窗格搜索命中/计数/next 高亮且不污染主窗格；切换回主窗格关闭旧搜索/清空高亮；根搜索回调作用于焦点
    主窗格、高亮不覆盖第二窗格、关闭清空；设置预览主题/字号同时应用两窗格，取消回滚同时恢复；
  - 返回首页两窗格 detach，重新进入工作区恢复布局/绑定/终端内容；新建标签默认单窗格并 detach 原分屏，切回分屏标签恢复双窗格，
    关闭后台单窗格标签不影响当前两窗格；
  - 关闭第二窗格：`close_session` 回收会话/TerminalSession、恢复单窗格/移除模板、active session 回到主窗格；关闭最后单窗格标签清理；
  - 移入现有标签会话：空窗格 choices 列出其它标签（上下分屏）；移入后原标签关闭合并、顶级标签/会话计数 1、焦点跟随移入窗格、
    两窗格各自唯一 attach（无同一 session 双绑定）、输入定向；关闭主窗格保留并提升剩余窗格为主窗格、旧会话 `close_session`、
    active session 切换、单窗格移除模板；
  - 模板持久化：方向/比例保存为 Vertical/0.65 双 Leaf；关闭标签清理模板；用落盘 prefs 模拟重启重开本地标签恢复根分屏
    （主窗格绑定 primary、第二窗格为空、方向/比例恢复、主终端就绪 attach 且 `term2-ready=false`）；无效 ratio 9.0 与超深 10 层
    (>8) 模板回退单窗格并清理；合法嵌套模板降级保留根分屏（两窗格上限）；图形 RDP 测试会话调用分屏被明确拒绝并 Toast 且保持单窗格；
  - 关闭整个分屏标签同时回收主/第二窗格两个服务会话、TerminalSession 与模板；阶段收尾无残留弹窗/标签/会话/终端。
- **阶段 8（原生文件对话框 / 命令面板与快捷键 / 关闭策略与托盘，49 项）**：
  - 命令面板：空查询展示全部 36 条必需命令、中文/英文关键词过滤（分屏 -> 4 条，含重置单窗格）、无匹配空结果/选中归零、清空 query 恢复；
    `command-selection-moved` 上下循环；Esc 关闭清空列表；Ctrl+K / Ctrl+Shift+P 打开，普通字符键不截获；上下键/Enter
    由 `handle_host_input` 驱动；查询 + Enter 执行打开设置；`Ctrl+,` 打开设置；命令面板打开时 `active_binding()` 为空，
    Esc 关闭后终端焦点恢复；右侧输入框聚焦时 Ctrl+B 不截获；
  - 执行代表命令：连接 Local Shell 创建真实会话，切换文件面板（与 Ctrl+B 等价），终端搜索，水平/垂直分屏与关闭分屏，
    浅/深主题切换并保存（再次切换恢复），保存/加载工作区 Prompt + 服务，新建连接打开编辑器，`PickFolder` 切换文件面板目录，
    导入旧版偏好文件（fake picker + `backend.import_legacy_preferences` 合并 + Toast 报告），退出应用在测试拦截下不真退出；
  - 原生对话框取消/错误：上传 fake `None` 不创建传输/不误报成功，fake `Err` Toast 明确错误且不创建任务，保险库导出取消
    原生保存框不启动异步导出且默认文件名 `jokershell-vault-export.json` 正确；`file_dialog` 单元测试覆盖 Windows 过滤器
    双 NUL 编码、空过滤器默认 `*.*`、控制字符清理、默认扩展名与 fake picker 注入/取消；
  - 关闭策略：关于页「直接退出 / 最小化到托盘 / 询问」写入 `native-preferences.json` 并回显，`effective_close_action(false)`
    将 Tray 回退 Ask；Ask 弹 ConfirmDialog（Windows 含第三按钮「最小化到托盘」、退出/取消），取消后会话/进程继续运行，
    确认退出走测试拦截路径；Quit 直接走退出路径不弹确认框；Windows 真实托盘 `Shell_NotifyIconW` 注册/清理回环成功，
    Tray 策略初始化真实托盘并隐藏窗口（测试后清理托盘），非 Windows 走回退 Ask；最后命令关闭当前标签完成收尾。

## 已知差异与限制 / 下一轮

- 视觉：使用「Microsoft YaHei UI」作为界面字体（Windows 中文清晰），图标为 24×24 矢量近似（Lucide 语义一致）；
  模态遮罩为深色半透明；未内置应用图标。
- 终端渲染/交互：已接入真实 `TerminalView`（中文/颜色/光标/回滚/搜索高亮/输入/IME 预编辑/Resize/DPI）。
  限制：终端 `line-height` / `cursor-style` 设置目前无法映射到 `slint-term` 公开 API（沿用其固定行高与核心光标样式）；
  `history_limit > 10000` 的历史由 vendored slint-term-core 原生回滚直接渲染（上限 100000 行）；
  多行粘贴确认框尚未接入（粘贴走括号粘贴编码，不静默破坏）；真实 SSH/Vim/tmux/微软拼音实体输入与剪贴板未做自动化验收；
  本轮 Windows 上 rustc 命令行接近 32K 限制时需 Cargo 内部 `__CARGO_TEST_FORCE_ARGFILE=1`（不改根配置）。
- 原生图形画布（RDP/VNC）：
  - 未对真实 Windows RDP 服务器或真实 VNC 服务器做端到端验收（本机未启动 `tests/docker` 中的服务）；
    selftest 使用真实服务帧桥 + 合成 `FrameUpdated` 覆盖协议与 UI 链路，不等价于真实远端认证/解码验收。
  - 输入映射限制：RDP 滚轮无 `InputEvent` 变体（后端 mapper 仅 0/1/2 按钮）故安全忽略；
    RDP 不发送 Unicode/IME 文本（只支持 US 布局可反推扫描码的字母/数字/标点/常用特殊键），
    非 US 布局/死键/输入法组合、数字小键盘独立键（NumLock/小键盘运算符）与部分特殊键未覆盖；
    VNC 可打印字符按 US 基键 keysym + 修饰键发送，非 ASCII 走 Unicode keysym（取决于远端 X 键表）；
    按键释放依赖 Slint `FocusScope.key-released`，窗口失焦/弹窗/标签切换另有显式 `release_all` 兜底；
    右 Alt（AltGr）在 Slint/winit 下可能映射为 AltRight，未单独验收。
  - 剪贴板：仅同步文本；`RdpClipboard` 仅活动图形会话写入系统剪贴板（测试关闭真实写入），
    本地 Ctrl+V 同步文本，无后台轮询自动同步（需按 Ctrl+V 触发）；文件/目录剪贴板由服务写入系统文件剪贴板，
    桌面目前只记录日志/Toast，未实现原生文件拖出按钮/OLE DoDragDrop 与拖入文件粘贴。
  - 性能：每帧整帧拷贝到 Slint `SharedPixelBuffer`（1080p ≈ 8.3 MB、4K ≈ 33 MB 拷贝 + alpha 归一化），
    无局部 ROI 上传/GPU 纹理优化；UI 泵 20 ms 节流；后台图形标签保留 `FrameSurface`（每个 1080p 会话约 8 MB）
    但只合成不构建 Slint Image；`GfxInbox` 每会话 128 包 / 48 MiB、全局 128 MiB 超限会清队列并请求全帧
    （不静默丢失，但短时间内可能多一次全帧请求）；`GfxHub` 每会话 `seq` 无丢包合并（仅 `FrameSurface` 脏矩形合并）。
  - 图形页设置（分辨率/帧率/解码/RDP 共享）现已真实读写并由共享服务热更新会话规格/采集帧率；「跟随窗口」时按 300 ms 去抖上报画布逻辑尺寸并尝试
    `resize_session_display`（RDP DisplayControl；服务器不支持时保持原尺寸等比缩放）；RDP 共享目录的实际驱动器重定向未在真实 RDP 会话中验收。
- 远程协议：SSH / RDP / VNC / Telnet / FTP / SMB 的真实连接与文件列表已接入服务调用路径，但 demo 环境没有可达
  远端（selftest 仅验证失败路径、Local 成功路径与合成图形帧）；SSH/FTP/SMB `DirListing`、会话状态/断线事件已接线但未对真实
  服务器验收；RDP/VNC 真实帧源与输入回放未对真实服务器验收。
- 文件面板：仅目录浏览/过滤/视图切换 + 单文件操作（新建文件夹/文件、重命名、删除、上传、下载、复制路径）；
  文件双击打开原生编辑器，目录单击进入/上级按钮返回；尚未绑定 Enter/Delete 键盘导航与右键上下文菜单（操作通过
  选中项 + 工具栏执行）；尚未实现树形懒加载（目录树为当前目录平铺缩进）、多选/批量操作、拖放上传/下载、
  同名冲突覆盖确认、压缩传输 UI、复制/移动多文件；远程操作已接服务调用但未对真实 SSH/FTP/SMB 服务器验收
  （FTP/SMB 的列表/上传/下载成功路径未实测）。
- 原生编辑器：本地真实读写/保存失败/二进制/大文件已自测；远端 `read_remote_file/ftp_read_file/smb_read_file` 与
  `write_remote_file/ftp_write_file/smb_write_file` 仅接入调用路径，未连接真实远端验收；未实现语法高亮、
  行号随自动换行精确对齐（长行自动换行时 gutter 仍按逻辑行）、查找替换、撤销重做。
- 传输中心：已实现真实 `list_transfers` 轮询/事件刷新、暂停/继续/取消/重试/清除与本地任务成功路径；
  远程 SFTP/FTP/SMB 传输仅接入服务调用路径（未对真实服务器验收），无拖放添加传输/限速/并发设置 UI。
- SUDO：已完成密码 PromptDialog/`enable_sudo`/`SudoStateChanged` 状态显示与失败安全；仅 SSH 会话显示入口，
  未对真实 SSH 服务器验证 sudo sftp-server 提权成功路径与 NOPASSWD 场景。
- 多窗格分屏（本轮新增，仅 `desktop/**` 实现）：
  - 仅支持**两窗格**（固定主窗格 + 一个第二窗格），不支持递归/多级分屏或跨窗口拖动转移；`PaneTemplate` 合法嵌套模板
    会降级只保留根分屏方向/比例（主窗格绑定 primary，第二窗格为空）。
  - 第二窗格仅支持新建本地终端或移入其它**顶层单窗格终端标签**；含已连接分屏的源标签、图形会话（RDP/VNC）明确拒绝；
    空窗格选择器不枚举已保存连接 profile 直接连接（需先在首页/新建标签打开再移入），也不列出图形标签。
  - 关闭主窗格时若第二窗格为空则无会话可提升，按关闭整个标签处理；关闭整个标签会移除该 profile 的布局模板
    （不保留“已关闭标签”的模板）；同一 profile 同时打开多个顶层标签时仅首个恢复模板，其余默认单窗格。
  - 窗格标题条关闭/分屏/空窗格按钮、分隔条拖动与焦点切换均为真实 Slint 回调路径；selftest 通过回调驱动比例/焦点/几何/
    模板并验证真实双 Local shell 输入/搜索/PTY fit/Resize 去重，但未模拟真实鼠标拖动事件与 125%/150% 实机窗口交互
    （已用 `--scale 1.25/1.5` 截图验证物理尺寸渲染）；真实 SSH/图形分屏未验收，图形会话明确禁用第二窗格。
  - 第二窗格文件/AI/监控/右侧面板仍归属主窗格（只有主窗格标签驱动右侧面板与文件面板）；两窗格共享全局外观/终端设置。
- 工作区：`load_workspace` 调用服务发送 `SetLayout`，但桌面 UI 不自动重新打开标签（仅提示「请重新打开对应连接」）。
- 右侧面板：监控 / AI 助手 / 端口转发 / Agent 转发 / SUDO / 传输中心均为真实功能。限制：
  监控的 SSH 路径依赖远端 Linux `/proc`（Windows OpenSSH 无指标数据时显示说明）；本轮环境未连接真实 SSH 服务器，
  selftest 通过真实 Local 会话指标、注入 payload 与合成 SSH-ready 会话覆盖映射/表单/确认链路，未验收真实远端转发与
  工具执行；AI 未连接真实厂商模型（Echo 全链路真实经过服务 runtime，OpenAI/Anthropic/Ollama 仅验证配置保存与测试
  调用路径），pending-confirm 在无真实等待者时返回明确错误；`list_agent_identities` 未在 UI 中展示；
  `workspace-forward` 截图使用不可达 demo SSH，真实展示未就绪说明与禁用表单。
- 设置中心：MCP HTTP 的真实监听启动/停止仅验证关闭状态应用、停止与 Token 轮换/查看，selftest 未绑定实际端口以避免冲突；
  外部 MCP 真实服务进程连接/工具调用未做端到端验收（仅验证保存/重开/校验/错误连接/取消回滚，不伪造外部进程）；工具列表展开 UI
  已接线但无真实工具数据截图；MCP 手动调用单个工具表单未实现；保险库加密导出的导入恢复/自动锁定策略留待后续；
  在线更新未接入（按钮明确提示手动更新），打开数据目录/日志目录依赖系统 explorer；清理配置已真实读写并传给服务，
  具体 SSH 服务端自动擦除行为由服务端会话流程执行。
- 原生文件对话框：Windows 使用经典 `GetOpenFileNameW/GetSaveFileNameW/SHBrowseForFolderW`（阻塞式、文件/文件夹对话框样式取决于系统，
  未接现代 IFileOpenDialog/多选）；macOS 用 `osascript`（未把 `filters` 映射为 AppleScript UTI 类型过滤，仅标题/默认名生效）；
  Linux/BSD 依赖系统安装 `zenity` 或 `kdialog`，缺失时明确报错；原生对话框在 UI 线程短暂阻塞（不弹真实系统框的自动测试通过
  fake picker 覆盖）；文件夹选择入口为命令面板「选择本地文件夹并在文件面板打开」，上传仍按单文件选择（服务本地复制不递归目录）。
- 命令面板与快捷键：命令为内置静态 36 条列表（已含会话/面板/分屏/设置直达/快捷键总览；不支持模糊拼音/最近使用排序/自定义命令）；全局快捷键支持自定义录制与冲突校验（`NativePreferences.shortcuts.custom`）
  （未做 macOS Cmd 映射，也无用户自定义改键接线到命令面板）；Ctrl+K/Ctrl+, 全局生效，Ctrl+B 仅工作区非输入焦点；保存/加载
  工作区仍复用 PromptDialog 文本输入（加载需输入已保存名称，未做下拉选择）；退出命令在 selftest 通过注入抑制标志验证。
- 关闭策略/系统托盘：真实托盘仅 Windows 实现（`windows-sys 0.59` 离线缓存依赖，隐藏 Win32 消息窗口线程 + `Shell_NotifyIconW`），
  macOS/Linux 不可用并回退 Ask；失败时（`Shell_NotifyIconW`/窗口创建失败）Tray 策略回退 Ask 不丢窗口；托盘使用系统默认应用图标，
  未实现气泡通知/启动即最小化/登录自启动；Tray 模式隐藏窗口后服务/终端会话继续运行，仅右键菜单「退出 JokerShell」或命令面板退出
  真正关闭；`on_close_requested` 的 Ask/Tray 路径经测试 hook 与托盘真实注册回环验证，未自动化模拟真实鼠标点击托盘图标/菜单。
- 「更多」菜单导入连接仅支持合并模式（服务支持的 `replace` 模式未暴露 UI）；导出路径固定 `<data>/export/`。
- 更新器、双击标题栏最大化等系统手势尚未实现；标签关闭无撤销窗口。
- 全局红线：未修改 `app/**`、`ui/**`、`crates/**`、根 `Cargo.toml`/`Cargo.lock`；本轮（分屏 + 文件对话框/命令面板/关闭策略与托盘）
  改动仅限 `desktop/**`（`src/{app,terminal,main,selftest,file_dialog,tray}.rs`、`ui/app.slint`、`ui/types.slint`、
  `ui/components/{workspace,terminal_host,command_palette,settings_pages,dialogs,icon}.slint`、`desktop/Cargo.toml` 与其 lock
  增加 Windows 目标 `windows-sys 0.59` 离线缓存依赖、README 与 screenshots；未提交 git）。


## 交互对齐增量（2026-12-22 晚）

- **全局快捷键与录制**：新增 `src/shortcuts.rs`（与 `ui/src/lib/shortcuts.ts` 对齐）：支持 Ctrl+T / Ctrl+W（终端外）/ Ctrl+Shift+W / Ctrl+Shift+T 撤销关闭 / Ctrl+Tab / Ctrl+Shift+Tab / Ctrl+1…9 / Ctrl+Shift+D / Alt+方向键 / Ctrl+Shift+/ / Ctrl+Shift+Q / Alt+F4（独立窗口接回主窗口）；终端/图形焦点按 inTerminal 分档；输入框聚焦时放行；`Ctrl+K` 与 `Ctrl+Shift+K` 打开命令面板（终端内 plain Ctrl+K 保留给 shell；同时保留原生 `Ctrl+Shift+P` 兼容）。
- **快捷键总览与设置页**：`components/shortcut_help.slint`（Ctrl+Shift+/，按全局/终端内/终端外分组、Esc/遮罩/X 关闭）；设置→快捷键页为真实可编辑表格，支持点击「修改」录制、冲突（自定义/内置/固定）拒绝提示、Esc 取消录制、恢复默认并持久化到 `native-preferences.json`。
- **命令面板扩展**：36 条命令，新增重新连接/关闭其它标签/撤销关闭/切换上下会话/返回工作区/打开 AI·保险库·终端·外观设置/快捷键总览/监控·AI·转发·收起面板/重置单窗格等；「打开设置」定位到 AI 设置页。
- **关闭标签撤销**：`close_tab` 进入 8 秒撤销窗口（保留 Session/终端绑定与服务会话），Toast 带「撤销」按钮并可点击，Ctrl+Shift+T 或命令面板可恢复；到期/关闭窗口/退出时真正关闭服务会话；撤销栈最多 10 条。
- **对话框交互**：PromptDialog 自动聚焦/Enter 提交/Esc 关闭/右上 X/分组 choices 列表；ConfirmDialog 支持第三动作主按钮、复选行（关闭窗口「记住我的选择」）、danger 样式切换与 Esc；ConfirmDialog 图标与危险色可切换；导入连接改为先确认「替换现有 / 合并到现有」双动作；连接编辑器 Esc 关闭、关闭窗口询问带「记住我的选择」（直接退出/最小化到托盘持久化关闭策略）。
- **右键上下文菜单**：新增 `MenuRow/MenuItem` + `components/context_menu.slint` + `Inner.ctx_menu`（键盘 ↑↓/Enter/Esc、鼠标 hover/pick、视口钳制、玻璃样式、header 卡）：首页连接卡片（连接/编辑/复制连接/收藏/移动到分组/复制到分组/删除确认，含分组二级列表与「输入分组名」弹框）、自定义分组（在此分组新建连接/重命名/删除）、首页空白（新建/导入/刷新）；工作区标签（关闭/关闭其它/关闭右侧/关闭全部/在新窗口打开/复制 IP/新建终端标签页）；文件列表（进入目录/内置编辑器打开/系统程序打开/文件管理器打开/终端 cd/发送路径到终端/新建目录/新建文件/上传/下载/复制文件名/路径/重命名/删除/刷新）；终端（复制选中/粘贴/全选/清屏/搜索/重置字号/服务端修改占位）。
- **首页键盘导航**：↑↓ 在连接卡片间移动焦点（高亮描边）、Enter/Space 连接、F2 编辑、Delete 删除确认、Esc 清除焦点。首页存在后台会话时顶部显示紧凑标签条（切换/关闭/新建标签、返回工作区）。
- **连接编辑器高级字段**：认证方式新增 SSH 自动/私钥（单私钥内容 + 口令）；新增串口波特率/数据位/停止位/校验/流控；RDP 色彩深度/分辨率/帧率/受限管理员；VNC 用户名密码认证/TLS 策略；FTPS/信任无效证书；SMB 共享名/WMI；SSH 代理（直连/SOCKS5/HTTP 主机端口用户名密码）、隐私登录、登录即清、兼容算法、Agent 指纹、客户端标识、初始化命令；打开编辑时从真实 ProfileDto 回填，保存时按表单值写回；NT hash 归一化校验（32 位十六进制，支持 `$NTLM$:`/`0x`/分隔符）；新建保存成功后自动打开连接（「保存并连接」）；新建分组不在当前分组时自动切换视图；编辑时密码/私钥留空保留原凭证。
- **终端**：plain Ctrl+C 恢复为 SIGINT（不再被复制拦截，复制用 Ctrl+Shift+C/Ctrl+Insert）；多行粘贴确认框（含「以后不再提示」写回设置）在宿主层拦截 Ctrl+V/Ctrl+Shift+V/Shift+Insert 并复用 ConfirmDialog；终端右键菜单经 HostEvent::ContextMenu 打开；win32 本地回滚提升至 100000 行。
- **其它**：文件编辑器 Esc（脏则确认）/Ctrl+S；编辑器高级字段三元回填测试；`--fresh`（截图不注入 demo 种子，用于首次启动 VaultSetupDialog 截图）与新预览视图 `shortcuts-help` / `home-context` / `home-session` / `workspace-tab-context`；`--selftest` 876 项断言（离线）、49 项单元测试全部通过。
- **仍未对齐/未完成（已被文末第二轮增量更新）**：文件面板拖放/压缩；文件编辑器专用高亮渲染与最大化；AI 粘贴截图与工具结果折叠、模型下拉；图形拖出/同步剪贴板工具条；在线更新真实 Release 端到端；多平台打包与真实远端验收。


## 第二轮增量（2026-12-22 晚，最新，覆盖上文旧限制）

- **文件面板**：真实懒加载目录树（展开/折叠/缓存/过滤保留命中祖先/远端异步目录 token 防串台）；面板键盘焦点 Esc/F2/Delete/F5/Ctrl+F；右键菜单；隐藏文件开关、排序四态（名称/大小，目录置顶）、折叠全部、路径面包屑跳转、属性弹框（名称/路径/大小/类型/协议，复制文件名/路径）。
- **文件编辑器**：接入 `jsh-app-service::preview::inspect_file`，支持文本/JSON 美化与压缩/编辑与预览/查找面板（Ctrl+F、命中计数、上一下一个）、PNG/JPEG/GIF/WebP/BMP/ICO 图片预览、HEX 只读、ZIP/TAR 等压缩包与嵌套条目浏览（只读）、返回上一层。
- **设置中心**：侧栏搜索真实过滤（页面/分组可见性、无匹配提示、清除）；弹窗八向拖拽缩放/最大化/标题栏双击切换/最小 720×520/尺寸持久化 prefs；头部「未保存」徽标。
- **MCP**：外部服务器资源范围（允许主机/工具/拒绝工具/最高风险）编辑、回填与落库；手动调用工具表单（仅已连接服务器、参数必须为 JSON 对象、服务返回 RequiresConfirmation 时弹本机确认框，确认仅当前进程有效，取消返回 Cancelled）；5 类客户端模板（Claude Desktop / Cursor / Cline / VS Code / 通用 JSON）与 内置 HTTP / 独立 stdio 模式切换；HTTP 授权热应用静态/实时逻辑已在服务层接通。
- **AI 助手**：图片附件（文件选择 PNG/JPEG/WebP/GIF，≤4MB，最多 4 张，缩略图预览与移除，空文本带图发送补默认提示词，成功后清空；状态按会话隔离）；工具结果摘要默认折叠、点击展开/收起；获取模型结果展示可点击列表并回填模型草稿（切换供应商清空）。
- **命令面板**：新增逐会话动态命令「切换到会话：<name>」（Ctrl+1..9 提示）、分组标题（`show-group`）、鼠标悬停选中、选中项滚动入视野（`command-scroll-y`）、Tab 焦点陷阱；关闭后焦点还原保持。
- **Toast / 活动中心**：Toast 堆叠（最多 5 条、TTL 过期清理、逐条动作与关闭）；活动中心（错误自动入列、信息记录、复制全部/单条、清空、Esc 收起、状态栏计数与错误色）。
- **传输中心 / 监控**：按进行中/已暂停/历史分组与组头计数、刷新按钮、复制错误、不可续传提示、底部说明；监控面板复制数据来源主机名。
- **图形工具条**：RDP 图形会话右上角新增「同步剪贴板」（文件列表优先/其次文本，与远端一致去重提示）与「拖出文件 (N)」（已接收远端文件写入本机文件剪贴板，可粘贴到资源管理器）。
- **在线更新器**：新增 `desktop/src/updater.rs`（独立于 Tauri）：GitHub Releases 检查、semver 预发布比较、平台安装包匹配、HTTP(S)/SHA256 强制校验、流式下载进度、临时目录 staging、Windows NSIS 静默覆盖参数、macOS/Linux 打开安装包、打开外部链接；UI 状态栏「更新 vX」、启动 1.5s 静默检查、启动横幅（可关闭）、更新弹框（说明/大小/进度条/错误/安装版·免安装版提示/GitHub Release 按钮）、关于页检查状态与打开更新面板。5 项单测；selftest 使用 mock 检查结果，不访问真实 GitHub。
- **验证**：`cargo build --release --offline --manifest-path desktop/Cargo.toml` 成功零 warning；`cargo clippy --release --offline --all-targets -- -D warnings` 通过；`cargo test --release --offline --manifest-path desktop/Cargo.toml` **49 passed**；`jokershell-desktop.exe --selftest` **876 passed / 0 failed**；`cargo test --offline --locked -p jsh-app-service` **149 passed + 1 doc-test**；`cargo test --release --offline --manifest-path crates/jsh-terminal-view/Cargo.toml` **18 passed**；`cargo fmt --check` 通过。
- **本轮仍未完成/未验证**：文件面板树节点拖出与真实资源管理器拖放验收、压缩上传/下载/目录递归下载真实服务器验收；编辑器语法高亮/Markdown/CSV/SVG 专用渲染、复制全文/地址、最大化；图形画布拖入遮罩与真实鼠标拖出窗口手势（工具条为写入文件剪贴板）；在线更新真实 Release 下载/校验/安装端到端（mock/单测之外未对真实 GitHub 与 NSIS 安装包验收）、签名校验；真实 SSH/SFTP/FTP/SMB/VNC/RDP 服务器与真实 LLM 厂商联调；macOS/Linux/ARM64 实机与托盘；NSIS/签名/公证；本轮新增 UI 视图的截图重生成。
