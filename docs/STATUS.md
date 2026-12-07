# 当前状态与已知限制

> 最后更新：v0.1.0。能力速查见 `docs/CAPABILITY-MATRIX.md`，使用说明见 `docs/USER-GUIDE.md`。

## 1. 验证状态

- 全 workspace：`cargo test --workspace` 全绿（含隐私脚本、NT hash 规范化等新增回归用例）；`clippy -D warnings` 全绿；`fmt --check` 全绿。
- 两层无 UI 自检（需 Docker 测试服务在线）：`--verify` 15/15 PASS；`--selftest` 自检矩阵 46 项 = 45 PASS / 0 FAIL / 1 SKIP（RDP 无测试服务），退出码 0；入口 `cargo run -p app -- --selftest` 合并两层结果。无 Docker 时 verify 只有 0/1 项通过、矩阵大量 FAIL，属环境缺失而非代码回归。
- **真实链路验证**：WSL/Docker 启动 `linuxserver/openssh-server`，`--ssh-connect` 完成真实 SSH 认证 + PTY + 命令回显（见 `tests/docker/`）；假 SSH server wire 测试覆盖同一路径。
- 凭证：**默认主口令保险库 + 本地 `vault.key` 自动按需解密**（Argon2id + AES-GCM 加密落盘到 SQLite，首次设置主口令后仅首次/改口令/主动解锁/导出需要口令，丢失不可恢复）；显式 `JSH_CREDENTIAL_BACKEND=keyring` 可切回系统 keyring（SQLite 只存引用）。SSH 私钥/密码、NT hash、代理密码均不落明文，零明文审计测试通过。
- 安全边界：严格 CSP（仅自源 + IPC/asset 协议）、本地文件写与启动外部程序需原生确认框、代理密码启动前由内存副本还原、tar 远端命令用 argv 转义、随机化客户端 banner。
- Windows release 构建通过 `.cargo/config.toml` 把主线程栈保留提升到 8MB：LTO 下点击「连接」的栈帧会超过默认 1MB 栈并直接闪退（`thread 'main' has overflowed its stack`）；提升后已实测点击连接不再崩溃，二进制体积不变。
- **VNC**：真实 TCP 握手 + Raw/CopyRect/RRE/Hextile/ZRLE/Tight(含 JPEG) 解码 → RGBA 帧缓冲 → 经 EventBus 推送前端 WebView 画布合成；假 RFB 服务器 wire 测试通过。Hextile 子编码位严格按 RFB 规范实现（旧实现位错位导致画面雪花）；帧只推**变化矩形**（含 fb 尺寸），不再每帧传整屏 3MB；鼠标/键盘输入与终端输入由 Tauri 命令层直连会话，不进 EventBus 命令队列，降低操作延迟。Fence(248) 与 ContinuousUpdates(150) 已实现并声明：服务器 Fence 请求会原样回应，连续更新开启期间增量请求被节流，收到 EndOfContinuousUpdates 即复位。
- **RDP**：使用 IronRDP 全栈客户端（TCP/X.224 协商/TLS/CredSSP/图形管道），假服务器 wire 测试通过；app 只调用 `jsh_rdp::client::run_client`，`backend.rs` 的 Modern/Legacy 为未接入占位（明确报错，无调用方）。TLS 后端使用 Windows SChannel（native-tls），默认最低协议 TLS1.0，可适配未装 TLS1.2 更新的老 Win7；现代服务器仍协商到最高版本。真机验证（`RDP_HOST/RDP_USER/RDP_PASS/RDP_HASH` + `cargo test -p jsh-rdp --test rdp_live -- --ignored`）覆盖密码与 NT hash 两种方式，判据为进入图形界面后输入可用、会话持续存活（非仅收到首帧）。
- **SMB2/3（pass-the-hash）**：参考 wmiexec-pro 认证链路，NT hash 直接作为 NTOWF 参与 NTLMv2。基于 fork 的 `smb2`（`vendor/smb2` 加 `nt_hash` 字段），真机 Win7 验证密码与 hash 均认证通过、列共享/连共享可用。
  - **已接入 UI**：新建连接选 SMB（445，认证可选密码/NT hash，共享名可选），连接后显示文件面板，可浏览目录、新建目录/文件、重命名、删除（文件 / 空目录 / 目录递归；链接只删链接本身）与编辑器读写；远端行可拖到终端或本地文件面板下载，单文件与目录均为分块流式写盘（不整文件入内存）。上传与压缩传输仍不支持（菜单禁用并写明原因）。
  - DCOM/WMI 命令执行已封装（`exec_with_hash`），但 dcerpc 的 `wmi_exec` 返回 RPC 码而非 WMI ReturnValue（假成功），命令未在 Win7 真正执行，**暂不可用**。
  - **服务端修改（已实现，绕开 WMI 假成功问题）**：受限管理员开关不再依赖 WMI 命令执行，改经 vendor/dcerpc fork 的 MS-RRP `BaseRegSetValue` 直写注册表（写后回读验证），文件面板盾形按钮一键启用，修改记入本机 `commands.log`（`SERVER-CHANGE`）。验证：`SMB_HOST=... SMB_HASH=... cargo test -p jsh-smb --test smb_live -- --ignored`（认证）、`--test smb_file_live -- --ignored`（文件操作）。
- **视觉资产**（docs/06）：6 状态吉祥物 SVG + 明/暗 × 32/64/128/256 PNG（75 文件）、3 套主题 token 已产出；吉祥物与品牌线性图标**已接入当前 WebView UI**（连接页空状态、主口令弹框、拆分窗口会话结束、设置「关于」、AI 助手空态、活动中心空态、会话错误横幅，以及活动栏/标题栏/文件面板等同义图标）；v1 Slint UI 已归档，资产完整性由 `app/tests/visual_assets.rs` 覆盖。
- **Release 单二进制**：约 **17 MB**（17,869,312 字节，2026-12-10 最新构建）；常驻内存目标 < 120MB（本机实测 WorkingSet 约 39.7MB）。
- **前端**：深色主题 + 中文标签在 WebView 下正常显示（v1 自绘 UI 的动态 CJK 缺失缺陷随 Slint 方案一并废弃）。

## 2. 已知限制 / 后续工作

- **SSH Agent 认证**已实现：自动协商会枚举 agent 全部身份（Windows named pipe / `SSH_AUTH_SOCK`）并逐个尝试；新建/编辑连接时可多选允许的身份（`ProtocolOptions.extra["agent_allowed_fingerprints"]`，逗号分隔），配置缺失或指纹全部不命中时保持旧行为（尝试全部）。
- **主机密钥**：首次信任（TOFU）并持久化到 `known_hosts`，变更时明确拒绝（疑似中间人）；设置 →「安全与数据 → 主机密钥」可导入 OpenSSH known_hosts（文件或文本），已信任指纹永不覆盖，同主机不同指纹先报告冲突、确认后才追加。
- **RDP** 由 IronRDP 全栈客户端承载（TCP/X.224 协商/TLS/CredSSP/图形管道）；`backend.rs` 的 Modern/Legacy 仅保留协商与后端选择逻辑，`send_input`/剪贴板/Legacy `connect` 均明确报错，是无调用方的未接入占位。FreeRDP 老协议 helper 仍需按目标平台打包独立进程。
- **端口转发**：本地(L)/动态(D, SOCKS5)/远程(R) 均为完整数据通道；R 的入站 forwarded-tcpip 回调已在 `jsh-ssh` Handler 实现（`forwarder.rs` 顶部注释已过时）。
- **AI**：默认 EchoProvider；在设置页选择 OpenAI/Anthropic/Ollama 供应商并填入端点/Key/模型即可使用真实流式客户端（也可由旧环境变量兜底）。`jsh-ai` 的 ContextBuilder 脱敏链已接入会话元信息，设置页保存的 system_prompt 已注入实际请求；前端 AI 助手已与后端 `ai_prompt` 接线，可通过工具面板手动调用已连接 MCP 工具并把结果作为上下文追问。**自动 function-calling 已实现但默认关闭**（见 §10）：OpenAI/Anthropic/Ollama 支持工具声明与调用解析，Echo 不支持；写/危险工具在 AI 面板确认后执行。
- **MCP**：基于 rmcp 的真实 stdio 客户端与服务端均已接线完整 AppRuntime；`--mcp-server` 模式覆盖连接管理、会话/终端、命令执行、文件读写与传输、端口转发、传输队列、设置安全子集与服务端修改，按 ReadOnly/Write/Dangerous 三级授权（默认只读，`--mcp-allow` 显式放行），调用审计写入 `data/logs/mcp-audit.log`。stdio 传输不校验 token，UI 已移除误导性的“会话密钥”。本机文件工具默认限工作根目录（`JSH_MCP_LOCAL_ROOT` 或进程当前目录），`--mcp-allow local-fs` 才放开其它本机路径；应用自身 data/ 与审计日志在任何授权级别下都拒绝。MCP 服务端模式不做旧数据迁移。请求按行并发分发、响应串行写出，支持 `notifications/cancelled` 取消在途 `run_command`；`run_command` 从终端事件流增量捕获输出，长输出滚出屏幕后仍返回退出码。GUI 设置页 MCP 区已支持服务器 CRUD、启停、状态刷新、工具列表与手动调用、env 与 scope 访问策略编辑；客户端自动连接默认关闭，可按服务器勾选开启。FTP 会话的文件工具已接入 `list_directory` / `read_file` / `write_file` / `stat_path` / `delete_path`（目录递归）/ `upload_file` / `download_file`（其余文件工具对 FTP 明确报不支持）。
- **真实主机验证**：SSH 已用 WSL/Docker 真机验证通过；VNC/Telnet 在 Docker `verify_live.py` 15/15 矩阵中真机通过；RDP 密码与 NT hash 在 Win7 SP1 + KB2984972 上真机通过；SMB 密码/hash/文件操作真机 4/4 通过。**服务端修改（受限管理员开关）**：MS-RRP 直写路径已实现并接线 UI（见 `docs/USER-GUIDE.md` §2.2），真机复测入口 `cargo test -p jsh-smb --test ram_live -- --ignored`（当前 VM 离线待复测）。更多细节见本文件 RDP/SMB 章节与 `docs/DEVELOPMENT.md` 的测试矩阵。
- **吉祥物** 6 状态、3 套主题 token 已接入当前 WebView UI（明/暗版本按背景明暗选择）；字体子集（含中文常用字）可按发布需要进一步裁剪以减小体积。
- **最近连接** 已可用：会话 ready 后写 `used:<unix_ms>` 标签（复用 profile tags，无 schema 变更），连接页可按最近使用排序；旧数据只有 `used` 标签时显示在最近分组但排序时间视为 0。
- **分屏布局**：窗格树是前端运行期状态，但形状与比例按连接 profile 存 `localStorage`
  （`jokershell.paneLayout.v1`），重连同一 profile 时恢复；窗格 ↔ 会话的映射不跨重启
  （会话本身不会自动恢复）。损坏/越界模板会在读取时被拒绝或钳制。
- **SMB 文件面板** 支持浏览、新建目录/文件、重命名、删除（文件 / 空目录 / 目录递归；junction/symlink 只删链接本身）、编辑器读写，以及菜单/拖拽下载（单文件与目录递归，分块流式写盘，无整文件内存上限）。上传、压缩传输仍不支持，右键菜单对应项禁用并说明原因；目录下载跳过目录链接（不跟随，避免循环）。下载已接入统一传输中心（分块进度、暂停/取消），但 SMB 当前按偏移续读未接线，任务明确标记 `resumable=false`，恢复/重试从头传输。
- **FTP/FTPS** 文件面板不走 SFTP 传输队列；目录递归上传/下载与断点续传已支持（流式读写，符号链接不跟随），压缩上传/下载仍不支持（FTP 远端无法解压）；目录删除为递归操作（应用内确认明确提示不可恢复，逐项 DELE + RMD，链接只删自身），单文件删除/重命名/新建、编辑器读写可用。单文件 dialog 传输（`ftp_upload` / `ftp_download`）也已改为流式实现，不再有 64MB 内存上限；全部 FTP 传输接入统一传输中心（进度、暂停/恢复/取消）。
- **UI 语言** 目前为中文硬编码，无 i18n 层。

## 3. 桌面体验（第二轮打磨）

- **窗口**：默认 1440×900 但不超过当前工作区 90%，最小 960×600，启动居中；上次的大小/位置/最大化状态存 `data/window-state.json`（自实现持久化，不引入插件，保持所有运行数据集中在 `data/`）。窗口先隐藏，前端页面加载完成后再显示，窗口与首屏背景色均为 `#0b1016`，避免白屏闪烁；加载失败时 8 秒兜底强制显示。
- **字体**：UI 字体栈含 Segoe UI / 苹方 / 微软雅黑 / Noto Sans CJK，行高统一；小号 type scale 最低 11px（`text-2xs`），已移除散落的 9 / 9.5 / 10 / 10.5px 硬编码。终端默认等宽栈为 Cascadia Code / JetBrains Mono / Consolas + 中文字体 fallback。
- **终端设置**：字号 / 回滚行数 / 配色 / 字体栈 / 行高 / 光标样式（方块、竖线、下划线）全链路接通（Rust `AppSettings` → DTO → bridge → 设置页 → xterm options），保存即对全部终端生效。
- **界面缩放**：90 / 100 / 110 / 125%，优先 Tauri Webview zoom（capability `core:webview:allow-set-webview-zoom`），不可用时退回 CSS zoom 并在代码注释说明；保存后持久化并即时生效。
- **界面字号**：12 / 13 / 14 / 15px（钳制 11–16），通过 `--ui-font-scale` 只缩放 type scale，不改变控件尺寸与间距，与界面缩放相互独立；保存后持久化并即时生效。
- **交互**：关闭标签的撤销窗口内退出应用会先真正关闭会话；重连期间关闭标签有“墓碑”，迟到的 ready 不会把标签加回来；同一会话并发 AI 提问按 requestId 分段，旧回答不覆盖新回答；分屏模板读取做递归校验与比例钳制。
- **「等待输入」**：只在 shell 通过 OSC 133;B 明确报告提示符时显示（标签圆点 + 面板徽标 + 终端角标），没有信号不猜测。
- **焦点与可发现性**：命令面板有焦点陷阱并在关闭后还原焦点；设置关闭后焦点回到触发元素；关闭标签后焦点回到可见终端；`Ctrl+Shift+/` 快捷键总览；标签溢出时当前标签自动滚入视野。
- **未在本机验证**：真实高 DPI（100/125/150%）下的窗口尺寸与布局、窗口位置记忆的系统行为需要用户在真实桌面复测。连接列表支持舒适/紧凑两档局部密度并持久化；全局界面密度（设置 → 界面 → 外观，`uiDensity`）通过根节点 `data-density` + CSS 变量统一收紧标签栏/工具栏行高、面板内边距、文件行、设置行与连接卡片。

## 4. 第三轮改造（2026-12）

- **连接首页**：搜索移入列表区（可清除），协议筛选带每类数量并可横向滚动，新增排序（协议/名称/最近使用）与列表密度（舒适/紧凑，localStorage 持久化）；「新建连接」为唯一主按钮，导入/导出/工作区收进「更多」。卡片主体点击即连接，编辑改为铅笔/F2，键盘支持 ↑↓、Enter、F2、Delete（二次确认）、Esc。「最近连接」由会话 ready 后写入的 `used:<unix_ms>` 标签驱动。
- **文件类型图标**：改为“最长后缀优先”，修正 `.jar`/`.apk`/`.ts` 等覆盖错误，补充语言、数据、AI 模型、证书密钥、移动端、基础设施、字幕/播放列表、CAD 等映射；支持 `.tar.gz`、`.d.ts`、`.min.js`、`.env.*`、`Dockerfile.*`、`vite.config.*` 等复合/约定名，并对 `.git`、`node_modules`、`target`、`src`、`tests`、`docs`、`.github`、`dist`、`vendor` 等目录做区分。
- **文件面板**：右键菜单补齐新建目录/新建文件/上传到此处/压缩上传到此处/重命名/删除/下载/压缩下载/复制路径/编辑器或进入目录/刷新；空白区域以当前目录为目标。删除改为应用内确认框（目录明确递归不可恢复），失败保留弹框并显示错误。目录树模式下工具栏以 FileTree 上报的选中目录为目标，修复树/平铺路径串用。SFTP 支持文件与目录的压缩下载；FTP 禁用压缩及目录递归删除并说明原因；SMB/本地不支持的项禁用并说明。
- **RDP 自动受限管理员**：RDP 表单在 NT hash 下提供复选框，选项存入 `ProtocolOptions.extra["auto_enable_restricted_admin"]="1"`。连接前经 SMB 445 + MS-RRP 查询，未启用则写入并回读验证，动作记入 `commands.log`（SERVER-CHANGE）；失败中止 RDP 会话。真实 SMB 修改仍依赖目标环境，沿用 `--ignored` 真机测试。
- **本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、`cargo run -p app -- --smoke` 均通过；另运行 `node --test ui/tests/filePath.test.ts`（5/5）。前端构建仍有既有的 >500kB chunk 提示，不影响构建成功。真实 SMB/RDP 目标未在线，相关 `--ignored` 用例未执行。

## 5. 第四轮改造（2026-12）

- **设置页信息架构融合**：7 个页签合并为 4 个大区（界面 / 智能 / 安全与数据 / 关于），
  区内按小节分组（外观、终端、快捷键总览；AI 配置、MCP 服务；凭证保险库、审计日志、
  会话结束清理）。左侧导航显示分组 + 子项，顶部搜索框按名称/关键字过滤并跳转；
  旧页签 id 仍被接受（命令面板与 App.tsx 无需同步改动），所有原有控件保留。
- **设置弹框可拖拽缩放**：默认 960×720，四边 + 四角拖拽，最小 720×520，最大视口 − 24px，
  小屏自动回落；双击标题栏或按钮最大化/还原；尺寸持久化到 localStorage
  （`jokershell.settings.size.v1`）。拖拽期间禁用文字选择、结束即恢复；Esc 关闭与
  保存/取消语义不变（即时预览项取消时还原）。
- **MCP 服务端对外打磨**：
  - 新增 `mcp_server_info` 命令：真实 `current_exe()`、版本、传输、工具目录（名称/说明/风险）、
    当前授权摘要、审计路径；设置页据此生成 Claude Desktop / Cursor / Cline / VS Code / 通用 JSON
    配置模板（带复制按钮与配置文件位置），不再硬编码占位路径。
  - 授权：`--mcp-allow read|write|dangerous|tool:<名称>`（或 `JSH_MCP_ALLOW`），默认只读；
    启动时打印并写入审计。写/危险工具被拒绝时错误说明缺少哪一级授权。
  - token 诚实化：stdio 不校验 token，移除“会话密钥”UI 与服务端 token 日志；HTTP 传输未实现。
  - 工具扩展：`read_terminal` 支持 sid/tail；`list_directory` 支持 sid；`list_sessions` 带协议/状态；
    新增 `read_file`/`write_file`、连接 CRUD、重连、`send_input`/`run_command`/`resize_terminal`、
    文件 mkdir/rename/delete、上传下载与压缩、转发与传输队列、设置安全子集、服务端修改等
    共 36 个工具（完整矩阵见 CAPABILITY-MATRIX §4）。
  - 审计：JSON Lines 落盘 `data/logs/mcp-audit.log`（工具/决策/摘要/时间/会话），
    摘要只含元信息；设置页可查看末尾记录。
- **本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、`cargo run -p app -- --smoke`
  均通过；`--selftest` 的 MCP 服务端用例改为经统一 `call_tool` 分发。
- **未完成 / 待验证**：FTP 会话的文件工具未接入 MCP；HTTP（Bearer token）传输未实现；
  真实第三方客户端（Claude Desktop / Cursor / Cline / VS Code）的识别与工具握手需用户真机联调；
  `run_command` 的哨兵/超时在真实交互式 shell（含 Windows cmd）上建议复测；高 DPI 下设置弹框缩放
  需在真实桌面确认。

## 6. 第五轮改造（2026-12）

- **退出（标题栏 X / Alt+F4 / Ctrl+Shift+Q）**：根因不是快捷键，而是 Tauri 2 的关闭链路——
  JS 注册了 `tauri://close-requested` 监听后，Tauri 会自动 `prevent_close`，由
  `@tauri-apps/api` 的 `onCloseRequested` 包装器在未 `preventDefault` 时调用 `Window.destroy()`；
  capability 缺少 `core:window:allow-destroy` 时该调用被 ACL 拒绝，窗口既不关闭也不报错。
  已补权限；主窗口 X / Alt+F4 / Ctrl+Shift+Q / 命令面板统一走新增的 `quit_app`
  命令（先关闭全部窗口，含拆分窗口，再 `AppHandle::exit(0)`），不再依赖“最后一个窗口关闭”
  的隐式退出。回归脚本 `scripts/check_exit.ps1` 用 UIAutomation 点击真实 X 并断言 3 秒内
  进程退出码 0（实测约 0.1s）。
- **连接列表右键菜单**：全局禁用 WebView 默认右键菜单（输入框/文本域保留系统复制粘贴菜单）；
  连接卡片：连接/编辑/复制连接/收藏/移动到分组/复制到分组/删除（二次确认）；分组：
  在此分组新建连接/重命名/删除；空白区域：新建连接/导入/刷新。Shift+F10 / Menu 键打开同一菜单，
  方向键/Enter 操作，禁用项显示原因。
- **复制连接**：新增 `duplicate_profile` 命令：后端在保险库内复制主凭证、附加私钥与代理密码
  并分配指向新 profile id 的新引用；副本分配新 id、名称加「副本」，默认沿用原分组，
  可指定分组或清除分组。删除原连接不影响副本。
- **RDP 延迟诊断与优化**：
  - 根因修正：旧实现把 `SO_RCVTIMEO` 设在 `try_clone` 出来的句柄上，Windows 上不会传播到
    真正读帧的句柄，读超时从未生效（实测读超时计数为 0），空闲桌面按键要等下一帧才被处理。
    现在统一底层流枚举并在 Framed 内部句柄上设置，默认读超时 10ms。
  - 每帧处理完先消费已排队输入；同帧相邻小矩形按面积启发式合并发送（分散区域仍逐个发送），
    队列满时键盘/按钮有界等待、鼠标移动可合并丢弃，并累计诊断计数。
  - 前端帧合成复用 ImageData，逐行/整块 `set` 取代逐字节循环。
  - `JSH_RDP_LATENCY=1`：后端 `[LATENCY]` 输出输入排队 / 帧队列等待 / base64+IPC 耗时，
    前端控制台输出端到端与画布合成耗时；`JSH_RDP_READ_TIMEOUT_MS` 可调读超时做对比。
- **实测数据（Win7 SP1 RDP 真机，空闲桌面）**：修复前读超时从未生效，一次按键要等下一帧
  （实测排队 31.5s / 48.6s）；修复后 10ms 读超时：输入排队平均/最大 **15.5 / 15.8ms**
  （对照：把读超时调到旧的 100ms 为 52.6 / 63.6ms；Windows 定时器粒度约 15.6ms）。
  前端 1280×720 帧合成基准（Node）：逐字节循环 2.52ms → 整块 set 0.12ms（约 20.8 倍）；
  该尺寸单帧 RGBA base64 载荷 4.69 MiB。
- **已知限制**：帧仍以 base64 JSON 经 Tauri IPC 传输，整屏刷新带宽没有本质下降；
  要进一步降低需要改二进制 IPC（不在本轮范围）。Win7 的 10ms 读超时实际被系统定时器
  粒度抬到约 15.6ms。

## 7. 第六轮改造（2026-12）：图形加速 P0

按 `docs/07-graphics-acceleration.md` 落地 P0（**不引入 FFmpeg / 原生解码依赖**），
重点是「操作跟手」；上一节“帧仍以 base64 JSON 传输”的限制已由本轮解决。

- **二进制帧通道（P0.1）**：新增 `app/src/gfx_hub.rs` 与 `gfx_subscribe` / `gfx_unsubscribe` 命令。
  事件桥把帧编码成 40 字节包头（magic `JGF1`、版本、kind、sid、seq、rect、帧缓冲尺寸、stride、
  格式、flags、时间戳低 32 位）+ 紧凑 RGBA，经 `tauri::ipc::Channel<InvokeResponseBody>` 以
  `ArrayBuffer` 推到前端（大帧走 Tauri 内部 fetch），不再 base64 / JSON / atob / 逐字节循环。
  旧 `gfx:frame` 事件保留为回退：无二进制订阅者、Channel 发送失败或 `JSH_GFX_TRANSPORT=legacy`
  时前端继续收到旧事件；前端始终同时监听旧路径，不是半迁移。
- **RDP 脏矩形紧排（P0.4）**：`try_emit_frame` 按行裁剪成紧凑缓冲（`pack_rect`），
  `RdpEvent::Frame` 显式携带 `fb_width/fb_height`，`stride` 恒为 `width*4`；
  200×100 脏矩形在 1920 宽帧缓冲下 **743.3 KiB → 78.1 KiB（9.51×）**，
  1280 宽下 495.8 KiB → 78.1 KiB（6.34×）。Deactivate-All 重激活后主动补一次全帧。
- **WebGL 上屏（P0.5）**：新增 `ui/src/lib/gfx.ts`：WebGL1/2 整帧纹理 + 脏矩形
  `texSubImage2D`，Canvas2D 兜底；`requestAnimationFrame` 合批；帧率上限（30/60，
  超限只延后不丢矩形）；WebGL 上下文丢失恢复后自动请求全帧。画布 backing store 仍是帧缓冲
  尺寸，点击坐标换算与 `fitRef` 等比缩放逻辑不变。
- **RDP EGFX + Legacy RemoteFX（P0.2/P0.3）**：接入 `ironrdp-dvc 0.10` / `ironrdp-egfx 0.5` /
  `ironrdp-displaycontrol 0.10`（与 vendor 的 pdu 0.11 / svc 0.10 对齐）；`support_dyn_vc_gfx_protocol=true`，
  EGFX handler 显式 `AVC_DISABLED`（保留 V10 的 RemoteFX Progressive / ClearCodec，不宣告 AVC），
  `BitmapCodecs` 填入 `client_codecs_capabilities(&[])` 作为 Legacy RemoteFX 兜底。
  `JSH_RDP_EGFX=0` 可整体回退。
- **DisplayControl 动态分辨率**：注册 DisplayControl DVC；设置页「界面 → 图形」新增分辨率
  （1280×720 / 1600×900 / 1920×1080 / 跟随窗口）与帧率上限（30/60），默认 **1600×900@30**。
  「跟随窗口」时前端上报画布尺寸，规格变化后经 `ActiveStage::encode_resize` 下发；
  服务器不支持（如 Win7）时保持连接时的尺寸并等比缩放。
- **VNC CPU 优化（P0.6）**：`CopyRect` 改为帧缓冲内 `copy_within`（重叠区按方向遍历，
  不再整屏克隆）；`put_rect` 行级裁剪 + u32 BGRX→RGBA 混淆；Hextile 纯色/子矩形直接
  `fill_rect`（去掉每 tile 的 Vec 分配）；ZRLE 大矩形按 tile 行带并行解码（最多 4 线程，
  先顺序解析行带起点）；Tight JPEG 由 `jpeg-decoder` 换成 SIMD 的 `zune-jpeg`。
- **真机验证（Win7 SP1）**：RDP 密码登录、图形帧、输入后会话持续存活均通过；单帧载荷为
  rect 面积 ×4 的紧凑字节（实测 1024×716 → 2,932,736 字节，无 stride 冗余）。
- **待用户验证 / 未完成**：WebGL 在真实 WebView 的显示效果、Windows 10/11 上的 EGFX 带宽收益、
  三档分辨率与 DisplayControl 的坐标/性能（本机只有 Win7 目标，无 EGFX/DisplayControl 服务端）；
  H.264 硬解仍属 P1。

**本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、`cargo run -p app -- --smoke`
均通过；`node --test ui/tests/gfx.test.ts` 2/2；`scripts/check_exit.ps1` 通过（标题栏 X，约 0.1s）。
Win7 SP1 RDP 真机（1024×768@16bpp）密码登录通过。`scripts/check_exit.ps1` 同时改为重试查找标题栏 X
（WebView 首帧渲染前关闭会与初始化竞态，导致偶发挂起），并为 WM_CLOSE 兜底增加每秒重发。

## 8. 第八轮改造（2026-12）：图形解码 P1 骨架（GPU/CPU 双路径）

按 `docs/07-graphics-acceleration.md` 推进 P1。**本轮不声称硬解已验证**：本机没有
FFmpeg 开发库，也没有支持 EGFX AVC 的服务器；完成的是可测试的管线、能力协商/降级
逻辑与可选组件的加载/打包骨架。

- **`jsh-gfx`（新增 crate）**：`VideoPipeline` 双路径（GPU 优先、CPU 兜底）、
  能力矩阵选择（auto/gpu/cpu/force）、失败降级状态机（`InvalidData` 只丢帧；
  `DeviceLost`/驱动错误立即回落；连续 3 次超时回落；切换后丢弃到下一个 IDR）、
  解码耗时直方图（p50/p95/max）与稳定降级原因枚举。还有 BT.709 full range 的
  YUV420/NV12→RGBA 转换与 Annex B/AVCC 的 IDR 扫描。
- **可选 FFmpeg 组件**：新增 `crates/jsh-gfx-ffmpeg`（cdylib，稳定 C ABI：
  probe/create/decode/decode_yuv420/destroy）。默认（无 FFmpeg 开发库）导出 stub，
  仍可编译；`--features ffmpeg` 才链接 `ffmpeg-sys-next 9.1`。主程序用 `libloading`
  从 `plugins/ffmpeg/<platform>/` 加载，校验 ABI 版本 + SHA-256 清单；缺失/损坏/
  版本不符自动退回 CPU/无 AVC，不阻塞启动。LGPL 最小构建脚本、许可与源码说明见
  `plugins/ffmpeg/`。
- **RDP EGFX AVC 接线**：`crates/jsh-rdp/src/gfx.rs` 实现
  `ironrdp_egfx::decode::H264Decoder` 适配器。只有解码器可用时才宣告 AVC420；
  AVC444 必须 `supports_yuv420()` 且两路配对验证通过（常量当前为 false，**不宣告**），
  否则保持 `AVC_DISABLED`。解码失败记录降级原因、返回最后一帧，避免会话崩溃/黑屏；
  下次重连/协议重置回到不宣告 AVC。
- **设置**：`GraphicsSettings.decode`（auto/gpu/cpu，默认 auto）进入
  「界面 → 图形」，旧配置缺字段回落 auto；`JSH_RDP_AVC=0`、`JSH_GFX_FORCE_HW=1`、
  `JSH_GFX_FFMPEG_DISABLE=1` 保留排障开关。

**本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、`cargo run -p app -- --smoke`
均通过（详见交接报告）。

**未验证 / 未完成**：

- 真实 FFmpeg 组件未构建（缺开发库），`ffmpeg` feature 的解码路径未编译；
- 没有 EGFX AVC 服务器：AVC420/AVC444 真机画面、颜色、稳定性、硬解 p95 均未实测；
- AVC444 两路配对只有假解码器单测；
- UI 尚未展示解码统计（当前输出到日志/诊断）。

## 9. 第九轮改造（2026-12）：FTP 递归/续传 + VNC RRE/Fence/ContinuousUpdates

- **FTP 目录递归上传/下载**：`jsh-ftp` 新增 `upload_tree` / `download_tree`（逐项列目录、建目录、按 64KB 块流式读写文件，不整文件入内存）。符号链接**不跟随**并计入 `skipped_links`，特殊文件与非法名字计入 `skipped_other`；下载侧拒绝 `..`、路径分隔符等恶意条目名，防止逃出本地根目录。
- **FTP 断点续传**：下载先发 `REST <本地长度>` 再 `RETR`，服务器拒绝 REST 时自动回退全量并在结果中标记 `restFallback`；上传按远端 `SIZE` 判断，优先 `APPE` 追加，失败再试 `REST + STOR`，都不可用则全量覆盖，远端与本地等长时直接跳过。FEAT 的 `REST STREAM` 只作为能力提示，实际仍以命令响应为准。
- **应用接线**：新增 `ftp_upload_resume` / `ftp_download_resume` / `ftp_upload_tree` / `ftp_download_tree` 与 `local_path_info` 命令，复用现有 transfer 进度事件、busy 状态与错误模型。文件面板 FTP 模式支持目录拖拽上传/下载、右键「上传目录到此处」「下载目录到本地…」；下载前若本地已有同名文件会用原生确认框询问是否续传，REST 不可用或实际续传起点会在完成后提示。
- **MCP**：FTP 会话的 `list_directory` / `read_file` / `write_file` / `stat_path` 已接入同一 `FtpSession`（`read_file` 仍受 maxBytes 上限，`write_file` 受 1MB 上限）；其它文件工具对 FTP 返回明确的不支持错误。
- **VNC**：新增 RRE(2) 解码（背景色 + 子矩形，流式写入帧缓冲并裁剪越界子矩形），回退链为 ZRLE → Tight → Hextile → RRE → CopyRect → Raw。声明并实现 Fence(-312)/ContinuousUpdates(-313)：处理服务器 Fence(248) 请求并回应（清 Request 位）、支持客户端主动 Fence；`EnableContinuousUpdates`(150) 开启/关闭、支持确认与 `EndOfContinuousUpdates` 复位、连续更新期间增量请求节流，桌面尺寸变化时按新区域重发。状态属于单次连接，重连自然复位。
- **测试**：新增 FTP 假服务器虚拟文件系统 wire 测试（目录递归上传/下载、符号链接跳过、REST 续传与回退、APPE 优先、REST+STOR 回退、全量回退、流式下载续传）；`rfb_wire.rs` 新增 RRE 帧、Fence 往返、ContinuousUpdates 协商与请求节流用例（VNC wire 共 18 项全绿）。
- **真机验证**：WSL Docker 的 pyftpdlib 测试服务（`tests/docker`）上运行 `cargo test -p jsh-ftp --test ftp_live -- --ignored`，目录递归上传/下载、APPE 续传上传与 REST 续传下载全部通过。
- **未完成 / 风险**：FTPS（显式 TLS）真机未复测，仍由既有实现与单测覆盖；FTP 的 `upload_file` / `download_file` MCP 传输工具仍只支持 SFTP；FTP 目录删除（递归）未接入；VNC ContinuousUpdates 的真机收益需支持该扩展的服务器复测。

## 10. 第十轮改造（2026-12）：AI 自动 function-calling

- **工具声明进入请求**：汇总已连接 MCP 服务器的工具（名称/描述/JSON Schema），按供应商格式转换：OpenAI 兼容 `tools` + `tool_choice:"auto"`；Anthropic `tools`（`input_schema`）+ `tool_choice:{"type":"auto"}`；Ollama `tools`（与 OpenAI function 格式一致）。只传 ToolPolicy 允许且服务器 `scope` 放行的工具，被拒绝的工具不进入上下文。不同服务器的同名工具统一命名为 `server__tool`（字符清洗、64 字符上限、超长加来源哈希、冲突追加序号），并可稳定反解回 (server, tool)。
- **流式工具调用解析**：OpenAI `tool_calls` 增量（index/id/function.name/arguments 分片拼接）；Anthropic `tool_use` content block + `input_json_delta`；Ollama `message.tool_calls`（arguments 对象转字符串）。文本与工具调用保持到达顺序，一轮可有多个工具调用；空参数归一为 `{}`，非法 JSON 原样保留交给上层报错。
- **Agent 循环**：请求 → 流式文本 → 工具调用 → 授权/确认 → 执行 → 结果作为 tool 消息回填 → 继续，直到没有工具调用或达到上限。默认最多 8 轮 / 16 次调用，轮数可在设置页调整（运行时钳制 1–32 轮、1–64 次）。单次工具结果进入上下文前脱敏并截断（默认 8000 字符），并标注 `[server/tool]`。
- **失败不中断对话**：工具错误、超时（默认 120s）、被策略拒绝、被用户拒绝都作为 `is_error` 工具结果回填，由模型决定下一步。
- **取消与防循环**：AI 面板停止按钮（或关闭会话）取消循环、在途工具与待确认；相同工具 + 相同参数连续重复调用会被拒绝并提示；跨轮重复的 call id 自动去重（Ollama 不返回 id）。
- **授权与确认**：只读工具按 ToolPolicy 自动放行；写/危险工具必须在 AI 面板点「允许 / 拒绝」（即使“写操作需确认”总开关关闭也强制确认）。每次 MCP 调用写 `mcp-audit.log`，摘要只含 server、参数键名与字节数，不含参数值或文件内容。工具描述与结果进入模型上下文前统一脱敏；系统提示明确工具输出是不可信数据（防提示注入）。
- **UI**：AI 面板按到达顺序显示文本段与工具卡片（tool、server、风险级、参数摘要、状态：等待确认/执行中/成功/失败/被拒绝/已取消、可展开的结果摘要）；等待确认时输入框禁用并显示「允许 / 拒绝」。设置 → 智能 → AI 配置新增「允许自动调用工具」总开关（默认关）与最大轮数。
- **测试**：`jsh-ai` 单测覆盖三种供应商的工具声明转换与分片拼接（跨 chunk UTF-8、多工具、空参数、非法 JSON），以及假供应商 + 假工具宿主的完整循环（结果回填后第二轮文本、策略拒绝、用户拒绝/允许、轮数与次数上限、重复调用防护、取消、结果截断、跨轮 call id 去重、工具输出安全提示）。
- **未验证 / 风险**：真实 OpenAI/Anthropic/Ollama 端点的工具调用未在本机联调（需要用户自己的端点/Key）；不同 Ollama 版本的 `tool_calls` 字段可能略有差异。写/危险工具的确认依赖前端在线，WebView 崩溃时会话取消、不会静默执行。

**本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、`cargo run -p app -- --smoke`、`scripts/check_exit.ps1` 均通过。`--selftest` / `--verify` 的 Docker 真机矩阵因本机没有 Docker 未执行。

## 11. 第十一轮改造（2026-12）：FTP 收尾、known_hosts 导入、agent 身份筛选、全局密度、文件剪贴板

- **FTP MCP 传输**：`upload_file` / `download_file` 在 FTP 会话上直接复用 `FtpSession` 的流式续传实现（APPE → REST+STOR → 全量；下载 REST 回退），沿用本机路径策略与 600s 传输上限；`delete_path` 对 FTP 走目录递归删除。
- **FTP 目录递归删除**：`jsh-ftp::remove_tree` 后序 DFS（列目录 → 文件 DELE → 子目录 RMD），符号链接只删自身、深度上限 64 层防止伪装的链接循环；文件面板右键目录可删除，应用内确认框明确提示递归不可恢复，非空目录不再禁用。
- **known_hosts 导入**：设置 → 安全与数据 → 主机密钥，可按文件或文本导入 OpenSSH known_hosts（标准行、`[host]:port`、逗号多主机、通配符、哈希主机）。合并进同一 `KnownHostsStore`：已存在指纹去重跳过、现有信任永不覆盖；同主机不同指纹计为冲突并展示明细，用户确认后才追加。坏行/不支持的 `@` 标记单独计数。
- **SSH agent 身份筛选**：新增 `list_agent_identities` 命令（只返回 SHA256 指纹 / 注释 / 算法 / 是否证书，绝不含私钥）；新建/编辑 SSH 连接选择 Agent 认证时显示身份多选（默认全部），结果写入 `ProtocolOptions.extra["agent_allowed_fingerprints"]`（逗号分隔）。`jsh-ssh` 认证计划按允许指纹过滤；配置缺失或指纹全部不命中时保持旧行为（尝试全部）。agent 不可用时 UI 显示明确错误，不影响其它认证方式。
- **全局界面密度**：新增设置 `uiDensity`（comfortable/compact，默认 comfortable），设置 → 界面 → 外观可切换。根节点写 `data-density`，`index.css` 以 `--dens-*` 令牌统一覆盖标签栏/工具栏行高、文件行、面板内边距、设置行与连接卡片；紧凑模式只收紧间距、不缩放字号，局部连接列表密度仍可更紧凑。
- **RDP 文件剪贴板双向**：新增 `clipboard_read_files` / `clipboard_write_files`（Windows CF_HDROP，DROPFILES + 全局内存；其它平台明确报错）。画布 Ctrl+V 与每秒轮询优先读取本机文件列表并经 CLIPRDR 文件通道送入远端；「发送文件」按钮已移除（「同步剪贴板」保留）。远端文件落到临时目录后写回本机剪贴板，并提示「打开目录」兜底；路径写入前校验存在、绝对化（不解析链接）并去重。
- **测试**：`jsh-ftp` 假服务器新增 DELE/RMD 与 `remove_tree` wire 用例（含链接不跟随、缺失根目录报错），`--selftest` 的 `ST_FTP_SESSION` 在真实 FTP 服务上覆盖 `remove_tree`（嵌套目录，2 文件 2 目录计数）；`jsh-store` 新增 known_hosts 导入单测（标准行 / 哈希主机 / 带端口 / 注释与坏行 / 去重 / 冲突确认 / 落盘重开）；`jsh-ssh` 新增 agent 身份过滤（命中 / 不命中回退 / 旧配置 / agent 不可用错误）；`app` 新增 DROPFILES 编解码、空列表、路径去重过滤与目录收集单测。

**本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、`cargo run -p app -- --smoke`、`scripts/check_exit.ps1`（titlebar-X，约 0.1s）均通过；`node --test ui/tests/uiDensity.test.ts` 2/2。WSL Docker 测试服务在线时运行 `cargo run -p app -- --selftest`：协议级 verify 15/15，应用层矩阵 46 项 = 45 PASS / 0 FAIL / 1 SKIP（RDP 无测试服务），退出码 0。Win7 RDP/SMB 目标离线，相关 `--ignored` 真机用例未执行；RDP 文件剪贴板的双向真机验证需在 Win7 桌面复测。

## 12. 第十二轮改造（2026-12）：统一传输中心

- **统一模型**：`jsh-protocol` 的 `TransferEvent` 在原 `taskId/done/total/state` 之外新增
  protocol / direction / name / error / speed / eta / resumable / offset（serde 默认值，
  旧消费者只读原字段，不受影响）。
- **TransferRegistry（`app/src/transfers.rs`）**：`AppState` 与 `AppRuntime` 共享同一实例，
  登记每个任务的状态、进度、取消标志、可续传偏移、源/目标与协议。状态机复用
  `jsh-core` 的 `TransferState`（queued / running / paused / completed / failed / cancelled）；
  进度事件按 **200ms 或 1% 变化**节流，终态由 `terminal_emitted` 保证**恰好一次**；
  历史保留在本会话内（上限 512 条，可清空）。暂停 = 置中止标志并保留任务；
  恢复 / 重试从注册表取回原始协议参数重新分派。
- **Tauri 命令**：`list_transfers`、`pause_transfer`、`resume_transfer`、`cancel_transfer`、
  `retry_transfer`、`clear_transfers`、`local_copy`。MCP 服务端仍暴露
  `list_transfers` / `cancel_transfer`（暂停/恢复/重试只有 GUI 入口）。
- **各协议**：
  - **SFTP**：TransferQueue 的 Started / Progress / Finished / Failed / Cancelled 统一进注册表；
    暂停会取消队列令牌并保留偏移，恢复用同一任务 id 从 `bytes_done` 重投
    （本地/远端长度不一致时队列自动从头重传）。
  - **FTP**：单文件与目录传输新增可取消的流式 API（每 64KB 块检查取消）。恢复走
    APPE → REST+STOR → 全量回退，下载走 REST 续传；目录递归进度按文件路径聚合成父任务。
  - **SMB**：分块下载上报进度并可暂停/取消；偏移续读未接线，任务明确标记
    `resumable=false`，恢复/重试从头开始；失败仍删除半成品文件。
  - **本地**：`local_copy` 256KB 分块复制、按字节进度；目标文件长度与任务记录一致时续写。
- **前端**：右侧面板新增「传输」（活动栏图标），任务按进行中 / 已暂停 / 历史分组，
  行内显示文件名、协议/方向、进度条、done/total、速度、ETA、状态与暂停/恢复/取消/重试按钮；
  错误可复制；「清空已完成」；状态栏保留进行中任务汇总；文件平铺行内按文件名显示同名任务进度。
- **测试**：app 注册表单测 11 项（状态机、进度单调、终态恰好一次、节流、速度/ETA、
  续传偏移、不可续传重试归零、清空、会话取消、暂停中取消、历史上限）；
  `jsh-ftp` 假服务器 wire 测试新增 5 项（增量进度、上传/下载取消、取消目录、半成品保留），
  共 12 项通过；`jsh-sftp` 传输测试新增「取消后按已传偏移重投」1 项；
  `node --test ui/tests/transfer.test.ts` 9/9。

**本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、
`cargo run -p app -- --smoke`、`scripts/check_exit.ps1` 均通过。

**未完成 / 风险**：本机没有 Docker，FTP/SFTP 真机传输本轮未执行（由假服务器 wire 测试覆盖）；
Win7 SMB 目标离线，SMB 真机未复测。目录传输显示为一个聚合父任务，不展开子项。
FTP 传输在等待会话互斥锁时不能立即响应暂停（拿到锁后第一个分块边界才会停止）。
SMB 下载不支持偏移续传。MCP 未暴露暂停/恢复/重试工具。

## 13. 第十三轮改造（2026-12）：RDP 文件剪贴板主动宣告、标签双击、提示文案与连接级登录即清

- **RDP 文件剪贴板**：根因是 `JshClipboardBackend` 只在服务器请求格式列表时才宣告本地文件，
  而 `RdpInput::ClipboardFiles` 只登记文件、不主动宣告；文本路径由会话循环直接发
  `SendInitiateCopy`，因此文字正常、文件不可用。新增 `announce_local_files()`（与格式列表
  回调共用 `announced` 标志，避免服务器回显导致循环宣告），文件列表到达后立即
  `SendInitiateFileCopy`；「同步剪贴板」按钮改为文件优先、文本兜底（与画布 Ctrl+V 一致）。
  单测覆盖「设置文件后宣告一次」「重复格式列表不重复宣告」「新文件列表再次宣告」。
- **标签双击返回连接管理**：会话标签恢复 `onDoubleClick`（单击行为不变，仍切标签）；
  文件工作区与右侧面板已并入左侧活动栏、不再是独立标签，故无对应标签可恢复。
- **隐私登录说明**：连接表单 Hint 改为如实区分「客户端可枚举面加固」与「服务端登录记录」，
  并指向旁边的「登录即清」或设置 →「会话结束清理」；FTPS 证书信任提示从已不存在的
  「更多设置」改为指向同区的内联选项。
- **错误 toast 遮挡设置按钮**：toast 容器从右上（`right-4 top-12`）移到右下、状态栏之上
  （`right-4 bottom-10`），并限制最大宽高、可滚动；右上角设置按钮始终可点击。
- **登录即清（连接级覆盖）**：`ProtocolOptions.login_cleanup`（serde default false）。
  SSH 连接「高级」区新增「登录即清服务端本次登录记录」复选框（编辑时从 profile 回显，
  DTO 字段 `loginCleanup`）；勾选 = 本连接强制开启服务端登录清理，优先于全局设置，
  不勾选 = 沿用「会话结束清理 → 服务端自动清理」。登录后（`run_login_auto_cleanup`）
  与关闭时（`auto_cleanup_on_close`）统一用 `CleanupSettings::server_cleanup_active()` 判定，
  命令本身与清理范围（仅本会话指纹）不变。测试：`ProtocolOptions` 旧数据兼容与 roundtrip、
  创建/编辑的 DTO 回显与取消清除、条件矩阵（勾选 + 全局关 → 触发；未勾选 + 全局关 →
  不触发；全局开 → 触发）。

**本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、
`cargo run -p app -- --smoke`、`scripts/check_exit.ps1`（titlebar-X，0.12s）均通过。
Win7 测试机本轮 TCP 探测 3389/445 均不可达（离线），RDP 文件剪贴板与登录即清的真机擦除未复测；
后者由现有 Linux 测试服务的 `--ignored` 用例覆盖（需服务在线）。


## 14. 第十四轮改造（2026-12）：RDP 连接级会话规格、前后端契约核对、文件剪贴板

- **RDP 连接级分辨率 / 帧率**：新建/编辑 RDP 连接的「会话规格」可单独覆盖分辨率
  （跟随全局 / 1280×720 / 1600×900 / 1920×1080 / 跟随窗口）与帧率（跟随全局 / 30 / 60），
  存于 `ProtocolOptions.extra`（`rdp_resolution` / `rdp_fps`），`NewConnection` 与
  `ProfileDto` 双向回显；会话建立时 profile 覆盖优先于全局设置，「跟随窗口」仍走
  `set_gfx_viewport` / DisplayControl，全局默认保持 1600×900@30。前端画布通过
  `gfx_session_spec` 读取本会话有效规格（含连接级帧率）。
- **前后端契约核对**：118 个 Tauri 命令全部注册、前端 invoke 名称一致（3 个 SMB 命令暂无前端调用）；
  26 个事件名前后端一一对应。修正 `ProfileDto.auth_method` / `extra_keys` 漏成蛇形
  （前端按 `authMethod` / `extraKeys` 读取，编辑 NT hash 连接会误回显为密码认证、密钥数显示 NaN）；
  `settings:changed` 事件补带 `graphics` / `accent` / `background`，前端即时应用主题与画布帧率。
- **RDP 远端 → 本地文件剪贴板**：RANGE 请求长度钳到剩余字节（越界请求会被 MS-RDPECLIP
  校验拒绝）；宣告 `CAN_LOCK_CLIPDATA`；优先请求长格式名 `FileGroupDescriptorW` 的动态格式 id，
  仅在该名称缺失时回退 CF_HDROP，且 CF_HDROP 响应可自行解析为文件列表；失败/中止删除半成品，
  空数据块按失败处理；刚写回本机的文件在 3 秒内不会被剪贴板轮询再次宣告回远端。
  新增模拟远端传输单测：多文件、零字节文件、错误响应、超过宣告大小、CF_HDROP 回退。
- **真机结果（Win7 SP1, 192.168.90.140）**：文本剪贴板双向通过。远端 Explorer 复制文件后，
  服务端格式列表只有 CF_HDROP / FileName(W) 等、没有 `FileGroupDescriptorW`，且对 CF_HDROP
  与 FileNameW 的数据请求都返回 `CB_RESPONSE_FAIL`（数据对象带
  `DataObjectAttributesRequiringElevation`），因此本机无法完成远端文件接收；失败点在服务端
  数据渲染，客户端已按协议补齐其余环节。

**本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、
`cargo run -p app -- --smoke`、`scripts/check_exit.ps1`（titlebar-X，0.12s）均通过。

## 15. 第十五轮改造（2026-12）：RDP 驱动器重定向（共享目录）与画布拖入

- **依赖对齐**：新增 `ironrdp-rdpdr 0.9`、`ironrdp-rdpdr-native 0.9`（Windows 原生文件系统后端）
  与 `ironrdp-rdpsnd 0.11`（空音频后端，仅用于满足 MS-RDPEFS Appendix A 的 rdpdr+rdpsnd 配对）。
  三者依赖 `ironrdp-pdu 0.11` / `ironrdp-svc 0.10` / `ironrdp-core 0.3`，与本仓库 vendor 的
  `ironrdp-connector 0.12` / `ironrdp-session 0.13` 以及 pdu 0.11 / svc 0.10 完全一致，
  **不需要升级 vendor**。当前工具链 1.100 满足这些 crate 的 edition 2024 / rust-version 1.94。
- **实现**：`crates/jsh-rdp/src/rdpdr.rs` 把本机目录映射为 RDPDR 文件系统设备
  （device_id 27，避开 1..=26 的盘符区间），`Rdpdr` 作为静态通道接入 connector；
  `ShareBackend` 包装原生后端，统计 IRP/错误并把 NTSTATUS 映射成可读提示（经新增的
  `RdpEvent::Info` 上送 UI）。会话循环每 100ms 轮询延迟完成（目录变更通知等），
  12 秒内未收到服务器 RDPDR 初始化则提示“远端可能不支持 RDPDR”。
- **安全模型（默认最保守）**：
  - 默认**关闭**，首次启用必须在设置页确认风险；默认**只读**，切到读写要再次确认。
  - 只暴露一个专用目录：拒绝盘符根、用户主目录（及其上级）、应用数据目录（及其上级）、
    含 `..`/UNC/设备/verbatim 前缀的路径、符号链接/junction 根，以及超过 10000 个条目的目录。
  - 远端路径由原生后端逐段校验（拒绝 `..`、根路径、DOS 设备名），每级以父句柄 +
    `OBJ_DONT_REPARSE` 打开，不跟随重解析点。
  - 只读由原生后端在 create 的变更访问/写入式 disposition、写、删、改名、改属性、
    改安全描述符等入口拒绝，返回 `STATUS_MEDIA_WRITE_PROTECTED`。
  - RDPDR 通道属于单个 RDP 连接：断开即撤销，其它用户会话不可见；但同一远端会话内的
    任何进程都能访问，UI/文档都明确提示。
- **远端共享名固定为 `J`（`\\tsclient\J`）**：RDPDR 的 PreferredDosName 只有 8 字节
  （7 字符 + NUL）。实测 Win7 的重定向器只接受盘符形态名称：`JokerShare` 会被截断且
  不创建可用挂载点（`dir \\tsclient\JokerShare` / `\\tsclient\JokerSh` 均“找不到网络路径”），
  改成 `J` 后 `net use` 显示 `\\TSCLIENT\J` 且 `dir` 可正常列出本机文件。
- **画布拖入**：`GraphicsView` 监听 Tauri webview 的 drag-drop 事件（按物理坐标换算判断
  是否落在画布内），把拖入路径经新增命令 `rdp_share_expand_paths` 展开（目录递归、
  不跟随链接、深度 16、最多 2000 个文件），走现有 `ClipboardFiles` 通道；画布有焦点时
  自动补发 Ctrl+V，否则只放入远端剪贴板并提示。拖出（远端 → 本机）明确不实现。
- **真机结果（Win7 SP1, 192.168.90.140）**：
  - `rdp_live_drive_share`（读写）：设备公告被服务器接受；远端经 `\\tsclient\J` 读本机
    `local-read.txt` 并写回 `roundtrip.txt`（内容一致），远端新建 `remote-created.txt` 成功。
  - `rdp_live_drive_share_read_only`（只读）：远端写入被拒绝，本机目录没有出现新文件，
    事件给出 `STATUS_MEDIA_WRITE_PROTECTED - 共享目录为只读，远端修改被拒绝`。
  - 日志证据：服务器对 device 27 发起 create/query information/directory notify 等 IRP；
    只读拒绝由 `ShareBackend` 的完成状态解析记录。远端 Explorer 中盘符的视觉效果由用户手工确认。
- **测试**：`jsh-rdp` 新增共享根策略单测（默认目录创建、相对路径、`..`/UNC、盘符根、
  主目录/数据目录边界、超大目录、符号链接根、NTSTATUS 映射、完成状态解析）与 Windows
  原生后端集成单测（只读拒绝写/删、读写创建/写入/目录枚举、无效 file id → INVALID_HANDLE、
  `..` 逃逸 → OBJECT_NAME_INVALID）；`app` 新增拖入路径展开（目录递归、去重、上限、
  不跟随链接）单测。

**本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、
`cargo run -p app -- --smoke`、`scripts/check_exit.ps1` 均通过；Win7 真机的
`rdp_live_password` 回归与两个共享目录用例通过。

**未完成 / 风险**：原生文件系统后端当时只接了 Windows（macOS/Linux 已在 §17 补齐 nix 后端）；
远端共享名只能是单盘符字母（Win7 限制）；服务器分配的盘符和 Explorer 显示需在真实桌面确认；
RDPDR IRP 错误提示做了 5 秒节流但繁忙目录仍可能产生多条 toast；同一远端会话内的进程
（含恶意软件）始终可以访问共享目录，这是该功能固有的信任边界。

## 16. 第十六轮改造（2026-12）：CLIPRDR 文件剪贴板协议修正、本机剪贴板与画布拖入

- **CLIPRDR 初始化**：客户端收到 Monitor Ready 后必须发一次 Format List（可为空）才算完成初始化（MS-RDPECLIP 3.2.5.1）。此前只在本地剪贴板有内容时才发，没先复制过本地内容就直接在远端 Ctrl+C 时，通道停在 Initialization，`initiate_paste` 被 crate 拒绝（“clipboard channel is not in Ready state”）。现在总是先发空列表；本地已有文件时等 Ready 后再补 `SendInitiateFileCopy`（`initiate_file_copy` 要求 Ready）。
- **只提供 CF_HDROP 的服务端（Win7 等）**：格式列表没有 `FileGroupDescriptorW` 时，主动发送 Lock Clipboard Data（ironrdp-cliprdr 0.9 没有公开 Lock/Unlock API，用 crate 自己的 PDU 编码器发送），再请求 CF_HDROP；`CB_RESPONSE_FAIL` 不再立即放弃，按 200/500/1000/2000/3000ms 退避重试（异步数据对象/AsyncFlag 需要时间就绪），耗尽后 Unlock 并放弃。响应按 DROPFILES 解析（UTF-16/ANSI、双 NUL 列表），随后按 index 走 FileContents（SIZE/RANGE）并带同一把锁的 `data_id`，整批完成或中止时释放锁。服务端重复宣告同一格式列表时不再重开粘贴（否则会 Unlock 掉正在等待响应的锁）。
- **本机剪贴板**：`write_files` 额外写入 `Preferred DropEffect = DROPEFFECT_COPY`（避免某些 shell 按“移动”处理粘贴）；新增真实系统剪贴板往返测试：写入 CF_HDROP → 用本实现读回 → 再用系统 Shell API `DragQueryFileW` 校验（资源管理器粘贴走的就是它）。文本剪贴板也改为 Rust 侧 CF_UNICODETEXT 读写（`clipboard_read_text` / `clipboard_write_text`）：WebView 失焦时 `navigator.clipboard` 会被浏览器策略拒绝，远端复制的文本会静默丢失；画布 Ctrl+V、每秒轮询、「同步剪贴板」按钮与远端文本写回都优先走 Rust，浏览器预览模式才退回 Web API。
- **远端文件写回本机后又被宣告回远端**：前端 `markRemoteFileClipboard()` 早已实现却从未接线，1 秒轮询会把刚收到的远端文件当作“本地复制”再送回远端、覆盖远端剪贴板。现在 `rdp:files` 事件处理里第一时间打标记（3 秒抑制窗口）。
- **画布拖入**：Tauri 2 在 Windows 默认 `dragDropEnabled: true` 时 WebView 的 HTML5 drop 不触发，现有实现确实用的是 `onDragDropEvent`（正确路径）；本轮修掉两个实际缺陷：事件订阅依赖每次渲染都变化的回调（异步重订阅期间会丢事件）→ 回调放进 ref、只订阅一次；命中判定只看 canvas 矩形（画布等比居中，四周黑边上的拖入被静默忽略）→ 改为整个终端窗格。
- **真机证据（Win7 SP1, 192.168.90.140）**：
  - 能力协商：`USE_LONG_FORMAT_NAMES | STREAM_FILECLIP_ENABLED | CAN_LOCK_CLIPDATA`（与 FreeRDP/IronRDP 常见组合一致，不缺宣告）。
  - 远端文件格式列表：`CF_HDROP(15) / FileNameW(49159) / FileName(49158)`（Explorer 另带 `Preferred DropEffect`、`AsyncFlag`、`DataObjectAttributesRequiringElevation`），**始终没有 FileGroupDescriptorW**。
  - 对 CF_HDROP 的 FormatDataRequest：Explorer 数据对象约 1ms 内回 `CB_RESPONSE_FAIL`；简单 owner 约 40-47 秒后回 FAIL。主动 Lock + 退避重试 6 次仍全部 FAIL；在 RDP 会话内用活的 PowerShell 进程持有 CF_HDROP（非 Explorer、非提权数据对象）也一样失败。
  - 结论：这是 Win7 终端服务剪贴板代理的服务端限制（MS-RDPECLIP 的文件流协议要求 File List + File Contents，而 File List 的唯一合法格式 `FileGroupDescriptorW` 从未被宣告）。原生 mstsc 的 CLIPRDR PDU 在 TLS 内无法抓取，本轮未能取得可对比的 mstsc 报文；文档与能力矩阵如实标注该限制。
- **测试**：`jsh-rdp` 新增/更新 CLIPRDR 单测（初始化空列表、CF_HDROP → Lock → 请求顺序、失败退避重试与放弃解锁、DROPFILES 响应进入 SIZE/RANGE 且带锁 id、完成后 Unlock、重复格式列表去重、FileGroupDescriptorW 走 crate 路径、DROPFILES 解析）；`app` 新增本机 CF_HDROP 真实往返 + `DragQueryFileW` 校验；拖入路径展开（目录递归、去重、上限、不跟随链接）单测保留。

**本轮验证**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、`cargo run -p app -- --smoke`、`scripts/check_exit.ps1`（titlebar-X，0.11s）均通过；Win7 真机的文本剪贴板双向、本地 → 远端文件剪贴板通过，远端 → 本机文件剪贴板按上述证据确认不可用。

**未完成 / 风险**：Win7 的远端 → 本机文件剪贴板仍不可用（服务端拒绝 CF_HDROP 且不提供 FileGroupDescriptorW）；mstsc 对照报文未取得（TLS 加密 + 控制客户端交互受阻），如需进一步定位需在服务端做 API 级跟踪。macOS/Linux 的文件列表剪贴板已在 §17 补齐。

## 17. 第十七轮改造（2026-12）：macOS/Linux 文件剪贴板与跨平台 RDPDR 共享目录

> 本机是 Windows：本节 macOS/Linux 内容只做过 `cfg` 隔离、源码审阅和跨目标
> `cargo check` / `clippy`（`x86_64-apple-darwin`、`aarch64-unknown-linux-musl`），
> **没有在 macOS/Linux 真机上运行验证**，不声称已真机通过。

- **新增 `jsh-clipboard` crate**：三平台统一 `read_files()` / `write_files()` /
  `read_text()` / `write_text()`。
  - **纯逻辑层**（任何平台可单测；Windows 上同时覆盖 Windows 与 Unix 两套路径语义）：
    `text/uri-list` 编解码（CRLF/LF、注释行、空行、重复行）、百分号转义、
    `file://` URI ↔ 本地路径（盘符、UNC、旧式 `C|` 写法、`localhost`、`\\?\` verbatim 前缀、
    `#`/`?` 片段剥离）、去重（Windows 语义不区分大小写）、字符串级绝对路径校验。
  - **Windows**：原 CF_HDROP / CF_UNICODETEXT 实现整体迁入（行为不变），
    真实系统剪贴板往返测试与 `DragQueryFileW` 校验保留。
  - **macOS**：NSPasteboard。文件读取 `public.file-url`（过滤非 file URL、统一解析、去重），
    写入 `clearContents` + `writeObjects`（NSURL 数组）；文本 `public.utf8-plain-text`。
    依赖 `objc2` / `objc2-app-kit` / `objc2-foundation`，只在
    `[target.'cfg(target_os = "macos")'.dependencies]` 中。
  - **Linux**：文件统一 `text/uri-list`，文本 UTF8_STRING / text。
    Wayland 优先（`wl-clipboard-rs`），X11 回退（`x11-clipboard`），按
    `WAYLAND_DISPLAY` / `DISPLAY` 选择；`JSH_CLIPBOARD_BACKEND=x11|wayland` 可强制。
    自动模式下首选后端失败且另一个显示环境存在时回退一次，最终错误同时包含两边原因；
    两者都没有时明确报「没有可用的显示服务器」。
  - **所有权 / 生命周期**：X11 的 `Clipboard` 句柄保存在进程级单例，后台所有者线程持续响应
    SelectionRequest（支持 INCR），不会“设置后立刻失效”；Wayland 由 `wl-clipboard-rs`
    默认的后台线程持有 `wl_data_source` 并服务粘贴请求，直到下一次复制替换数据源。
  - app 的 `clipboard_files.rs` 收敛为 Tauri 命令层；平台实现与纯逻辑在 `jsh-clipboard`，
    app 不再直接依赖 `windows-sys`。
- **RDPDR 共享目录跨平台**：`ironrdp-rdpdr-native 0.9.0` 自带 macOS/Linux 的 nix 后端
  （证据：crate 源码 `src/nix/backend.rs` 的 `NixRdpdrBackendFactory`；其 Cargo.toml 对
  `cfg(any(target_os = "macos", target_os = "linux"))` 声明 nix 依赖）。`jsh-rdp` 已接入：
  同一 `ShareBackend` 包装层，Windows 用 `WindowsRdpdrBackendFactory`，macOS/Linux 用
  `NixRdpdrBackendFactory`（共享名仍为 `J`，设备 id 27）。
  - nix 后端**自身不强制只读**：新增 IRP 级只读闸门（create 的写/追加/删除访问、截断式
    disposition、delete-on-close；write；set information），返回
    `STATUS_MEDIA_WRITE_PROTECTED` 并计入只读拒绝统计/提示。`MAXIMUM_ALLOWED` 浏览不拦截；
    Windows 仍由原生后端强制，包装层不重复拦截。
  - 路径穿越防护由 nix 后端负责（逐段 `openat` + `O_NOFOLLOW`；Linux 优先 `openat2` +
    `RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV`）。
- **验证**：
  - Windows 全绿：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
    `cargo test --workspace`、`npm --prefix ui run build`、`tsc --noEmit`、`cargo run -p app -- --smoke`。
  - `jsh-clipboard` 16 个单测通过（URI 编解码两套语义、去重/校验、CF_HDROP 编解码、
    真实系统剪贴板文件/文本往返）。
  - 交叉检查（**仅编译与类型检查，不是真机验证**）：`jsh-clipboard` 在
    `x86_64-apple-darwin` 与 `aarch64-unknown-linux-musl` 上 `cargo check` 与
    `cargo clippy -- -D warnings` 通过。
- **需要在 macOS / Linux 上验证的清单**：
  - macOS 真机：Finder ↔ JokerShell ↔ RDP 远端的文件复制/粘贴，文本剪贴板往返；
  - Linux 真机：Wayland（GNOME/KDE 等 data-control 可用性）、X11、XWayland 下的读写，
    以及写入后所有权是否持续（在别的应用粘贴）；
  - Linux 无显示服务器 / 剪贴板所有者无响应 / data-control 缺失时的错误提示与 X11 回退；
  - RDP 共享目录在 macOS/Linux 上的真实挂载（`\\tsclient\J`）、只读拒绝、读写往返与断开撤销；
  - 非 UTF-8 路径（Linux）：nix 工厂只接受 String，当前会明确报「不是有效 UTF-8」。
- **未完成 / 风险**：macOS/Linux 未真机运行；Wayland 依赖合成器的 data-control 协议
  （不支持时依赖 X11 回退，XWayland 未运行时不可用）；X11 所有者线程存活到进程退出或
  selection 被其它应用抢走；超大文件列表依赖 x11-clipboard 的 INCR 传输。
