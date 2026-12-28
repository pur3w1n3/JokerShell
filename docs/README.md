# JokerShell — 架构与设计文档

> 一个用 Rust 从头构建的、本地优先的跨平台远程连接客户端。
> 本文集包含早期设计、当前实现说明与迁移计划。
> 目标：跨平台、UI 美观、体积良好、依赖少、老旧机器与老旧协议可运行。
>
> **团队交接入口**：[Slint 三平台同步迁移路线](11-slint-migration-roadmap.md) · [可分派任务表](11-slint-backlog.csv)。Windows、macOS、Linux 各双架构从 M0 同步推进。v3 为迁移计划，v2 为出货基线，v1 仅供查阅。

## 文档索引（按顺序阅读）

| 文档 | 内容 | 状态 |
|---|---|---|
| [00-DECISION.md](./00-DECISION.md) | 技术路线决策，含发布基线和原生迁移目标 | v3 迁移计划 / v2 在用 |
| [01-vision-and-architecture.md](./01-vision-and-architecture.md) | 产品定位、设计原则、六边形分层架构、进程/并发模型、关键 trait、消息流 | v1 历史，仅供参考 |
| [02-subsystem-design.md](./02-subsystem-design.md) | 11 个子系统详细设计：会话/SSH-SFTP-SUDO/转发/PTY终端/RDP双后端-VNC-Telnet/存储/AI-MCP/布局/传输/安全 | v1 历史，仅供参考 |
| [03-tech-selection.md](./03-tech-selection.md) | crate 选型（含依据）、v1 UI 锁定 Slint、老机器/老协议专项、体积预估 | v1 历史，仅供参考 |
| [04-roadmap-executable.md](./04-roadmap-executable.md) | **可执行路线图**：workspace 结构、命令级阶段任务、验收命令、DoD、并行化、风险 | v1 历史；阶段 0–5 已实现，见根 `README.md` |
| [05-ui-and-interaction-design.md](./05-ui-and-interaction-design.md) | UI 与交互：窗口颜色位数/自动缩放/CLI 配色可配置、SSH 三栏工作区（左文件/中命令行/右传输-转发-AI）、AI 协议层参考开源 | v1 历史，仅供参考 |
| [06-brand-and-visual-design.md](./06-brand-and-visual-design.md) | 品牌与视觉：滑稽可爱的小丑运维吉祥物（6 状态）+ 简约商务配色系统 + 视觉语言 + 低资源适配 | 资产已产出；尚未接入 WebView UI |
| [07-graphics-acceleration.md](./07-graphics-acceleration.md) | RDP/VNC 图形路径：硬件加速解码 + CPU 兜底双路径、帧传输/上屏方案、基准与分期计划 | 调研/设计 |
| [08](08-slint-migration-study.md) · [09](09-webview2-validation.md) · [10](10-slint-term-validation.md) | UI 迁移估算、WebView2 对照、原生终端实测 | 调研记录 |
| [11-slint-migration-roadmap.md](11-slint-migration-roadmap.md) · [工单](11-slint-backlog.csv) · [验收表](11-slint-acceptance.csv) | 分工、里程碑、兼容、验收、发布和回退 | 交接稿 |
| [12-native-migration-status.md](12-native-migration-status.md) | 原生入口已实现范围、真实测试结果与未完成阻塞 | 实施状态 |

## 关键决策摘要

- **当前出货架构（v0.0.5+ 原生桌面端）**：纯 Rust + Slint 1.19.1（`backend-winit` + `renderer-skia-software`）+ `jsh-terminal-view`（`slint-term`），三平台无 WebView / Node.js / Electron 依赖；旧版 Tauri 2 + WebView 前端（`app/`、`ui/`）已移除并归档。
- **核心**：tokio 异步 + 六边形分层（`jsh-core` / `jsh-protocol` / `jsh-app-service` 业务与 UI 完全解耦）。
- **协议**：russh/SSH、russh-sftp、portable-pty、IronRDP 全栈客户端、RFB/VNC、SMB2/3 + MS-RRP、FTP/FTPS、Telnet、串口、内置 stdio & Streamable HTTP MCP 服务端（`rmcp`）。
- **体积**：Rust 核心单二进制 + 原生资源内嵌，免安装便携版与安装版双形态分发。

## 执行入口

维护现版见 [DEVELOPMENT.md](DEVELOPMENT.md)。原生迁移从 [11 的 M0](11-slint-migration-roadmap.md) 开始。`04` 为历史路线，不能用作本次迁移工单。
