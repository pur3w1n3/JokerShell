# 能力矩阵

> 口径：只列当前版本实际可用的能力，不以「规划中」充数。图例：
> ✅ 已交付并通过验证 · 🚧 部分可用 / 仅特定协议 · 占位 = 入口存在但明确报错，不静默降级。

## 1. 模块交付状态

| 阶段 | 模块 | 状态 | 验证 |
|---|---|---|---|
| 0 契约与骨架 | workspace / jsh-core / jsh-protocol / jsh-session / jsh-store（v1 Slint UI 已废弃并归档） | ✅ | Tauri 2 + 系统 WebView 窗口启动（React/TS 前端在 `ui/`） |
| 1 SSH 终端核心 | jsh-ssh(russh,ring) / jsh-pty / 终端网格 / app 主链路接线（EventBus Command） | ✅ | OSC 7/133 单测 + 假 SSH server wire 测试 + app `--smoke` + Docker 真机 `--ssh-connect` |
| 2 文件与传输 | jsh-sftp(FileSystem) / 传输队列 / 统一传输中心（进度、暂停/恢复/取消/重试、续传、历史）/ SUDO 探测 / React 文件面板（SFTP） | ✅ | 单测 + app `ListDir`/`StartTransfer` 事件接线 + 注册表状态机/节流/终态去重单测 |
| 3 转发 | jsh-forward（L/R/D 完整数据通道，R 含入站通道接线 / SOCKS5） | ✅ | 单测；L/D 用 direct-tcpip + copy_bidirectional，R 入站回调见 `jsh-ssh` Handler |
| 4 图形协议 | jsh-rdp（IronRDP 全栈客户端，EGFX/RemoteFX） / jsh-vnc(RFB+编码) / jsh-telnet（TCP 会话） | ✅ | RDP 密码/NT hash 真机（Win7 + KB2984972）通过；VNC/Telnet 已通过 Docker `verify_live.py` 15/15 真机矩阵 + 假服务器 wire 测试 + 画布帧合成；legacy helper 为未接入占位；EGFX 需支持它的服务器才能实测 |
| 5 增强 | jsh-ai（OpenAI 兼容流式客户端；ContextBuilder 脱敏链 + 系统提示已注入请求；自动 function-calling 默认关闭） / jsh-mcp（stdio 服务端+客户端均接真实 runtime，ToolPolicy+审计，GUI 可管理/调用/编辑 env 与 scope）/ 监控数据 sysinfo / 布局持久化（后端+GUI 工作区入口） | ✅/🚧 | 单测通过；AI 自动工具调用循环已交付（默认关闭，真实供应商需用户端点联调） |
| 6 持久化与分发 | jsh-store（SQLite+keyring+本地 `vault.key`+known_hosts）/ 视觉资产（吉祥物与品牌图标已接入 WebView UI）/ 打包+审计脚本 | ✅ | 零明文审计 + 主机密钥 TOFU/变更告警 + 体积/内存实测 |

## 2. 协议能力速查

| 协议 | 已可用 | 暂不可用 / 占位 | 验证 |
|---|---|---|---|
| **SSH** | 终端；密码/私钥/Agent 认证（可多选 agent 身份）；登录脚本；隐私加固；SFTP 文件面板、续传与完整右键增删改/压缩上传下载；端口转发 L/R/D；服务端修改（登录审计面）；登录即清（全局设置 + 连接级「登录即清」覆盖） | — | Docker 真机 + `verify_live.py` + 本轮单测 |
| **RDP** | 图形会话；密码 / NT hash（NLA）；受限管理员开关（经 SMB 写注册表）；NT hash 连接前可选自动启用受限管理员（SMB 445 + MS-RRP，失败中止）；二进制帧通道（回退 JSON）；脏矩形紧排；WebGL 上屏；EGFX + Legacy RemoteFX（含 ClearCodec/Progressive）；AVC 能力协商（解码器可用才宣告 AVC420，AVC444 需两路验证）；GPU/CPU 双路径解码与失败回落；DisplayControl 动态分辨率；分辨率/帧率/解码偏好设置；输入/帧延迟诊断（`JSH_RDP_LATENCY`，读超时可调）；文本/文件剪贴板（三平台文件列表：Windows CF_HDROP、macOS NSPasteboard `public.file-url`、Linux `text/uri-list`；双向；通道初始化、文件锁与异步重试按 MS-RDPECLIP）；**RDPDR 驱动器重定向**（专用目录 → `\\tsclient\J`，默认关闭 + 只读，读写需二次确认，每会话隔离；Windows 用原生后端，macOS/Linux 用 nix 后端 + 客户端只读闸门）；画布拖入文件/目录（走文件剪贴板通道） | Win7 的远端 → 本机文件剪贴板被服务端拒绝（只宣告 CF_HDROP/FileName/FileNameW，且 CF_HDROP 数据请求回 CB_RESPONSE_FAIL，加锁/重试/活 owner 均无效）；AVC 真机画面与硬解指标未验证（本机无 FFmpeg 开发库 / EGFX AVC 服务器）；AVC444 当前不宣告；legacy helper 未接入（明确报错）；远端 → 本机拖出不支持 | Win7 SP1 + KB2984972 真机（EGFX 不被支持时自动回退）；驱动器重定向读写/只读真机通过；EGFX 带宽收益需 Win10/11 目标机 |
| **VNC** | 图形会话；Raw/CopyRect/RRE/Hextile/ZRLE/Tight(+JPEG) 解码；Fence 与 ContinuousUpdates 协商/收发/请求节流；CopyRect 原地拷贝；行级像素混淆；ZRLE 行带并行；鼠标/键盘输入；用户名+密码 | H.264（encoding 50 / KasmVNC 伪编码） | Docker 真机 + 假 RFB 服务器 wire 测试 |
| **Telnet** | 终端会话；IAC 协商 | — | Docker 真机 |
| **FTP / FTPS** | 文件面板（列目录/新建目录/新建文件/删除文件/重命名/编辑器读写/复制路径/刷新）；目录递归上传/下载（流式、符号链接不跟随）；目录递归删除（逐项 DELE + RMD，链接只删自身）；单文件断点续传（下载 REST 回退全量；上传 APPE → REST+STOR → 全量）；显式 TLS；MCP 文件工具（列目录/读写/属性/递归删除/上传/下载）；统一传输中心进度、暂停/恢复/取消（目录传输聚合进度） | 压缩上传/下载（远端无法解压） | 单测 + 假服务器 wire 测试（含增量进度与取消） + `verify_live.py` |
| **SMB** | 文件浏览、编辑器读写、新建文件/目录、重命名、删除（文件 / 空目录 / 目录递归；链接只删链接本身）、菜单/拖拽下载（单文件与目录，分块流式写盘，进度/暂停/取消）；密码 / NT hash；受限管理员开关（MS-RRP 直写+回读） | 上传、压缩传输（菜单禁用并说明）；下载偏移续传（任务标记 `resumable=false`，恢复从头开始）；WMI 命令执行（返回 RPC 码，假成功，暂不可用） | Win7 真机认证/文件操作；RAM 开关待复测 |
| **本地终端** | 终端；真实本地目录浏览与文件面板；新建文件（本地写入确认）；编辑器/系统程序打开；本地文件复制（`local_copy`，分块+进度，纳入传输中心） | 新建目录、重命名、删除、上传、压缩（菜单禁用并说明） | `--selftest` |
| **串口** | 串口枚举与连接配置 | 未纳入 README 真机验证矩阵 | 待补 |

## 3. 应用级能力

| 能力 | 状态 | 说明 |
|---|---|---|
| 多标签 + 嵌套分屏 | ✅ | 分屏形状/比例按 profile 持久化；窗格↔会话映射不跨重启 |
| 窗口状态 | ✅ | 自适应工作区尺寸（≤90%）、最小 960×600、记住大小/位置/最大化 |
| 字体 / 缩放 | ✅ | UI 字体栈 + 11px 最小 type scale；终端字体栈/行高/光标；界面缩放 90–125%；界面字号 11–16px（只缩放文字） |
| 全局界面密度 | ✅ | 设置 → 界面 → 外观：舒适/紧凑（默认舒适），根节点 `data-density` + `--dens-*` CSS 变量统一收紧标签栏/工具栏/文件行/设置行/连接卡片；连接列表另有自己的局部密度 |
| known_hosts 导入 | ✅ | 设置 → 安全与数据 → 主机密钥：文件或文本导入 OpenSSH known_hosts（标准行/`[host]:port`/逗号多主机/通配符/哈希主机）；去重、保留现有信任、坏行计数；同主机不同指纹默认不覆盖，确认后追加 |
| 文件剪贴板（RDP） | ✅/🚧 | 三平台文件列表：Windows CF_HDROP（DROPFILES + 全局内存，写入附带 `Preferred DropEffect = 复制`）、macOS NSPasteboard `public.file-url`（`clearContents` + `writeObjects`）、Linux `text/uri-list`（Wayland `wl-clipboard-rs` 优先，X11 `x11-clipboard` 回退，按 `WAYLAND_DISPLAY`/`DISPLAY` 选择，可用 `JSH_CLIPBOARD_BACKEND` 强制）。Ctrl+V、每秒轮询与「同步剪贴板」按钮（文件优先、文本兜底）自动把本机文件送入远端；远端文件收到后写回本机剪贴板并提供「打开目录」。macOS/Linux 只做过交叉编译检查，未真机验证；Wayland 需要合成器支持 data-control，否则回退 X11。**Win7 的远端 → 本机文件剪贴板被服务端拒绝**（只提供 CF_HDROP/FileName/FileNameW，没有 FileGroupDescriptorW；CF_HDROP 数据请求回 CB_RESPONSE_FAIL，加锁/延迟重试/活 owner 均无效），请改用共享目录 |
| RDP 共享目录（驱动器重定向） | ✅/🚧 | 设置 → 界面 → 图形：启用开关、目录、只读/读写。默认关闭 + 只读，首次启用与切读写各有确认；专用目录限制（拒绝盘符根/主目录/数据目录上级/`..`/符号链接根/超大目录），远端路径逐段校验且不跟随链接。远端经 `\\tsclient\J` 访问。只读模式远端写/删/改被拒绝并提示。映射每会话隔离、断开即撤销；同一远端会话内的任何进程都能访问，UI 已明确警告。Windows 用原生后端（已真机验证）；macOS/Linux 接入 `ironrdp-rdpdr-native` 的 nix 后端，只读由客户端 IRP 闸门强制（未真机验证） |
| 多窗口（标签拆出 / 合并） | ✅ | 拖拽标签或右键「在新窗口中打开」 |
| 会话录像 | ✅ | 默认关闭，文件在用户数据目录 `sessions/` |
| 主口令保险库 | ✅ | 默认凭证后端；`vault.key` 自动解锁 |
| 导入 / 导出连接 | ✅ | JSON；导出不含明文密码 |
| AI 助手 | ✅ | 流式对话 + 手动 MCP 工具调用 + 自动 function-calling（默认关闭，设置页开启）：OpenAI/Anthropic/Ollama 工具声明与解析、8 轮/16 次默认上限、写/危险工具 UI 确认、取消与重复调用防护；默认 EchoProvider；真实供应商需用户端点联调 |
| MCP 客户端 / 服务端 | ✅ | stdio 双向；服务端覆盖连接/会话/终端/命令/文件/转发/传输/设置/服务端修改，按 ReadOnly/Write/Dangerous 分级授权，JSONL 审计落盘（见 §4） |
| 端口转发 | ✅ | SSH 会话内 L/R/D |
| 统一传输中心 | ✅ | SFTP/FTP/SMB/本地复制共用一套任务模型：进度节流（200ms/1%）、速度/ETA、暂停/恢复/取消/重试、本会话历史与清空；右侧「传输」面板 + 状态栏汇总 + 文件行内进度。SMB 下载标记不可续传；目录传输为聚合父任务 |
| 主题 / 配色 | ✅ | 12 套界面强调色、10 套背景、18 套终端配色；吉祥物与品牌图标已接入（明/暗随背景切换） |
| 等待输入提示 | ✅ | 仅凭 shell 的 OSC 133 提示符标记，无标记不显示 |
| 快捷键总览 | ✅ | Ctrl+Shift+/ 弹层 + 命令面板可搜索 |
| 退出应用 | ✅ | 标题栏 X / Alt+F4 / Ctrl+Shift+Q / 命令面板；拆分窗口一并关闭并退出 |
| 连接列表右键菜单 | ✅ | 卡片/分组/空白区域；键盘 Shift+F10 / Menu；复制连接由后端克隆凭证 |
| RDP 延迟诊断 | ✅ | `JSH_RDP_LATENCY=1`；`JSH_RDP_READ_TIMEOUT_MS` 可调读超时；前端统计解析/上屏/端到端 |
| 图形帧通道与上屏 | ✅ | 40 字节包头 + 紧凑 RGBA 经 Tauri Channel（ArrayBuffer）；`gfx:frame` JSON 回退；WebGL1/2 `texSubImage2D`，Canvas2D 兜底；rAF 合批 + 帧率上限 |
| 图形分辨率 / 帧率 | ✅ | 设置 → 界面 → 图形：1280×720 / 1600×900 / 1920×1080 / 跟随窗口，30/60 fps，默认 1600×900@30；跟随窗口依赖服务端 DisplayControl。RDP 连接表单可对单个连接覆盖分辨率/帧率（留空跟随全局） |
| 视频解码管线（P1） | ⚠️ | `jsh-gfx` GPU/CPU 双路径 + 能力矩阵 + 降级状态机 + p50/p95；可选 FFmpeg 组件（稳定 C ABI、libloading、ABI/SHA-256 校验、缺失自动回落）。无组件时 AVC 保持关闭；真实硬解/AVC 画面需 FFmpeg 开发库与 EGFX AVC 服务器验证 |
| 图形解码偏好 | ✅ | 设置 → 界面 → 图形：自动 / 优先 GPU / 仅 CPU（默认自动）；`JSH_RDP_AVC=0`、`JSH_GFX_FORCE_HW=1` 排障开关 |
| 连接管理页 | ✅ | 搜索/协议计数筛选/排序/列表密度持久化/键盘操作/最近使用；导入导出与工作区收进「更多」 |
| 文件类型图标 | ✅ | 最长后缀优先 + 复合后缀/特殊文件名/特殊目录；未知类型回退通用图标 |

> 已知限制的完整列表见 `docs/STATUS.md`。

## 4. MCP 服务端能力矩阵（JokerShell 作为 MCP server）

传输：stdio。默认策略：**只放行 ReadOnly 工具**；Write / Dangerous 需启动参数授权
（`--mcp-allow write` / `--mcp-allow dangerous` / `--mcp-allow tool:<名称>`，或 `JSH_MCP_ALLOW`）。
本机文件工具默认限调用 MCP 的目录（优先客户端 `roots/list` workspace 根目录，回退到调用方 cwd；`JSH_MCP_LOCAL_ROOT` 可显式覆盖），
`--mcp-allow local-fs` 才放开；应用自身 data/ 与审计日志在任何授权级别下都拒绝。
stdio 无 token 鉴权（不校验 token）；完整配置与安全边界见 `docs/USER-GUIDE.md` §5。

| 分类 | 工具 | 对应 UI 操作 | 风险级 | 默认放行 |
|---|---|---|---|---|
| 连接 | `list_profiles` | 连接管理列表 | ReadOnly | ✅ |
| 连接 | `get_profile` | 连接详情 | ReadOnly | ✅ |
| 连接 | `create_profile` | 新建连接 | Write | ❌ |
| 连接 | `update_profile` | 编辑连接 | Write | ❌ |
| 连接 | `delete_profile` | 删除连接 | Dangerous | ❌ |
| 连接 | `connect_profile` | 点击连接 | Write | ❌ |
| 连接 | `reconnect_session` | 标签右键重连 | Write | ❌ |
| 连接 | `close_session` | 关闭标签 / 会话 | Write | ❌ |
| 会话 | `list_sessions` | 标签栏 / 会话快照 | ReadOnly | ✅ |
| 终端 | `read_terminal` | 终端文本（可选 sid / tail） | ReadOnly | ✅ |
| 终端 | `send_input` | 键盘输入 | Dangerous | ❌ |
| 终端 | `run_command` | 输入命令并等待输出 | Dangerous | ❌ |
| 终端 | `resize_terminal` | 终端尺寸变化 | Write | ❌ |
| 文件 | `list_directory` | 文件面板列目录（本地/SFTP/SMB/FTP） | ReadOnly | ✅ |
| 文件 | `stat_path` | 文件属性 | ReadOnly | ✅ |
| 文件 | `read_file` | 内置编辑器读取（≤1MB；本地/SFTP/SMB/FTP） | ReadOnly | ✅ |
| 文件 | `write_file` | 内置编辑器保存（≤1MB；本地/SFTP/SMB/FTP） | Write | ❌ |
| 文件 | `make_directory` | 新建目录 | Write | ❌ |
| 文件 | `rename_path` | 重命名 | Write | ❌ |
| 文件 | `delete_path` | 删除（目录递归；FTP 为逐项 DELE + RMD） | Dangerous | ❌ |
| 传输 | `upload_file` | 上传并等待完成（SFTP/FTP） | Write | ❌ |
| 传输 | `download_file` | 下载并等待完成（SFTP/FTP） | Write | ❌ |
| 传输 | `upload_compressed` | 压缩上传（tar.gz） | Write | ❌ |
| 传输 | `download_compressed` | 压缩下载（tar.gz） | Write | ❌ |
| 传输 | `list_transfers` | 状态栏 / 传输面板（含协议、方向、速度、ETA、可续传标记） | ReadOnly | ✅ |
| 传输 | `cancel_transfer` | 取消传输 | Write | ❌ |
| 转发 | `list_forwards` | 端口转发面板 | ReadOnly | ✅ |
| 转发 | `add_forward` | 新增 L/R/D 转发 | Write | ❌ |
| 转发 | `remove_forward` | 移除转发 | Write | ❌ |
| 设置 | `get_settings` | 设置读取（安全子集） | ReadOnly | ✅ |
| 设置 | `update_settings` | 设置更新（终端/外观/缩放） | Write | ❌ |
| 服务端修改 | `smb_restricted_admin_status` | SMB 盾形按钮查询 | ReadOnly | ✅ |
| 服务端修改 | `smb_enable_restricted_admin` | SMB 盾形按钮写入 | Dangerous | ❌ |
| 服务端修改 | `ssh_server_audit_status` | SSH 服务端修改查询 | ReadOnly | ✅ |
| 服务端修改 | `ssh_server_modify` | SSH 服务端修改/恢复（disable_lastlog / audit_exclude_self / restore） | Dangerous | ❌ |
| 服务端修改 | `cleanup_session` | 会话结束清理（本机审计行 + 可选服务端登录记录） | Dangerous | ❌ |

> 不提供：凭证明文、保险库导出、AI key、MCP env、token 泄露类操作。
> 审计：`data/logs/mcp-audit.log`（JSON Lines，含工具名/决策/摘要/时间/会话，不含参数与内容）。
