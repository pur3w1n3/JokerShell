# 01 — 产品定位与总体架构

> **v1 历史文档（已废弃）**：技术路线已修订为 v2（Tauri 2 + 系统 WebView + React/TS），以 `00-DECISION.md` v2 为准。下文 Slint 软件渲染架构描述仅供查阅。
> 原 v1 描述：纯 Rust 原生桌面应用，Slint 软件渲染 UI，tokio 异步核心，纯 Rust 协议栈 + FreeRDP 老协议兜底。本文据此展开架构。

## 1. 产品定位

本地优先的远程连接工作台：一个应用内管理多台远程主机，做终端、文件传输、端口转发、图形远程桌面，并可借助 AI。

- **本地优先**：连接/凭证/配置默认本地，云同步是可选增强。
- **统一工作台**：SSH / RDP / VNC / Telnet / 本地 Shell 以统一的"标签 + 分屏布局"承载。
- **低资源友好**：无 WebView、无 Node、默认无 GPU——老机器、无独显环境可运行。
- **单二进制分发**：安装配置依赖极少。

## 2. 设计原则

1. 协议与 UI 解耦：核心逻辑不依赖 UI 框架，UI 只是状态投影 + 命令入口。
2. 显式状态机：连接/传输/SUDO 用状态机，避免散落 boolean 导致竞态。
3. 事件驱动 + 异步：I/O 全走 tokio；模块间用消息/事件通信。
4. 后端可替换：每个协议是 trait + 多实现（如 RDP = IronRDP / FreeRDP）。
5. 失败可恢复：断线重连、传输续作、失败清理。
6. 安全默认：凭证入 keyring，不记明文；危险操作确认 + 审计。

## 3. 总体分层（六边形）

```
┌──────────────────────────────────────────────────────────┐
│ L4 UI 层 — Slint (.slint DSL)                             │
│  窗口/托盘/主题(i18n) · 标签与分屏布局 · 各协议视图          │
│  终端网格渲染 · RDP/VNC 帧渲染 · 通过 Command/Event 与核心通信│
└──────────────────────────────────────────────────────────┘
             ↕ Command(UI→Core) / Event(Core→UI)
┌──────────────────────────────────────────────────────────┐
│ L3 应用编排层                                              │
│  SessionManager · TabManager · TransferCoordinator · 布局编排 │
│  跨模块工作流（连接恢复、SUDO 启用、AI 工具调用）             │
└──────────────────────────────────────────────────────────┘
             ↕ trait（依赖倒置）
┌──────────────────────────────────────────────────────────┐
│ L2 领域层（纯逻辑，无 I/O/UI 框架依赖）                     │
│  模型: Session/Connection/Transfer/Layout/Tab              │
│  状态机: 连接态/传输态/SUDO 态 · 规则: 布局树变换/路径/重试   │
└──────────────────────────────────────────────────────────┘
             ↕
┌──────────────────────────────────────────────────────────┐
│ L1 基础设施层                                              │
│  SSH(russh) · SFTP · PTY(portable-pty) · 终端(vte)          │
│  RDP(IronRDP / FreeRDP) · VNC(RFB) · Telnet                │
│  SQLite(rusqlite) · keyring · arboard · rmcp · LLM client   │
└──────────────────────────────────────────────────────────┘
```

依赖方向 L4→L3→L2←L1。L2 定义 trait，L1 实现。

## 4. 运行时与并发模型

- **进程**：单 Rust 进程。Slint 事件循环与 tokio runtime 协作：Slint 主线程处理 UI，tokio 线程跑网络和 I/O，通过 channel 桥接（Slint 提供 `spawn_local`/notifier 或自定义 channel + 定时器轮询）。
- **tokio 多线程 runtime**：承载所有连接、传输、PTY 数据。
- **阻塞隔离**：PTY 读取是阻塞的 → 专用线程读取，经 `mpsc` 喂 tokio（`portable-pty` 标准模式）。FreeRDP 同步调用同理放 `spawn_blocking` 或独立线程。
- **共享状态**：`DashMap<SessionId, Arc<SessionHandle>>`；避免跨 await 持锁。
- **取消**：长任务持 `CancellationToken`，窗口/标签关闭统一取消。
- **软件渲染**：Slint 默认 Skia software 后端，纯 CPU 绘制，不加载 GPU 驱动——这是老机器可运行的关键。

## 5. 关键抽象（trait）

```text
Connectable   : connect() / disconnect() / status()        # 所有协议统一
CredentialStore: get/list/put/delete                        # keyring 实现
FileSystem    : readdir/stat/read/write/rename/remove      # SFTP 与本地统一
ProtocolBackend: 具体协议多实现                              # RdpBackend: IronRdp | FreeRdp
LayoutNode    : 布局树节点，序列化/变换为纯函数               # 可单测
TransferSink  : 传输进度/完成事件出口                        # UI 订阅
```

## 6. 消息流示例（打开 SSH 终端）

```
UI: 点击连接 → Command::OpenSession(profile_id)
 → SessionManager: keyring 取凭证 → russh 连接 → 开 session channel → 请求 PTY
 → PTY reader 线程 → mpsc → vte 解析 → 终端网格状态
 → Event::SessionReady / TerminalOutput → Slint 渲染终端视图
运行期: 键盘 → Command::WritePty → channel.write
```

## 6.1 UI 架构补充（详见 `05-ui-and-interaction-design.md`）

- **窗口显示可配置**：主窗口支持颜色位数（8/16/24/32-bit）与自动缩放（系统 DPI 自动 / 固定倍率 / 按窗口独立）；终端与 CLI 配色（提示符/命令状态/错误行/命令块）可配置。
- **SSH 三栏工作区**：左栏文件区域（SFTP 远程/本地双面板、上传下载、远程编辑）、中栏命令行（多标签 shell + 分屏 + Shell Integration）、右栏功能面板（文件传输 / 代理转发 / AI 对话 / 其他工具，可折叠拆分重排）。
- **联动**：终端 cwd（OSC 7）驱动左栏目录跳转；左栏选中文件驱动右栏传输；终端错误可交给 AI 面板解释。
- **AI 协议层**：LLM 供应商抽象 + MCP 客户端（参考开源 MCP 生态），流式输出、工具调用确认、凭证不进上下文。

## 7. 对非功能目标的支撑

| 目标 | 架构支撑 |
|---|---|
| 跨平台 | Slint/tokio/协议 crate 均跨平台；每平台编译单二进制 |
| UI 美观 | Slint 声明式 DSL + Fluent 主题 + 设计预览 |
| 体积 | 单二进制，无 WebView/Node/Chromium；默认软渲染 |
| 依赖少 | 无系统 WebView、无 GPU 依赖；安装即一个文件 |
| 老机器/协议 | 软件渲染免 GPU；FreeRDP 兜底老 RDP；russh legacy 算法；无 WebView 门槛 |
