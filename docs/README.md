# JokerShell — 架构与设计文档

> 一个用 Rust 从头构建的、本地优先的跨平台远程连接客户端。
> 本文集只描述**系统架构与设计逻辑**，不依赖任何既有实现；技术选型参考 GitHub 开源生态。
> 目标：跨平台、UI 美观、体积良好、依赖少、老旧机器与老旧协议可运行。
>
> **路线更新**：技术路线已于 2026-11-18 修订为 v2（Tauri 2 + 系统 WebView + React/TS）。
> 文中标注「Slint」的文档均为 v1 已废弃历史设计，仅供查阅；现行决策以 `00-DECISION.md` v2 为准。

## 文档索引（按顺序阅读）

| 文档 | 内容 | 状态 |
|---|---|---|
| [00-DECISION.md](./00-DECISION.md) | **技术路线决策（v2 已锁定）**：Tauri 2 + 系统 WebView + React/TS 前端 + 纯 Rust 协议栈；v1 Slint 软件渲染方案已废弃 | 定稿（v2 修订） |
| [01-vision-and-architecture.md](./01-vision-and-architecture.md) | 产品定位、设计原则、六边形分层架构、进程/并发模型、关键 trait、消息流 | v1 历史，仅供参考 |
| [02-subsystem-design.md](./02-subsystem-design.md) | 11 个子系统详细设计：会话/SSH-SFTP-SUDO/转发/PTY终端/RDP双后端-VNC-Telnet/存储/AI-MCP/布局/传输/安全 | v1 历史，仅供参考 |
| [03-tech-selection.md](./03-tech-selection.md) | crate 选型（含依据）、v1 UI 锁定 Slint、老机器/老协议专项、体积预估 | v1 历史，仅供参考 |
| [04-roadmap-executable.md](./04-roadmap-executable.md) | **可执行路线图**：workspace 结构、命令级阶段任务、验收命令、DoD、并行化、风险 | v1 历史；阶段 0–5 已实现，见根 `README.md` |
| [05-ui-and-interaction-design.md](./05-ui-and-interaction-design.md) | UI 与交互：窗口颜色位数/自动缩放/CLI 配色可配置、SSH 三栏工作区（左文件/中命令行/右传输-转发-AI）、AI 协议层参考开源 | v1 历史，仅供参考 |
| [06-brand-and-visual-design.md](./06-brand-and-visual-design.md) | 品牌与视觉：滑稽可爱的小丑运维吉祥物（6 状态）+ 简约商务配色系统 + 视觉语言 + 低资源适配 | 资产已产出；尚未接入 WebView UI |
| [07-graphics-acceleration.md](./07-graphics-acceleration.md) | RDP/VNC 图形路径：硬件加速解码 + CPU 兜底双路径、帧传输/上屏方案、基准与分期计划 | 调研/设计 |

## 关键决策摘要

- **UI（v2 现行）**：Tauri 2 + 系统 WebView（WebView2 / WKWebView / WebKitGTK）+ React/TypeScript/Tailwind + xterm.js；v1 的 Slint 1.x 软件渲染已废弃。
- **核心**：tokio 异步 + 六边形分层（领域层纯逻辑可测）。
- **协议**：russh/SSH、russh-sftp、portable-pty、vte、IronRDP 全栈客户端、RFB/VNC、rmcp/MCP（legacy RDP helper 为未接入占位）。
- **体积**：Rust 核心单二进制 + 前端资源内嵌；预估安装包 ~20–40MB（远小于捆绑浏览器内核的传统桌面方案）。
- **现行约束（v2）**：允许依赖系统 WebView，不预装 Node/浏览器内核；协议后端可替换；凭证入 keyring；核心不依赖 UI。v1「不得引入 WebView/GPU-default」约束已废弃。详见 00 §2/§4。

## 下一个 AI 的执行入口

直接打开 `04-roadmap-executable.md`（注意路线图文档为 v1 描述，执行时以 `00-DECISION.md` v2 为准），从"阶段 0"开始。若任一步与 v2 约束冲突，先回报用户，不要自行改路线。
