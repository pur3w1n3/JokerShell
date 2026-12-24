# JokerShell 原生桌面迁移状态

> **2026-12-23 发布阻塞**：[普通启动操作复核](15-native-interaction-review.md)在 Windows x64 复现主窗口本地和 SSH 终端无法键入命令、复制 SSH 会话断开原连接、测试结果不可见、留空名称无法保存、文件写错目录。截图模式的输入路径不同。下文保留原阶段记录，完成声明需按普通入口重新验收。另见[迁移缺口清单](14-native-migration-gaps.md)和[第一轮复核](13-native-migration-review.md)。

> 原生技术栈：Rust + Slint 1.19.1（Winit + Skia CPU）、共享服务 `crates/jsh-app-service`、终端视图 `crates/jsh-terminal-view` + vendored `vendor/slint-term-core`（支持 100000 行回滚历史）、图形视图 `crates/jsh-frame-view`、原生偏好 `crates/jsh-prefs`。旧版 Tauri + React + WebView2 的 `app/`、`ui/` 保持可构建、可回退；原生入口位于 `desktop/`。

## 最新验证

- Windows x64 本机 Release 构建成功；`cargo fmt --manifest-path desktop/Cargo.toml -- --check` 通过；`cargo clippy --release --offline --manifest-path desktop/Cargo.toml --all-targets -- -D warnings` 通过。
- `jokershell-desktop.exe --selftest`（离线）：**`SELFTEST_SUMMARY passed=876 failed=0`**；带真实协议环境（`JSH_IT=1`）：**`SELFTEST_SUMMARY passed=903 failed=0`（全部可选真实目标可用时：SMB 开启 / 本地 LLM / 工具调用 / 在线更新；GitHub 限流时更新跳过为 899）**。
- `cargo test --release --offline --manifest-path desktop/Cargo.toml`：**49 passed / 0 failed**（含在线更新器 SHA-256/NSIS、托盘命令映射、快捷键、窗格树/模板、图形坐标映射、多选文件对话框等单测）。
- 共享服务与终端视图的既有测试仍可按 workspace 单独运行（`jsh-app-service` 142+1 doc、`jsh-terminal-view` 18）；本轮新增服务导出类型 `TestConnectionResult: Debug + Clone`。

| 检查 | 结果 |
|---|---|
| `cargo fmt --manifest-path desktop/Cargo.toml -- --check` | `FMT_OK` |
| `cargo build --release --offline --manifest-path desktop/Cargo.toml` | 成功 |
| `jokershell-desktop.exe --selftest` | 离线 `passed=876 failed=0`；`JSH_IT=1` 真实联调 `passed=903 failed=0`（可选目标受限时相应减少） |
| `cargo test --release --offline --manifest-path desktop/Cargo.toml` | 49 passed |
| `cargo clippy --release --offline --manifest-path desktop/Cargo.toml --all-targets -- -D warnings` | 通过 |

## 已完成并对齐现版的主要能力

### 窗口、主题与首页
- 液态玻璃/毛玻璃面板、四套背景预设、强调色预设、字体/缩放/紧凑模式、吉祥物（新版科技极客风 SVG）与入场/状态动画；Slint 原生窗口与标题栏。
- 首页连接列表/分组/筛选/搜索/排序、键盘导航与紧凑标签条、多选/右键菜单/收藏/最近使用；首次启动强制主口令弹窗（含确认输入框与风险确认勾选）、解锁/锁定/保险库状态。
- 全局快捷键设置/录制/冲突校验/总览弹窗；命令面板 36 个静态命令 + 逐会话动态切换命令、分组标题、悬停、滚动、Tab 陷阱。
- 全局状态栏、Toast 队列（最多 5 条、TTL 过期、错误样式、撤销动作）、活动中心（最多 200 条，自动入列错误与显式操作记录）。
- 在线更新器独立模块：GitHub Release 检查、semver、平台资产匹配、HTTPS SHA256SUMS 强制校验、流式下载、staging 校验、Windows NSIS `/P /UPDATE /R /D=` 以及 macOS/Linux 安装包打开；启动横幅、状态栏更新按钮、更新弹框/关于页。selftest 使用 mock；另有 `JSH_IT_UPDATE` 门控的真实 Release 检查与 NSIS 下载 + 官方 SHA-256 校验。

### 会话、终端与窗格
- 真实共享服务连接（SSH/RDP/VNC/Telnet/FTP/SMB/串口/本地；SSH/FTP/SMB/VNC/Telnet/RDP 已在真实目标验收），连接/断开/重连、标签关闭 8 秒撤销、会话复制、复制 IP、分屏（递归窗格树、空窗格选择器、多窗格布局模板、拖拽分隔条、跨窗口迁移；比例夹紧 5%–95% 与旧版一致，最多 4 窗格受原生 4 槽位限制）。
- 原生终端视图渲染、键盘/鼠标/滚轮/选区/复制/IME、终端内搜索（高亮/下一个/上一个）、选区摘要（已选行数/字符数）、100000 行历史上限、超过 10000 行不再降级归档、滚动查看历史；18 项终端视图测试。
- 会话工具栏：重新连接、复制会话、复制 IP、记录/搜索快捷键；**会话录像开关与 REC 状态条**（服务持久化、每秒刷新 `REC <路径> · <字节> B`）；SSH Agent 转发开关（持久化、对新建连接生效）。
- 标签栏 OS 图标（Linux/Windows/macOS）、状态圆点（连接中/失败/断开）、后台输出/等待输入圆点与**双击标签返回连接管理**。
- **SSH 断联自动重连与内联错误横幅**：按 1.5/3/5/8/12/15 秒指数退避最多 6 次原地重连（复用同一 sid/标签/终端缓冲）；横幅显示重试/编辑连接/关闭/忽略，手动重试立即取消倒计时并重连。
- 终端配色主题/字体/行高/回滚设置、设置页搜索/明暗筛选/统计与 ANSI 色条预览、选择与保存；OSC 133/633 等待输入指示（标签圆点 + 终端头「等待输入」徽标）与 Zmodem/trzsz 检测提示（只提示，不改写字节流）；保守的终端智能护眼着色（仅完整纯文本行；ANSI/TUI/未完成行透传；覆盖提示符/命令、dir、ls -l、日志级别、HTTP、时间戳、URL、IP、哈希、键值、路径、引号、数字）；工作区终端配色快选弹层（6 快速组合 + 28 主题，即时生效并持久化）；设置侧栏搜索过滤、空结果/清除、设置弹窗八向缩放/最大化/尺寸持久化与未保存徽标。
- 连接编辑器完整高级字段：认证方式、私钥内容与口令、域、隐私/登录即清/旧算法、客户端标识、初始化命令、色深、RDP 分辨率/FPS、SMB 共享与 WMI、VNC 用户名认证与 TLS 策略、FTPS、串口参数、代理、Agent 指纹；支持主私钥/附加私钥/证书从文件载入、附加私钥/证书列表、跳板机链（手填或 profileRef 引用，可显式清除）、一次性 OTP；**新增「测试连接」异步按钮，返回成功/失败摘要、耗时与逐步握手/认证日志**。
- AI 助手：会话时间线、输入/发送/停止、工具结果摘要默认折叠、思考字数统计、图片附件（原生多选文件、Windows 剪贴板截图粘贴、PNG 预览、4MB/4 张限制、按索引移除、空文本带图发送）、模型列表获取/点击回填/切换供应商清空、设置页 AI 表单/策略/预设/测试。
- MCP 设置：服务器增删改、资源范围编辑、手动调用工具表单与确认流程、5 类客户端模板（Claude Desktop/Cursor/Cline/VS Code/通用）HTTP/stdio、MCP 连接/断开/工具列表；原生桌面新增 `--mcp-server` stdio 服务端模式（与旧版对齐，复用共享服务授权/审计与工具实现）。

### 文件面板、编辑器与传输
- 文件面板：真实懒加载目录树与列表、隐藏文件开关、排序四态、折叠全部、路径面包屑跳转、属性弹框（复制文件名/路径）、右键菜单、键盘操作（Esc/F2/Delete/F5/Ctrl+F）、SFTP/FTP/SMB 新建/重命名/删除/上传/下载、复制路径。
- SFTP 压缩上传/下载（`UploadCompressed`/`DownloadCompressed`）、FTP/SMB 目录递归上传/下载（`UploadDir`/`DownloadDir`）、SUDO 四态 UI 与点击探测、SMB 受限管理员状态/确认写入/回读 UI。以上路径已在 WSL docker 测试目标上真实验收（见下文）。
- 系统级拖入：Winit `HoveredFile`/`HoveredFileCancelled`/`DroppedFile` 事件过滤、动态拖入遮罩提示、落盘排队处理；本地文件复制、SFTP/FTP/SMB 上传（目录按协议压缩或递归上传）、RDP 图形会话发送 `ClipboardFiles`，按最近光标位置映射远端帧坐标先点击聚焦，再发送 Ctrl+V 扫描码序列。
- 文件面板系统拖出：本地文件行左键拖动超过阈值调用 OLE `start_file_drag`，失败回退写入系统文件剪贴板；目录/远端文件给出对应提示。RDP 图形工具条：同步本机剪贴板（文件优先/文本/去重）、远端文件列表写入本机剪贴板；**RDP 自动剪贴板每 1 秒轮询本机文件/文本并同步到远端，带远端回声抑制与重复内容去重**。
- 文件编辑器统一 `inspect_file`：文本/JSON/HEX/图片/压缩包/SVG；编辑/预览/彩色高亮三视图；查找条；JSON 美化/压缩；带行号视图；Markdown 富预览行模型（标题层级/列表/引用/代码块/分隔线，行内强调与链接清理）与纯文本导出、CSV/TSV 对齐文本与真实表格网格视图（表头/斑马纹/横向滚动）、SVG 渲染；自动换行、最大化、复制全文/地址；压缩包嵌套浏览；只读保护与保存。
- **彩色词法语法高亮**：按行最多 8 段 token（关键字/字符串/注释/数字/标点/普通）分段颜色渲染，支持 Rust/C/JS/TS/Python/Shell/SQL 常见关键字、单双引号与反引号字符串、`//` 与行首 `#` 注释、数字与标点。
- 传输中心：分组（进行中/已完成/失败）、暂停/继续/取消/重试/清除、刷新、复制错误、不可续传提示；监控面板真实指标与复制主机名。

### 截图
- 既有 56 项 1440×903 / 960×600 视图截图。
- 新增生成：`desktop/screenshots/settings-mcp-editor-1440x903.png`、`settings-ai-models-1440x903.png`、`update-modal-1440x903.png`、`activity-center-1440x903.png`。
- 本轮新增生成：`workspace-term-picker-1440x903.png`、`editor-json-tree-1440x903.png`、`editor-csv-table-1440x903.png`、`editor-markdown-1440x903.png`、`workspace-local-1440x903.png`、`workspace-ssh-1440x903.png`、`workspace-rdp-1440x903.png`（37 个 `--view` 视图均有 1440×903 截图）。
- 近期新增场景（连接测试日志、录像态、编辑器彩色高亮等）尚未重新生成截图。

## 本轮（最新）新增

- 连接编辑器「测试连接」：后端异步调用 `AppService::test_connection`（25 秒超时、token 过期丢弃），按表单协议/认证/私钥/代理/域/SMB/VNC/FTPS 等字段组装 `TestConnectionInput`；弹窗内展示成功/失败状态与逐步日志；连接打开/关闭重置状态。
- RDP 自动剪贴板同步：`graphics::maybe_poll_rdp_clipboard` 每秒检查本机剪贴板（文件优先、文本兜底），文件列表/文本去重，远端写回本地时记录快照抑制回声；手动「同步剪贴板」按钮保持强制同步语义。
- 连接编辑器多私钥/证书、跳板机链与 OTP：新增 `ExtraKeyRow`/`JumpHostRow` UI 模型、增删改回调、保存校验（私钥 PEM/OpenSSH 格式、跳板机主机/用户/端口/认证、profileRef 引用与显式清除）及 `TestConnectionInput` 带入跳板机链。
- 新增 selftest：
  - 「连接编辑器测试连接：异步返回结果与逐步认证日志」（以 LOCAL 协议走真实异步服务）。
  - 「连接编辑器草稿模型：附加私钥/证书、手填与 profileRef 跳板机、移除行」。
  - 「多私钥+证书、跳板机链与一次性 OTP 保存/写入生效并清理测试连接」。
  - 「失败会话显示工作区内联错误横幅文本」「错误横幅「编辑连接」打开当前连接编辑器」「错误横幅忽略后隐藏提示并保留标签」「SSH 意外断联进入连接中并显示第 1/6 次退避自动重连横幅」。
  - 「RDP 自动剪贴板同步：文本变化发送、重复轮询与远端回声抑制」（注入快照，不读写真实系统剪贴板）。
- 自测总数增至 **876**（离线）。

## 仍未完成 / 未验收（阻塞或待实机）

- **已完成的真实协议联调**（`JSH_IT=1`，WSL docker + RDP 虚拟机）：`SELFTEST_SUMMARY passed=903 failed=0`，报告：
  SSH/SFTP 读写与终端回显、传输中心上传/下载任务、SUDO、服务端审计面对话框修改/回滚、目录压缩上传/下载；FTP 列目录/读写/删除与目录递归上传/下载；FTPS（显式 TLS）列目录/读文件；SMB 共享读写与目录递归上传/下载；SMB 受限管理员状态（对 192.168.90.139:445 只读查询，结果 Enabled/已启用）与受控开启回读（`JSH_IT_SMB_RAM_ENABLE=1`，目标已启用时幂等写入，回读 after=已启用、changed=false）；Telnet 连接与命令回显；VNC 真实帧 + 键盘；RDP（192.168.90.139）真实帧 + 键盘；本地 Ollama LLM（qwen2.5:0.5b）测试连接、AI 提示词流式响应与真实工具调用闭环（`JSH_IT_OLLAMA` + `JSH_IT_AI_TOOLS`，工具为内置 stdio MCP 服务的 list_sessions；云端厂商仍需 API Key）；真实 GitHub Release 检查、NSIS 安装包下载与官方 SHA256SUMS 校验（`JSH_IT_UPDATE` + 代理）。容器与运行方式见 `desktop/README.md` 与 `desktop/tests/lab/`。
- **仍未验收**：云端 LLM 厂商（需要用户 API Key；本地 Ollama 已完成真实联调）、NSIS 安装执行与重启（安装包已真实下载并通过官方 SHA-256 校验；本机无 makensis，且覆盖安装会替换运行中的程序）、实体 Windows 系统剪贴板/OLE 拖放/系统多选对话框（自动化会话剪贴板被其它进程占用，交互式桌面可用 `JSH_IT_CLIPBOARD=1` 复测）、AI 工具调用的真实模型闭环。
- **跨平台发布**：Windows ARM64、macOS Intel/ARM64、Linux x64/ARM64 未实机运行/打包；macOS/Linux 托盘未实现（回退关闭询问）；macOS Cmd 映射未验证；代码签名/公证未做；本机缺 `makensis`，未生成正式 NSIS 安装包与发行资产。
- **连接/会话能力缺口**：Agent 身份多选已接入（列表来自 ssh-agent，可勾选/取消，保存为指纹筛选串）；登录即清已加二次确认弹框，测试连接成功后也会执行服务端登录记录清理（真实 SSH 目标已验收）；SSH 服务端登录审计修改对话框已接入（状态查询、两段式确认动作、刷新与错误回显；成功路径需真实 SSH 目标验收）；终端配色快选面板已补齐；后台输出/等待输入圆点与 Zmodem 提示已接入。
- **交互与编辑器缺口**：标签已支持拖出标签栏分离为独立窗口、横向拖拽交换相邻顺序（tab-move），独立窗口内纵向拖出标签栏合并回主窗口（tab-drag-ended）；编辑器 JSON 树（折叠/展开全部/检索/复制值/复制节点）、图片按钮与滚轮缩放/平移/1:1/旋转/棋盘·深色·浅色背景/重置、压缩包内文件名检索与压缩率列已实现并自测（Markdown/CSV 已提供富预览与真实表格）；彩色高亮为轻量词法分段（最多 8 段/行，已支持跨行块注释与三引号字符串）。
- **图形缺口**：RDP 拖入遮罩已按视口命中并裁剪到面板；画布拖出边界手势已接入（OLE 失败回退剪贴板）；VNC Ctrl+V 粘贴已按 Clipboard 事件发送并去重（注入剪贴板自测）；拖入/拖出/自动剪贴板仍缺真实 Windows 人工验收。
- **真实环境已验收**：SMB 受限管理员状态与受控开启、SUDO、FTP/SMB 目录递归、SSH 压缩传输、传输中心、本地 Ollama LLM、GitHub Release 检查与 NSIS 下载校验；AI 剪贴板截图/多选仍需人工验收。
- **截图**：37 个视图均有 1440×903 截图；连接测试日志、录像态等动态状态截图仍可补。

## 多平台打包 / 托盘 / 签名状态

| 平台 | 构建/测试 | 打包 | 托盘 | 签名 |
|---|---|---|---|---|
| Windows x64 | 本机 Release 构建、selftest、真实协议联调、49 项单测、clippy/fmt 通过 | `package.py` 实现 NSIS；本机无 `makensis`，未生成安装包 | 已实现（Win32 `Shell_NotifyIconW`），单测覆盖菜单映射 | 未实现 Authenticode |
| Windows ARM64 | CI 目标定义（`aarch64-pc-windows-msvc`），未实机 | NSIS（未验证） | 同 Windows | 未签名 |
| macOS Intel / ARM64 | CI 目标定义，未实机 | `package.py` 生成 dmg；签名/公证走可选 secrets | 未实现（关闭策略回退为询问） | 代码签名 + notarytool 钩子已存在，无证书/secrets 时生成未签名包并记录 `signed=false` |
| Linux x64 / ARM64 | CI 目标定义，未实机 | `package.py` 生成 deb | 未实现（回退询问） | 未签名 |

- 测试渠道工作流：`.github/workflows/native-desktop.yml`（六目标矩阵、只上传 workflow artifact、`retention-days: 1`、不创建 Release、不写正式更新源）。
- `python scripts/native/check_workflow.py` → **RESULT: PASS (83 checks)**。
- `python scripts/native/build.py preflight --target x86_64-pc-windows-msvc` → **READY: package=jokershell-desktop bins=['jokershell-desktop'] workspace=standalone**。
- 阻塞原因：没有 macOS/Linux/Windows ARM64 实机或 runner，也没有代码签名证书/公证账号；macOS/Linux 托盘需要平台专用代码且无法在本机验证。

## 说明

- 所有修改均未 commit / push；`desktop/` 及大量迁移文件仍为未提交工作树改动，请勿清理。
- 文档中的计数以本轮实际命令输出为准：离线 `SELFTEST_SUMMARY passed=876 failed=0`、真实联调 `passed=903 failed=0`、桌面单元测试 49 passed、fmt/clippy 通过。
