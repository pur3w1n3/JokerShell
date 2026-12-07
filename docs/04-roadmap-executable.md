# 04 — 可执行开发路线图

> **v1 历史文档（已废弃）**：本文 workspace 结构、阶段任务与「不依赖 WebView/GPU」约束均属 v1；现行路线为 Tauri 2 + 系统 WebView（`ui/` React/TS 前端、`app/` Tauri 壳），以 `00-DECISION.md` v2 为准。文中 `jsh-ui`、Slint 等内容仅作历史记录，代码已归档、不在当前仓库。
> 原 v1 说明：路线已锁定（见 `00-DECISION.md`）。本文给到**命令级、文件级**计划。下一个执行者按阶段顺序推进，每阶段通过验收后再进入下一阶段。禁止改路线（见 00 §4）。

## 0. 前置准备

- 工具链：Rust stable（rustfmt / clippy）、Git、各平台 SDK
  - Windows：MSVC Build Tools
  - macOS：Xcode Command Line Tools
  - Linux：基础 dev 库（构建机用；运行时不依赖 WebView/GPU）
- **不需要**：Node、WebView、独立显卡
- 工程根目录即 `docs/` 所在目录；此处建立 Cargo workspace。

## 1. Workspace 结构（先建骨架）

包命名统一用 `jsh-` 前缀（本项目自身命名空间）。

```text
<root>/
  Cargo.toml                  # workspace 根
  crates/
    jsh-core/                 # L2 领域：模型/状态机/trait（纯逻辑，不依赖 I/O/UI）
    jsh-protocol/             # Command/Event schema + 事件总线
    jsh-session/              # L3 会话/标签/连接编排
    jsh-ssh/                  # russh 实现 SSH 相关 trait
    jsh-sftp/                 # russh-sftp 实现 FileSystem + 传输队列
    jsh-pty/                  # portable-pty + vte 终端模型
    jsh-forward/              # 本地/远程/动态转发
    jsh-rdp/                  # RdpBackend trait + 现代后端 + 老协议后端(feature)
    jsh-vnc/                  # RFB 客户端
    jsh-telnet/               # Telnet 客户端
    jsh-store/                # rusqlite + keyring + 配置
    jsh-ai/                   # LLM 客户端抽象
    jsh-mcp/                  # rmcp MCP 客户端
    jsh-ui/                   # v1 Slint（已归档，不在当前仓库）
  app/                        # 可执行入口，组装所有 crate
  docs/                       # 本套文档
```

依赖方向：`app → ui/session → core ← 各协议与存储实现`。`jsh-core` 不得依赖任何 `jsh-*` 实现 crate 或 UI 框架。

## 2. 阶段任务（按顺序）

### 阶段 0 — 契约与骨架
**目标**：可编译、可测试、软件渲染空窗口。

任务：
- 建立 workspace、CI（fmt/clippy/test）、`[workspace.package]` 统一元数据。
- `jsh-core`：定义 `Session / Connection / Transfer / Layout / Tab` 模型与状态机骨架（只定义，不含逻辑实现）。
- `jsh-protocol`：定义 `Command` / `Event` 枚举（serde 可序列化）、事件总线（带请求 ID、支持取消）。
- `jsh-ui`：最小 Slint 窗口（显示"未连接"态），**显式配置 Skia 软件渲染后端**。
- 存储与凭证 trait 定义（实现留待后续）。
- `jsh-ui` 窗口显示配置骨架（见 `05`）：颜色位数档位、自动缩放策略、主题 token 的数据结构（先定义配置 schema，不急于实现全部交互）。

验收命令：
```
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p app
```
DoD：三条检查全绿；无 GPU 环境下窗口正常显示。

### 阶段 1 — SSH 终端核心
**目标**：连真机、敲命令、分屏、恢复布局。

任务：
- `jsh-ssh`：russh 连接（密码/私钥/agent）→ session channel → 请求 PTY。
- `jsh-pty`：portable-pty reader 线程 → mpsc → vte 解析 → 终端网格。
- `jsh-ui`：Slint 自绘终端视图（文本 + 颜色，脏行重绘）；标签/分屏树。
- `jsh-session`：会话管理器、连接状态机、断线重连。
- 布局树序列化与持久化。

验收命令：
```
cargo test -p jsh-core -p jsh-pty
cargo run -p app
```
手动验证：连接真实 SSH、执行 `ls`/`top`、分屏、关闭重开后布局恢复。
DoD：终端解析单测覆盖 OSC 7/133；软件渲染下滚动流畅。

### 阶段 2 — 文件与传输
**目标**：SFTP 列目录 + 上传下载续传。

任务：
- `jsh-sftp`：`FileSystem` trait + russh-sftp 实现（readdir/stat/read/write/mkdir/rename/remove）。
- Slint 文件管理器视图（列表、路径导航）。
- 传输队列：并发限制、取消、断点续作、冲突策略、进度事件。

验收命令：
```
cargo test -p jsh-sftp
cargo run -p app
```
手动验证：列目录、上传/下载目录、中断续传、冲突策略生效。

### 阶段 3 — 转发与本地终端
任务：`jsh-forward` 三种 Forwarder + SOCKS5 解析；本地 Shell（portable-pty）；OSC 7 cwd 继承。
验收：本地转发可访问内网服务；本地终端继承当前会话工作目录。

### 阶段 4 — 图形协议（可并行）
任务：
- `jsh-rdp`：`RdpBackend` trait、现代后端、老协议后端（feature `legacy-rdp`）、Slint 帧渲染 + 输入。
- `jsh-vnc`：RFB 客户端 + 多编码回退、Slint 帧渲染。
- `jsh-telnet`：IAC 协商 + 复用终端。

验收命令：
```
cargo test -p jsh-rdp -p jsh-vnc
cargo test -p jsh-rdp --features legacy-rdp
```
手动验证：现代 RDP、老 RDP 主机、VNC、Telnet 均可连接操作。

### 阶段 5 — 增强
SUDO 状态机与探测；AI（LLM 流式）+ MCP（rmcp）；笔记 / 命令搜索 / 监控 / 备份导入导出；主题 / i18n / 托盘 / 浮动窗口。

### 阶段 6 — 打磨与分发
- `[profile.release]`：`lto = true`、`codegen-units = 1`、`strip = true`、`opt-level = "s"`、`panic = "abort"`。
- 三平台 CI 产出安装包；体积/内存实测（目标：安装包 < 40MB，常驻内存 < 120MB）。
- 凭证零明文落盘审计。

## 3. 通用完成定义（DoD）

1. `cargo fmt --check` / `cargo clippy -D warnings` / `cargo test --workspace` 全绿。
2. 手动端到端（真实环境）通过，截图/日志留档。
3. 未引入禁用依赖（WebView/Node/默认 GPU 渲染）——见 00 §4。
4. 更新 docs 对应文档的实现状态注记。

## 4. 并行化

按 crate 分人：protocol / ssh-sftp / pty-terminal / rdp-vnc / ui / store，各自 owning 一个 crate，通过 Command/Event 契约解耦。每周合并跑 `cargo test --workspace` + 三端冒烟。

## 5. 风险与缓解

| 风险 | 缓解 |
|---|---|
| 软件渲染下终端/帧渲染性能不足 | 阶段 1 做性能探针；必要时 Skia 后端或局部自绘 |
| 老协议后端跨平台构建复杂 | 可选特性 + 独立进程；优先 Windows/Linux |
| 纯 Rust 协议栈特性不全 | 后端可替换；必要时补外部库 |
| Slint 许可 | 提前确认条款；个人/开源用 GPL 路径 |
| 体积超标 | 裁剪 feature、去非必要依赖、profile 优化 |

## 6. 验证优先级

**强制**：先完成阶段 0-1，用真实主机验证架构（尤其软件渲染终端性能），再投入图形与 AI。若阶段 1 渲染性能不达标，回到 `00-DECISION` 与决策方确认，不得自行改路线。
