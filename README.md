<div align="center">

<img src="assets/icons/icon.png" alt="JokerShell Logo" width="96" height="96" />

# JokerShell

**本地优先、跨平台的原生远程连接工作台与 AI 运维助手**

[![License: MIT](https://img.shields.io/badge/License-MIT-10b981.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-0ea5e9.svg)](#技术栈与架构)
[![Stack: Rust + Slint](https://img.shields.io/badge/Stack-Rust%20%2B%20Slint%20%2B%20Tokio-f97316.svg)](#技术栈与架构)
[![MCP Server](https://img.shields.io/badge/MCP-Streamable%20HTTP%20Built--in-8b5cf6.svg)](#mcp-服务与精细化授权)

</div>

---

## 界面预览

### 连接管理首页
按协议与分组管理全部主机连接，支持快速搜索、收藏、键盘导航、主口令凭证保险库与真实连接诊断测试。

![连接管理首页](assets/screenshots/home.png)

### 远程工作区：文件树 + 终端 + 内置 AI 助手
集成远程/本地文件树（跟随终端工作目录同步、路径直达、实时过滤排序、隐藏文件开关与跨平台拖放传输）、多标签嵌套分屏终端、容器与 Kubernetes 管理浮窗以及右侧 AI 运维助手。

![远程工作区](assets/screenshots/workspace.png)

### 外观与主题设置
内置 **24 套深浅背景配色**、**20 种强调色**、**36 套终端配色**与 **6 套主题套装**，支持 **40%–100% 窗口整体透明度滑动条与手工输入**、85%–150% 界面缩放、11–16px 字号与舒适/紧凑密度实时预览。

![外观与主题设置](assets/screenshots/settings-appearance.png)

### AI 助手配置
支持 OpenAI 兼容端点、Anthropic（支持 Prompt Caching）与 Ollama 本地模型，提供一键拉取模型列表、连接测试、四档思考强度、多套运维提示词预设与交互式工具审批。

![AI 助手配置](assets/screenshots/settings-ai.png)

### MCP 服务端与精细化授权
内置 **MCP Streamable HTTP 服务端**，一键生成并复制 Claude Desktop / Cursor / Cline / VS Code 接入配置，支持按分组标签、主机/IP 通配符或手工勾选连接精确限定外部 AI 客户端的访问边界。

![MCP 服务配置](assets/screenshots/settings-mcp.png)

---

## 核心特性

### 1. 多协议远程连接工作台
| 协议 | 核心能力 |
|---|---|
| **SSH / SFTP** | 密码 / 私钥 / SSH Agent / 跳板机 / 多因子认证，真实连接测试与诊断日志，弱网断联指数退避自动重连，本地/远程/动态 SOCKS5 端口转发，SFTP 流式句柄池与断点续传、递归目录传输、POSIX `chmod`、软链探测、SUDO 提权探测、隐私登录模式、OpenSSH `~/.ssh/config` 导入 |
| **容器与 Kubernetes** | SSH 主机内自动只读探测 Docker / Podman / Kubernetes（`kubectl`）与 Proxmox（`pct` / `qm`），支持容器启停重启、独立容器浮窗终端及容器内文件传输通道 |
| **RDP** | 硬件/软件解码自适应、分辨率与帧率档位及跟随窗口缩放、TCP Keepalive 保活、双向剪贴板文本与文件复制粘贴/拖入拖出、可选共享目录与受限管理员（Restricted Admin） |
| **SMB / WMI** | SMB2/3 共享目录树浏览、内置文件编辑与上传下载、Pass-the-Hash（NT Hash）、可选交互式 WMI 远程命令终端 |
| **VNC** | RFB 图形桌面流渲染、键鼠与滚轮事件、双向剪贴板同步、认证与 TLS 策略 |
| **FTP / FTPS** | 独立居中文件管理视图（支持匿名与认证登录）、目录树刷新、流式上传下载与断点续传 |
| **Telnet / 本地终端 / 串口** | Telnet NVT 协商保活、跨平台本地 Shell（ConPTY / PTY）、串口异步读写及波特率/校验/流控配置 |

### 2. 原生终端、文件管理与多模态查看器
- **多标签嵌套分屏终端（`jsh-terminal-view`）**：支持水平/垂直嵌套分屏、标签拖拽分离到独立窗口与合并回主窗口、快速连接选择器、命令面板（`Ctrl+K`）、`Ctrl+F` 终端搜索、字号缩放、双击选词/三击选行、备用屏幕滚轮翻页、`Ctrl+Click` 打开链接、会话录像与日志导出。
- **远程/本地文件管理器与目录树**：平铺列表与目录树一键切换、跟随终端工作目录（CWD）自动同步、路径直达与编辑、隐藏文件开关、实时过滤与排序、`Ctrl+C`/`Ctrl+V` 与系统拖入拖出文件传输、右侧实时传输队列。
- **内置多模态文件查看器与编辑器**：支持大文件按需分段预览（GB 级文本/日志首尾分段秒开、大二进制 HEX 视图、ZIP/JAR/APK 仅读中央目录）、JSON 树浏览与节点复制、Markdown / CSV / SVG / 图片缩放旋转与语法编辑保存。
- **主题、窗口透明度与在线更新**：内置 **24 套深浅背景配色 + 20 种强调色 + 36 套终端配色 + 6 套主题套装**、窗口整体透明度滑块与手工输入（40%–100%）、85%–150% 界面缩放、11–16px 字号、舒适/紧凑密度切换与系统托盘常驻；支持安装版与便携版分发及在线更新检查。

### 3. 内置 AI 运维助手
- **多供应商实时流式输出**：原生支持 **OpenAI 兼容端点**（OpenAI / DeepSeek / 通义 / 硅基流动 / 自建网关等）、**Anthropic Claude**（支持 Prompt Caching）与 **Ollama** 本地模型，内置「获取模型」与「测试连接」。
- **内置工具调用与安全审批**：AI 可直接读取终端输出、连接列表、活动会话及远程/本地文件；写操作与高危命令默认弹出交互式审批卡片，经人工确认后执行。
- **思考强度与多模态输入**：支持 `关闭 / 低 / 中 / 高` 四档推理强度与可折叠「思考过程」展示；支持 `Ctrl+V` / `Cmd+V` 粘贴截图或附加本地图片提问；内置运维排障、安全审计、脚本编写、Windows/SMB 等提示词预设，发送前自动脱敏凭据。

### 4. MCP 服务与精细化授权
JokerShell 内置 **MCP Streamable HTTP 服务端**，复用当前桌面进程运行时与会话能力，可将连接管理、无头（Headless）会话、命令执行、远程/本地文件读写（支持 `sid: "local"` 显式访问本机工作区）与端口转发安全开放给 Claude Desktop / Cursor / Cline / VS Code 等外部 AI 客户端：

- **强制鉴权与最小权限**：自动生成高熵 Bearer Token（支持轮换与保险库保护下的历史查看）；默认只读权限，可按需切换「读写」或「高危」级别。
- **主机与分组边界控制**：支持按分组标签、主机名/IP 通配符（如 `192.168.1.*`）或手工勾选已有连接精确限定授权范围；应用自身 `data/` 与日志目录始终受保护拒绝读取。
- **独立审计日志**：所有 MCP 工具调用与授权决策独立落盘至 `data/logs/mcp-audit.log`，并可在设置页实时查看审计记录。

外部客户端接入示例（MCP Streamable HTTP，设置页支持一键复制）：

```json
{
  "mcpServers": {
    "jokershell": {
      "url": "http://127.0.0.1:18923/mcp",
      "headers": {
        "Authorization": "Bearer <your-token>"
      }
    }
  }
}
```

### 5. 本地优先安全与凭证保险库
- **加密凭证保险库**：采用 **Argon2id** 密钥派生 + **AES-256-GCM** 信封加密本地存储密码、私钥与 API Key；支持自动解锁密钥（Windows 平台使用 DPAPI 加密保护 `vault.key`）、主口令修改、加密导出，以及带二次确认的「忘记密码 / 重置保险库」（默认仅清除凭据、保留连接记录，亦可勾选一并清除）。
- **隐私登录与留痕治理**：SSH 隐私登录自动禁用远端 Shell 历史与 Agent 转发；支持会话关闭自动清理、主机密钥管理与本地审计日志。

---

## 技术栈与架构

JokerShell 采用模块化 Rust Workspace 分层架构，所有核心协议栈、状态机、加密存储与桌面 UI 均使用 Rust 实现：

| 层级 | 核心技术与 Crates | 职责 |
|---|---|---|
| **桌面 UI 与渲染** | **Slint 1.19**（`winit` + `Skia` 渲染后端）、`tray-icon`、`arboard`、`rfd` | 原生跨平台声明式界面、自定义标题栏与窗口透明度、Fluent 主题联动、系统托盘与剪贴板/文件对话框 |
| **终端视图引擎** | `jsh-terminal-view`、`vt100`、`portable-pty` | 原生终端网格渲染、选区与搜索、TUI 备用屏滚轮、本地 ConPTY/PTY 会话 |
| **异步运行时与通信** | **Tokio**、`jsh-protocol`（`EventBus`）、`jsh-app-service` | 统一异步事件总线、会话生命周期管理、传输队列调度与多窗口状态同步 |
| **远程协议栈** | `russh` / `russh-sftp`、`IronRDP`、`smb2` / `dcerpc`、`jsh-vnc`、`jsh-ftp`、`tokio-serial` | SSH/SFTP、RDP 图形桌面、SMB2/3 与 WMI、VNC（RFB）、FTP/FTPS、Telnet、串口协议实现 |
| **数据存储与安全** | `rusqlite`（SQLite）、`argon2`、`aes-gcm`、`zeroize`、Windows DPAPI | 本地连接/分组/偏好持久化、Argon2id + AES-256-GCM 凭证保险库与内存密钥清零 |
| **AI 与 MCP 集成** | `reqwest`（SSE 流式）、`rmcp`、`axum`、`serde_json` | OpenAI / Anthropic / Ollama 实时流式对话与工具调用、内置 MCP Streamable HTTP 服务端与权限拦截 |

### 目录结构概览

```text
jokershell/
├── desktop/            # Slint 原生桌面端入口、界面组件（ui/）与状态控制器（src/app/）
├── crates/
│   ├── jsh-app-service/    # 共享应用服务层（会话、文件、容器发现、AI、MCP HTTP、保险库）
│   ├── jsh-protocol/       # 统一领域模型、EventBus 与跨层协议定义
│   ├── jsh-store/          # SQLite 持久化与 Argon2id + AES-256-GCM 加密保险库
│   ├── jsh-terminal-view/  # 原生终端仿真与渲染视图组件
│   ├── jsh-ssh/            # SSH / SFTP / 端口转发 / 跳板机 / 容器连接通道
│   ├── jsh-rdp/            # RDP 图形桌面与文件剪贴板
│   ├── jsh-smb/            # SMB2/3 与 WMI 远程执行
│   ├── jsh-vnc/            # VNC (RFB) 客户端
│   ├── jsh-ftp/            # FTP / FTPS 客户端
│   ├── jsh-ai/             # 多供应商 AI 流式客户端与工具循环
│   ├── jsh-mcp/            # MCP 服务端工具集、权限策略与审计日志
│   └── ...                 # Telnet / Local Shell / Serial / FileOps / Sync 等基础 Crates
├── assets/             # 应用图标、品牌视觉资源与界面预览截图
└── scripts/            # 跨平台打包与 CI 校验脚本
```

---

## 快速开始

### 环境要求
- **Rust**：stable（≥ 1.80）
- **支持平台**：Windows 10/11、macOS 12+、Linux（X11 / Wayland）

### 本地开发与编译

```bash
# 1. 开发模式运行桌面端
cargo run --manifest-path desktop/Cargo.toml

# 2. 编译 Release 正式版
cargo build --release --manifest-path desktop/Cargo.toml
```

编译完成后，可执行文件位于 `desktop/target/release/jokershell-desktop`（Windows 为 `desktop/target/release/jokershell-desktop.exe`）。

### 测试与自检

```bash
# 运行核心工作区单元测试
cargo test --workspace --lib --bins

# 运行桌面端单元测试
cargo test --manifest-path desktop/Cargo.toml --bin jokershell-desktop

# 编译桌面端集成自测特性
cargo check --manifest-path desktop/Cargo.toml --features selftest
```

---

## 开源协议

本项目基于 **[MIT License](LICENSE)** 开源，允许自由使用、复制、修改、合并、发布、分发与用于商业用途，仅需保留版权与许可声明。
