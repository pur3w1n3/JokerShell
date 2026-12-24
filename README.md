<div align="center">

<img src="assets/icons/icon.png" alt="JokerShell Logo" width="96" height="96" />

# JokerShell

**本地优先、跨平台的原生远程连接工作台与 AI 运维助手**

[![License: MIT](https://img.shields.io/badge/License-MIT-10b981.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-0ea5e9.svg)](#平台与架构)
[![Core: Rust + Slint](https://img.shields.io/badge/Core-Rust%20%2B%20Slint-f97316.svg)](#平台与架构)
[![MCP Server](https://img.shields.io/badge/MCP-HTTP%20Server%20Built--in-8b5cf6.svg)](#mcp-服务端与连接标签授权)

纯 Rust 原生架构（tokio / EventBus / 20+ Crates + Slint winit/Skia 原生桌面端，无 WebView / Electron 依赖）

</div>

---

## 界面预览

### 连接管理首页与真实凭据测试
按协议与分组管理全部主机连接，支持快速搜索、收藏、键盘导航、主口令凭证保险库与本地优先持久化；新建/编辑连接内置**「测试连接」**，执行真实协议握手与凭据认证并展示逐步诊断日志。

![连接管理首页](docs/screenshots/home.png)

### 远程工作区：文件树 + 终端 + 内置 AI 助手
集成了升级版远程文件管理器与目录树（垂直层级引导线、可点击/可编辑路径面包屑、实时过滤与排序、隐藏文件开关、图标分组右键菜单含复制路径/文件名/终端联动/属性查看）、多标签嵌套分屏终端与右侧 AI 运维助手面板。

![终端与 AI 工作区](docs/screenshots/workspace.png)

### 外观主题与多套配色
提供 **16 套深浅背景配色**（含北欧极光、东京夜幕、纯黑曜石 OLED、玫瑰松、极简纸白等）、**20 种强调色**、**6 套一键主题套装**，支持 85%–150% 界面缩放、11–16px 字号与舒适/紧凑密度实时预览。

![外观与主题设置](docs/screenshots/settings-appearance.png)

### AI 助手配置
支持 OpenAI 兼容端点、Anthropic、Ollama 本地模型与一键拉取模型列表；提供四档思考强度、多套运维提示词预设、主机/动作白名单与内置工具自动调用。

![AI 配置](docs/screenshots/settings-ai.png)

### MCP 服务端与精细化授权
内置本地 **MCP HTTP 服务端**，一键生成 Claude Desktop / Cursor / Cline / VS Code / Codex 配置，并支持**手动输入 IP / 网段通配符 / 连接别名**、**手工勾选已有连接**或**按分组标签**精确限定外部 AI 客户端的访问边界。

![MCP 服务端与授权](docs/screenshots/settings-mcp.png)

---

## 核心能力说明

### 1. 全协议远程连接工作台
| 协议 | 核心能力 |
|---|---|
| **SSH / SFTP** | 多凭证认证（密码 / 私钥 / SSH Agent / 跳板机 / 多因子）、OS + 应用层双层后台保活、**弱网断联指数退避自动重连（保留标签并自动重置残留 TUI 模式）**、本地/远程/动态 SOCKS5 端口转发、SFTP 流式句柄池 + 弱网断点重试 + 原生递归目录传输 + POSIX `chmod` + 软链探测、SUDO 提权探测、隐私登录模式、OpenSSH `~/.ssh/config` 导入 |
| **RDP** | 硬件/软件解码自适应、分辨率与帧率档位/跟随窗口动态调整、TCP Keepalive 后台保活与写超时保护、双向剪贴板文本与**文件复制粘贴/拖入拖出**（支持文件夹）、可选共享目录与受限管理员（Restricted Admin） |
| **SMB / WMI** | SMB2/3 共享目录树浏览、内置文件编辑器、文件与目录上传下载、Pass-the-Hash（NT Hash）、可选启用交互式 WMI 远程命令终端、直写受限管理员开关 |
| **VNC** | RFB 图形桌面流渲染（读写分离低延迟）、拖拽与滚轮、键鼠与剪贴板同步、用户名/密码认证与 TLS 策略 |
| **FTP / FTPS** | 独立居中文件管理视图（支持匿名/认证登录）、目录树串行刷新、流式上传下载与断点续传队列 |
| **Telnet / 本地终端 / 串口** | Telnet 读写分离与 NVT 协商保活、跨平台本地 Shell（无黑框闪现 / ConPTY 自动就绪）、串口异步读写与波特率/校验/流控配置 |

### 2. 原生终端、文件管理与内置多模态查看器
- **原生 Rust 终端（`jsh-terminal-view`）**：多标签、水平/垂直嵌套分屏、独立窗口拆分与原地重连、默认 `Ctrl+C`/`Ctrl+V`（有选区复制、无选区 `SIGINT`、多行粘贴确认）、双击选词/三击选行、备用屏幕滚轮翻页（`less`/`man`/`vim`）、`Ctrl+Click` 打开链接、选中自动复制、导出完整终端输出（`.log`）、`Ctrl+F` 搜索与字号缩放。
- **高效文件管理器与内置多模态查看器**：平铺列表 / 目录树一键切换、**跟随终端目录自动同步**、系统目录与文件类型语义彩色图标、`Ctrl+C`/`Ctrl+V` 文件复制粘贴与跨平台拖入拖出、发起传输自动展开右侧传输栏；内置查看器支持**按需 Range 分段预览**（GB 级文本/日志首尾 128 KB 秒开、大二进制 32 KB 秒进 HEX、大型 ZIP/JAR/APK 仅读尾部中央目录免整包下载）、JSON 树、Markdown/CSV/SVG/图片缩放旋转。
- **丰富的外观与在线更新**：5 大区设置中心、**16 套背景配色 + 20 种强调色 + 6 套主题套装**、85%–150% 界面缩放、11–16px 字号、系统托盘常驻；提供**安装版（原地覆盖更新、保留用户数据）**与**免安装便携版**双形态分发。

### 3. 内置 AI 运维助手
- **多供应商与模型发现**：原生支持 **OpenAI 兼容端点**（OpenAI / DeepSeek / 通义 / 硅基流动 / 自建网关等）、**Anthropic Claude**、**Ollama** 本地模型，内置「获取模型」与「测试连接」。
- **内置工具调用（Function Calling）**：开箱即用，无需配置外部 MCP 客户端。AI 可直接调用只读工具查看终端输出、连接列表、活动会话与远程/本地文件；执行命令等写/危险操作默认在面板弹出**交互式审批卡片**，经人工点击「允许」才执行。
- **思考强度（Thinking / Reasoning Effort）**：支持 `关闭 / 低 / 中 / 高` 四档，适配 OpenAI `reasoning_effort`、Claude Extended Thinking 与 Ollama `think`，并在对话区以可折叠「思考过程」卡片展示。
- **多模态图片输入**：支持直接 `Ctrl+V` / `Cmd+V` 粘贴报错截图或选择本地图片提问（PNG / JPEG / WebP / GIF）。
- **提示词预设与脱敏**：内置「运维排障 / 安全审计 / 脚本编写 / Windows & SMB / 极简命令」预设；所有上下文与工具输出在发给模型前自动脱敏，绝不泄露密码或私钥。

### 4. MCP 服务端与连接标签授权
JokerShell 本身即是一个完整的标准 stdio **MCP Server**，可将连接管理、会话终端、命令执行、文件读写传输、端口转发、审计状态等能力安全暴露给外部 AI 客户端（Claude Desktop / Cursor / Cline / VS Code / Codex 等）：

- **最小权限默认只读**：不加参数时仅放行只读工具；通过 `--mcp-allow`（或环境变量 `JSH_MCP_ALLOW`）按需授予 `write`、`dangerous`、`local-fs` 或单个 `tool:<名称>`。
- **按 IP / 别名 / 已有连接 / 分组精细化隔离授权**：支持 `--mcp-allow host:<IP或别名>`（支持 `192.168.1.*` 通配符）与 `--mcp-allow tag:<分组名>`（取并集），亦可在设置界面手工勾选已有连接，防止外部 AI 越权访问生产环境。
- **独立 JSONL 审计**：所有 MCP 工具调用与授权决策独立落盘至 `data/logs/mcp-audit.log`。

外部客户端配置示例（如仅允许访问 `192.168.1.*` 与「测试环境」分组下的读写与命令执行）：

```json
{
  "mcpServers": {
    "jokershell": {
      "command": "/path/to/JokerShell",
      "args": [
        "--mcp-server",
        "--mcp-allow",
        "dangerous,host:192.168.1.*,tag:测试环境"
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
- **无 WebView / Node.js 运行时依赖**：Windows 10/11、macOS 12+、Linux（X11/Wayland）原生编译运行。

### 本地开发与编译

```bash
# 1. 开发模式运行原生桌面端
cargo run --manifest-path desktop/Cargo.toml

# 2. 编译单文件 Release 正式版
cargo build --release --manifest-path desktop/Cargo.toml
```

编译完成后，可执行文件位于 `desktop/target/release/jokershell-desktop`（Windows 为 `desktop/target/release/jokershell-desktop.exe`，CI 打包脚本会自动规范命名为 `JokerShell`）。

### 测试与自检

```bash
# 运行核心工作区单元测试
cargo test --workspace --lib --bins

# 运行原生桌面端单元测试
cargo test --manifest-path desktop/Cargo.toml --bin jokershell-desktop

# 校验原生打包脚本与 Release 流水线
python scripts/native/test_packaging.py
python scripts/native/check_workflow.py
```

---

## 平台与架构

- **跨平台支持**：Windows / macOS / Linux 原生编译与系统托盘集成，无 Electron/WebView2 运行时开销。
- **分层架构**：全部协议栈与核心状态机采用纯 Rust 实现（`crates/jsh-*`），经统一 `EventBus`（`jsh-protocol`）与 `jsh-app-service` 驱动原生 Slint 桌面界面（`desktop/`），GUI 与内置 MCP HTTP 服务端共享同一套运行时与加密存储层。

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
