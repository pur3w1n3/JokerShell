<div align="center">

<img src="app/icons/icon.png" alt="JokerShell Logo" width="96" height="96" />

# JokerShell

**本地优先、跨平台的现代远程连接工作台与 AI 运维助手**

[![License: MIT](https://img.shields.io/badge/License-MIT-10b981.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-0ea5e9.svg)](#平台与架构)
[![Core: Rust](https://img.shields.io/badge/Core-Rust%20%2B%20Tauri%202-f97316.svg)](#平台与架构)
[![MCP Server](https://img.shields.io/badge/MCP-Server%20Built--in-8b5cf6.svg)](#mcp-服务端与连接标签授权)

Rust 核心（tokio / EventBus / 21 Crates）+ Tauri 2 桌面壳（React + TypeScript + Tailwind + xterm.js）

</div>

---

## 界面预览

### 连接管理首页
按协议与分组管理全部主机连接，支持快速搜索、收藏、键盘导航、主口令凭证保险库与本地优先持久化。

![连接管理首页](docs/screenshots/home.png)

### 远程工作区：文件树 + 终端 + 内置 AI 助手
集成了远程文件树（SFTP / FTP / SMB）、多标签嵌套分屏终端与右侧 AI 运维助手面板，支持快捷排障、截图粘贴、思考过程折叠与写操作审批。

![终端与 AI 工作区](docs/screenshots/workspace.png)

### AI 助手配置
支持 OpenAI 兼容端点、Anthropic、Ollama 本地模型与一键拉取模型列表；提供四档思考强度、多套运维提示词预设、主机/动作白名单与内置工具自动调用。

![AI 配置](docs/screenshots/settings-ai.png)

### MCP 服务端与连接标签授权
内置标准 stdio MCP Server，一键生成 Claude Desktop / Cursor / Cline / VS Code / Codex 配置，并支持按**连接分组/标签**精确限定外部 AI 客户端的访问边界。

![MCP 服务端与连接标签授权](docs/screenshots/settings-mcp.png)

---

## 核心能力说明

### 1. 全协议远程连接工作台
| 协议 | 核心能力 |
|---|---|
| **SSH / SFTP** | 多凭证认证（密码 / 私钥 / SSH Agent / 跳板机）、本地/远程/动态 SOCKS5 端口转发、SFTP 文件浏览/编辑/拖拽上传下载/压缩传输、SUDO 提权探测、隐私登录模式 |
| **RDP** | 硬件/软件解码自适应、分辨率与帧率档位/跟随窗口动态调整、双向剪贴板文本与**文件复制粘贴/拖入拖出**（支持文件夹）、可选共享目录与受限管理员（Restricted Admin） |
| **SMB / WMI** | SMB2/3 共享目录树浏览、内置文件编辑器、文件与目录上传下载、Pass-the-Hash（NT Hash）、可选启用交互式 WMI 远程命令终端、直写受限管理员开关 |
| **VNC** | RFB 图形桌面流渲染、键鼠与剪贴板同步、用户名/密码认证与 TLS 策略 |
| **FTP / FTPS** | 远程目录树浏览、文件上传下载、压缩打包传输与断点续传队列 |
| **Telnet / 本地终端 / 串口** | Telnet 协商保活、跨平台本地 Shell（PowerShell / Bash / Zsh）、串口波特率/校验/流控配置 |

### 2. 终端与桌面交互体验
- **xterm.js 全特性终端**：多标签、水平/垂直嵌套分屏、18 套内置配色、自定义字体/行高/光标样式、`Ctrl+F` 搜索、字号缩放与会话录像。
- **高效桌面交互**：全局快捷键支持可视化自定义（自动适配 Windows/Linux `Ctrl` 与 macOS `Cmd`）、界面缩放（90%–125%）、窗口大小/位置记忆、系统托盘常驻与关闭前最小化托盘确认。
- **文件与传输中心**：统一传输队列（进度、速率、ETA、取消）、远程文本文件内置编辑器、大目录压缩上传/下载。

### 3. 内置 AI 运维助手
- **多供应商与模型发现**：原生支持 **OpenAI 兼容端点**（OpenAI / DeepSeek / 通义 / 硅基流动 / 自建网关等）、**Anthropic Claude**、**Ollama** 本地模型，内置「获取模型」与「测试连接」。
- **内置工具调用（Function Calling）**：开箱即用，无需配置外部 MCP 客户端。AI 可直接调用只读工具查看终端输出、连接列表、活动会话与远程/本地文件；执行命令等写/危险操作默认在面板弹出**交互式审批卡片**，经人工点击「允许」才执行。
- **思考强度（Thinking / Reasoning Effort）**：支持 `关闭 / 低 / 中 / 高` 四档，适配 OpenAI `reasoning_effort`、Claude Extended Thinking 与 Ollama `think`，并在对话区以可折叠「思考过程」卡片展示。
- **多模态图片输入**：支持直接 `Ctrl+V` / `Cmd+V` 粘贴报错截图或选择本地图片提问（PNG / JPEG / WebP / GIF）。
- **提示词预设与脱敏**：内置「运维排障 / 安全审计 / 脚本编写 / Windows & SMB / 极简命令」预设；所有上下文与工具输出在发给模型前自动脱敏，绝不泄露密码或私钥。

### 4. MCP 服务端与连接标签授权
JokerShell 本身即是一个完整的标准 stdio **MCP Server**，可将连接管理、会话终端、命令执行、文件读写传输、端口转发、审计状态等能力安全暴露给外部 AI 客户端（Claude Desktop / Cursor / Cline / VS Code / Codex 等）：

- **最小权限默认只读**：不加参数时仅放行只读工具；通过 `--mcp-allow`（或环境变量 `JSH_MCP_ALLOW`）按需授予 `write`、`dangerous`、`local-fs` 或单个 `tool:<名称>`。
- **按连接标签/分组隔离授权**：使用 `--mcp-allow tag:<分组名>` 限制外部 MCP 客户端只能看到并操作指定分组的连接与会话，防止越权访问生产环境。
- **独立 JSONL 审计**：所有 MCP 工具调用与授权决策独立落盘至 `data/logs/mcp-audit.log`。

外部客户端配置示例（如仅允许访问「测试环境」标签下的读写与命令执行）：

```json
{
  "mcpServers": {
    "jokershell": {
      "command": "/path/to/JokerShell",
      "args": [
        "--mcp-server",
        "--mcp-allow",
        "dangerous,tag:测试环境"
      ]
    }
  }
}
```

### 5. 安全与本地优先设计
- **凭证保险库**：支持主口令 + Argon2id + AES-256-GCM 信封加密，凭证仅存本机加密库或系统 Keyring，零云端同步。
- **隐私登录与留痕管理**：SSH 隐私登录自动禁用远端 Shell 历史与 Agent 转发；支持本机审计日志、会话结束自动清理与服务端修改审计（`SERVER-CHANGE`）。

---

## 快速开始

### 环境要求
- **Rust**：stable（≥ 1.80）
- **Node.js**：≥ 18（构建前端界面）
- **系统依赖**：Windows 10 1803+（WebView2）/ macOS 10.15+（WKWebView）/ Linux（WebKitGTK + AppIndicator）

### 本地开发与编译

```bash
# 1. 安装前端依赖并构建静态资源
npm --prefix ui install
npm --prefix ui run build

# 2. 开发模式运行（Tauri 窗口）
cargo run -p app

# 3. 编译单文件 Release 正式版（内嵌前端资源）
cargo build --release -p app --features custom-protocol
```

编译完成后，可执行文件位于 `target/release/app`（Windows 为 `target/release/app.exe`）。

### 测试与自检

```bash
# 运行 Rust 工作区单元测试
cargo test --workspace --lib --bins

# 运行前端 TypeScript 类型检查
npx --prefix ui tsc -p ui/tsconfig.json --noEmit

# 无 UI 端到端自检（需 Docker 测试环境）
cargo run -p app -- --selftest
```

---

## 平台与架构

- **跨平台支持**：Windows / macOS / Linux 原生编译与系统托盘集成，Windows Release 单二进制约 **17 MB**。
- **分层架构**：全部协议栈与核心状态机采用纯 Rust 实现（`crates/jsh-*` 共 21 个 crate），经统一 `EventBus`（`jsh-protocol`）与 Tauri 2 前端解耦通信，GUI 与 `--mcp-server` 共享同一套运行时与存储层。

## 相关文档

| 文档 | 说明 |
|---|---|
| [用户手册](docs/USER-GUIDE.md) | 界面操作、工作区、隐私登录、凭证保险库与排障 |
| [能力矩阵](docs/CAPABILITY-MATRIX.md) | 协议 × 能力 × 交付状态明细 |
| [开发与验证](docs/DEVELOPMENT.md) | 构建流程、测试矩阵与 Workspace 结构 |
| [架构与设计](docs/README.md) | 系统架构与技术选型文档 |
| [当前状态](docs/STATUS.md) | 验证记录与已知限制 |

---

## 开源协议

本项目基于最开放的 **[MIT License](LICENSE)** 开源——允许自由使用、复制、修改、合并、发布、分发、再授权及用于商业用途，仅需保留版权与许可声明。
