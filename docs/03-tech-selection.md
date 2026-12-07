# 03 — 技术选型（路线已锁定）

> **v1 历史文档（已废弃）**：本文「UI 锁定 Slint 软件渲染」及老机器/无 WebView 选型依据均属 v1；现行路线为 Tauri 2 + 系统 WebView（见 `00-DECISION.md` v2），以 `ui/` 的 React/TS 前端为准。
> 原 v1 依据 `00-DECISION.md`。选型原则：纯 Rust、跨平台、维护活跃、许可宽松；**UI 必须能在无 GPU/无 WebView 的老机器运行**。crate 数据来自 crates.io / GitHub 真实项目（2026-11 调研）。

## 1. 基础

| 领域 | 选型 | 依据 |
|---|---|---|
| 异步运行时 | tokio | Rust 事实标准 |
| 并发 | dashmap / parking_lot / tokio::sync | 高并发 Map、轻量锁 |
| 错误 | thiserror + anyhow | 库/应用分层 |
| 序列化 | serde + serde_json / toml | 行业标准 |
| 日志 | tracing + tracing-subscriber | 结构化、可过滤 |

## 2. UI（锁定：Slint 软件渲染）

| 决策 | 值 |
|---|---|
| 框架 | **Slint 1.x**（声明式 `.slint` DSL，retained-mode） |
| 渲染后端 | **默认 Skia 软件渲染（纯 CPU）**；GPU 仅可选 feature |
| 理由 | 唯一有真正软件渲染的主流 Rust GUI；rproc 案例软渲染 135MB→30MB；goldstrikearch 实测原生渲染内存 79–109MB vs WebView 208–211MB |
| 许可 | GPLv3 / Royalty-Free / 商业——闭源分发须读 Royalty-Free 条款 |
| 备选（不默认） | iced（widget 最全、MIT，但依赖 GPU）；egui（GPU-first，不能关，老机器不友好） |

**注意**：Slint 软件渲染对动态图形（实时曲线）支持有限，需编译期固定结构（rproc 案例用 60 固定点解决）。终端网格渲染、RDP/VNC 帧渲染需用 Slint 的 Canvas/自绘机制，阶段 1 要验证性能。

## 3. 协议与功能 crate

| 子系统 | 选型 | 依据 |
|---|---|---|
| SSH | russh 0.6x（Apache-2.0，~1000 万下载，异步，支持 agent/转发/交互 PTY/legacy 算法） | 活跃维护，安全默认 |
| SFTP | russh-sftp 2.x | 与 russh 配套 |
| PTY | portable-pty（WezTerm 出品，跨平台 openpty/ConPTY） | 生产级，阻塞读配专用线程 |
| 终端解析 | alacritty_terminal（Apache，~280 万下载）或 vte | 前者功能全，后者轻量 |
| RDP（新） | ironrdp 0.17（MIT/Apache，纯 Rust，sans-I/O，NLA/CredSSP/TLS 1.2/1.3） | 覆盖现代 Windows |
| RDP（老协议兜底） | FreeRDP 绑定 / 独立 helper 进程（可选 feature） | IronRDP 官方明确不支持 XP/2003 的 standard RDP security 与 slow-path |
| VNC | RFB 纯 Rust（rfb / rustvncserver / 参考 DeskVNC 自研核） | 多编码回退 |
| Telnet | 自实现 + IAC 协商 | 老设备友好 |
| SQLite | rusqlite（或 sqlx 异步） | 成熟 |
| 密钥环 | keyring | 跨平台系统凭证 |
| 剪贴板 | arboard（1Password 维护，~6800 万下载） | 跨平台文本/图像 |
| MCP | rmcp（官方 Rust SDK 3.x，Apache） | 实现 MCP 2026 规范 |
| AI LLM | reqwest/async-openai 自封装 | 流式输出 |

## 4. 老机器 / 老协议专项（核心差异化）

| 场景 | 设计 |
|---|---|
| 无独立 GPU / 老显卡 | Slint 软件渲染，默认不加载 GPU 驱动 |
| 老 Windows（未装 WebView2） | 无 WebView 依赖，单二进制直接跑 |
| 老 Linux（WebKitGTK 过旧/缺失） | 无 WebView 依赖；Slint 软件渲染 + 系统基础库即可 |
| 老 RDP 主机（XP/2003/standard security/slow-path） | 自动/手动切到 FreeRDP 后端 |
| 老 SSH 服务器（旧 host key/KEX） | russh legacy 算法 feature 开关 |
| 低内存 | 原生渲染 ~30–100MB（远低于 WebView 的 208MB+） |

## 5. 体积预估（依据）

基准：Electron 安装包 80–150MB / 装后 150–370MB；Tauri 2–10MB（但依赖系统 WebView，老机器 +127~180MB）。十个框架实测 strip 后二进制：slint 13.2MiB / iced 8.5 / egui 10.5 / gpui 4.3；原生渲染内存 79–109MiB vs WebView 208–211MiB。

**JokerShell 预估（Slint 软渲染 + 协议栈，单二进制）：**
- 安装包：**~20–40MB**（Slint ~13MB + russh/IronRDP/rusqlite 等静态链接 + 资源）
- 装后占用：~50–120MB
- 若打包 FreeRDP 动态库：额外 ~5–15MB（可选，按需 feature）
- 相比捆绑浏览器内核的传统桌面方案（安装包通常上百 MB），体积约缩小一个数量级以上

## 6. 许可合规

Slint（GPLv3/RF/商业，闭源须读条款）、russh/ironrdp/rmcp（Apache/MIT 双许可）、portable-pty/arboard（MIT/Apache）多商业友好。分发附依赖许可证清单；产品名/Logo/文案原创。个人使用风险低，分发/商用咨询律师。
