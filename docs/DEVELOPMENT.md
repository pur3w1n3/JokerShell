# 开发与验证

> 环境：Rust stable + Node.js ≥ 18（构建前端）。
> 本文命令适用于 v2 发布基线。v3 原生迁移请从[三平台同步迁移路线](11-slint-migration-roadmap.md)及[任务表](11-slint-backlog.csv)开始，决策见 [00](00-DECISION.md)。

## 常用命令

```bash
# 构建前端（首次需要 npm install）
npm --prefix ui install
npm --prefix ui run build

# 构建（调试）与运行（Tauri 窗口）
cargo build -p app
cargo run -p app

# 开发模式（前端热更新）
npm --prefix ui run dev        # 终端 1
cargo run -p app              # 终端 2（Tauri devUrl 指向 vite）

# 端到端自检（无 UI 窗口）
cargo run -p app -- --smoke        # PTY→网格链路，预期 SMOKE_RESULT: PASS

# 两层无 UI 自检（单层也可单独运行：--verify / --selftest）
cargo run -p app -- --verify       # 协议/传输/转发/终端 crate 级真机矩阵，预期 15/15 PASS
cargo run -p app -- --selftest     # 先跑 --verify，再跑 AppRuntime/EventBus 应用层矩阵
                                   # 预期 verify 15/15 + 自检矩阵 46 项（45 PASS / 0 FAIL / 1 SKIP，RDP 无测试服务），退出码 0
# 需要 Docker 测试服务（见下文）；建议设 JSH_LOG_LEVEL=off 减少输出干扰
# 无 Docker 时：verify 只有 0/1 项能通过（仅不依赖外部服务的用例），自检矩阵会大量 FAIL；
# 这是环境缺失，不是代码回归。完整预期只适用于 Docker 服务全部在线的真机环境。

# 全量验收（fmt/clippy/测试/wire/前端构建/端到端）
python scripts/check.py

# 退出回归：启动 app（需先 cargo build -p app --features custom-protocol）
# → UIAutomation 点击标题栏 X → 断言 3 秒内进程退出码 0
powershell -ExecutionPolicy Bypass -File scripts/check_exit.ps1

# 真实服务器连接测试（WSL / Docker，验证 profile→keyring→russh→PTY 链路）
cd tests/docker && docker compose up -d && cd ../..
python tests/docker/run_connection_tests.py   # 预期 SSH_CONNECT_RESULT: PASS

# MCP 服务端联调（stdio；默认只读，写/危险工具需显式授权）
cargo run -p app -- --mcp-server
cargo run -p app -- --mcp-server --mcp-allow write,dangerous
# 本机文件工具默认只允许调用 MCP 的目录内（优先客户端 roots/list 声明的 workspace，
# 回退到启动服务端时捕获的调用方 cwd；也可用 JSH_MCP_LOCAL_ROOT 显式指定）；
# 需访问其它本机路径时加 --mcp-allow local-fs。
# 无论授权级别，JokerShell 自身 data/（数据库、vault.key、MCP 审计）与审计日志目录都拒绝。
# --mcp-server 模式不做旧数据迁移（不复制 %LOCALAPPDATA%\JokerShell 旧库/旧密钥）；
# 需要迁移旧数据时先正常启动一次 GUI。
# 审计文件：exe 同级 data/logs/mcp-audit.log（JSON Lines）
# 客户端配置模板由 设置 → 智能 → MCP 服务 → 本机服务端 生成

# 真机全功能验证矩阵（12 项：SSH 密码/密钥/初始化命令/隐私 banner、
# SFTP 列目录/上传下载/sudo 提权、端口转发 L/SOCKS5、VNC 认证+帧解码、
# Telnet 协商回显、MCP 客户端；需要 WSL/本机 docker）
python scripts/verify_live.py                 # 预期 12/12 PASS

# 打包：release（前端资源内嵌，无需 dev server）
# 必须带 --features custom-protocol：Tauri 靠该 feature 判定生产环境；
# 不带的话即使 --release 也会去请求 devUrl(http://localhost:5173)。
cargo build --release -p app --features custom-protocol
```

## 发布：打 tag 自动构建 6 平台 Release

`.github/workflows/release.yml` 在推送 `v*` tag 时自动构建并发布到 GitHub Release：

| 平台 | 架构 | Runner | 产物 |
|---|---|---|---|
| Windows | x86_64 | `windows-latest` | `JokerShell-windows-x86_64.zip` |
| Windows | arm64 | `windows-11-arm` | `JokerShell-windows-arm64.zip` |
| macOS | Intel x86_64 | `macos-15-intel` | `JokerShell-macos-x86_64.tar.gz` |
| macOS | Apple Silicon | `macos-15` | `JokerShell-macos-arm64.tar.gz` |
| Linux | x86_64 | `ubuntu-24.04` | `JokerShell-linux-x86_64.tar.gz` |
| Linux | arm64 | `ubuntu-24.04-arm` | `JokerShell-linux-arm64.tar.gz` |

发布新版本：

```bash
git tag v0.1.0
git push origin v0.1.0
```

CI 会先 `npm --prefix ui ci && npm --prefix ui run build`（前端资源内嵌），再执行
`cargo build --release -p app --features custom-protocol --target <triple>`，最后把
可执行文件、`README.md`、`LICENSE` 打包上传。手动触发 `workflow_dispatch` 只产出
Actions artifact，不创建 Release。

注意事项：

- `windows-11-arm` / `ubuntu-24.04-arm` / `macos-15-intel` 均为 GitHub 托管 Runner，
  公共仓库与私有仓库都可用（私有仓库的 arm64 规格为 2 vCPU / 8 GB，构建更慢）。
- macOS 部署目标：Intel 为 10.15（Tauri 2 下限），Apple Silicon 为 11.0；
  产物未签名/未公证，首次运行可能需要在终端执行
  `xattr -d com.apple.quarantine ./JokerShell`，或右键 → 打开。
- Linux 运行需要 WebKitGTK 4.1 / GTK3 / libayatana-appindicator3 / librsvg2；
  CI 的 apt 依赖列表即构建环境基线。
- 产物是单文件可执行程序（前端已内嵌），不是 `.msi` / `.dmg` / `.AppImage` 安装包；
  Release 同时附带 `SHA256SUMS.txt` 供校验。

## 构建产物体积

Windows/MSVC 下 debug 符号默认会生成巨大 `.pdb`，`target/` 很容易涨到几十 GB。已在
`Cargo.toml` 将 dev/test 的调试信息降为行号表（`debug = 1`）、依赖关闭调试符号
（`debug = 0`），全量校验后 `target/` 约 5 GB（原先约 44 GB）。

`target/debug/build/app/<hash>/` 下的多个目录是 Cargo 按编译单元（clippy check / test /
build、bin / test-bin）分目录的结果，属正常现象；想彻底回收用 `cargo clean`。

Windows 上建议把 `target/`、`ui/node_modules`、`ui/dist` 加入杀毒软件排除目录，避免
实时扫描造成「反复刷盘」的卡顿。

## Workspace 结构

```text
crates/
  jsh-core/       领域层：模型/状态机/trait（纯逻辑，零 I/O/UI 依赖）
  jsh-protocol/   Command/Event schema + 事件总线
  jsh-session/    L3 会话/标签/布局编排
  jsh-ssh/        russh 连接与认证（ring 密码学后端，避免 NASM/aws-lc）+ 服务端修改命令层（server_mod）
  jsh-sftp/       russh-sftp 文件系统 + 传输队列
  jsh-ftp/        FTP/FTPS 客户端（EPSV/PASV、LIST/RETR/STOR、显式 TLS）
  jsh-pty/        portable-pty + vte 终端网格
  jsh-forward/    端口转发 + SOCKS5
  jsh-rdp/        RDP IronRDP 全栈客户端（legacy helper 为未接入占位）
  jsh-clipboard/  跨平台文件/文本剪贴板（Windows CF_HDROP、macOS NSPasteboard、Linux X11/Wayland text/uri-list）
  jsh-vnc/        RFB 真实 wire I/O + 帧缓冲解码
  jsh-smb/        SMB2/3 客户端（pass-the-hash）+ DCOM/WMI 命令执行 + 服务端修改（MS-RRP 直写注册表）
  jsh-telnet/     Telnet IAC 协商
  jsh-store/      SQLite(rusqlite) 持久化 + 系统 keyring / 主口令保险库凭证 + data/vault.key 本地 DK
  jsh-ai/         LLM 供应商抽象 + 会话元信息脱敏后接入实际请求
  jsh-mcp/        MCP 工具授权 + 审计 + 真实 stdio 客户端/服务端
app/              可执行入口，组装所有 crate（Tauri 2 桌面壳）
  tests/visual_assets.rs  吉祥物/图标/主题 token 完整性校验（由 v1 视觉资产测试迁入）
ui/               React + TypeScript + Tailwind + xterm.js 前端（系统 WebView）
assets/           视觉资产：6 状态吉祥物(SVG+4档PNG) / 线性图标 / 主题 token
  generate_assets.py   资产生成器（共享图元 → SVG + PNG）
scripts/          smoke.ps1(验收) / package.ps1(打包+测量)
docs/             架构与设计文档
```

依赖方向：`app → ui/session → core ← 各协议与存储实现`。`jsh-core` 不得依赖任何
`jsh-*` 实现 crate 或 UI 框架。

## 关键决策与约束（摘要）

1. UI 采用 Tauri 2 + 系统 WebView（Windows WebView2 / macOS WKWebView / Linux WebKitGTK），前端 React + TypeScript + Tailwind + xterm.js；Slint 软件渲染为 v1 已废弃方案。
2. Rust 核心保持 tokio + 六边形分层，前端仅为视图层：状态经 Tauri 事件推送，操作经 Tauri 命令回传 EventBus。
3. RDP 使用 IronRDP 全栈客户端；legacy helper 为未接入占位（明确报错，不静默降级）。
4. 凭证默认入主口令保险库（Argon2id + AES-GCM 加密落盘，SQLite 只存密文与 wrapped_dk；首次强制设置主口令且不可恢复）；显式 `JSH_CREDENTIAL_BACKEND=keyring` 可切回系统密钥环（此时 SQLite 只存 `credential_ref`）。零明文落盘审计测试通过。
5. `jsh-core` 不依赖任何 UI / I/O crate。

> 全文见 `docs/00-DECISION.md`。
