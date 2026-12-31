//! JokerShell MCP 服务端：把本程序的能力暴露给外部 AI 客户端
//! （Claude Desktop / Cursor / Cline / VS Code / Continue / Codex / OpenCode 等）。
//!
//! 传输：MCP 标准 stdio（换行分隔的 JSON-RPC 2.0 消息）——
//! 与官方 rmcp 客户端互通（已通过真机 wire 验证）。
//! 外部客户端配置：`{"mcpServers":{"jokershell":{"command":".../app.exe","args":["--mcp-server"]}}}`
//!
//! **鉴权模型（诚实说明）**：stdio 传输没有 token，也不校验 token；能启动本进程的
//! 本机用户就已拥有进程权限。访问控制靠两层：
//! 1. 启动参数授权（`--mcp-allow read,write,dangerous` / `--mcp-allow tool:<名称>`）；
//! 2. 每个工具的风险级别（ReadOnly / Write / Dangerous），默认只放行只读工具。
//!
//! HTTP 传输（127.0.0.1 + Bearer token）尚未实现，原 `ServerIdentity` 预留已移除。
//!
//! 工具目录见 [`tool_catalog`]；完整能力矩阵见 docs/CAPABILITY-MATRIX.md。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::mpsc;

use jsh_core::{DomainError, Result};
use serde_json::{json, Value};

use crate::{AuthDecision, ToolDescriptor, ToolPolicy, ToolRisk};

/// 本服务端支持的 MCP 协议版本（新的在前）。
/// initialize 时：客户端请求的版本在列表内就原样回显，否则回复最新支持版本
/// （MCP 规范要求的降级行为，客户端可据此决定是否继续）。
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// stdio 单行 JSON-RPC 请求上限（4 MiB），防止恶意客户端用超长行打爆内存。
const MAX_INPUT_LINE_BYTES: usize = 4 * 1024 * 1024;
/// 并发 tools/call 上限：长调用不会无限堆积任务。
const MAX_CONCURRENT_TOOL_CALLS: usize = 32;

/// 返回协商后的协议版本。
fn negotiate_protocol_version(requested: &str) -> &'static str {
    SUPPORTED_PROTOCOL_VERSIONS
        .iter()
        .copied()
        .find(|v| *v == requested)
        .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0])
}

/// 取消令牌：客户端发 `notifications/cancelled` 时置位。
/// 后端在长循环里轮询 `is_cancelled()`，或 `await cancelled()`。
#[derive(Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        // notify_one 会在无等待者时保留一个许可，避免 cancel 与 await 之间的竞态丢通知。
        self.notify.notify_one();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// 等待取消（已取消时立即返回）。
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.notify.notified();
            // 先创建 notified 再复查，避免 cancel 落在检查与 await 之间丢通知。
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// 是否为同一个令牌（在途表清理时避免误删同 id 的新请求）。
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cancelled, &other.cancelled)
    }
}

/// 一次工具调用的上下文：取消令牌 + 本机文件系统授权 + 允许的连接标签范围。
#[derive(Clone, Default)]
pub struct CallContext {
    pub cancel: CancelToken,
    /// 是否显式授权访问任意本机路径（`--mcp-allow local-fs`）。
    /// 即使为 true，本应用自身数据目录/审计日志仍由 app 侧路径策略拒绝。
    pub local_fs_unrestricted: bool,
    /// 允许访问的连接分组/标签（`--mcp-allow tag:<名称>`）；为空表示不按标签限制。
    pub allowed_tags: Vec<String>,
    /// 允许访问的连接 IP / 主机 / 别名（`--mcp-allow host:<IP或别名>`）；与 `allowed_tags` 取并集，全空表示不限制。
    pub allowed_hosts: Vec<String>,
    /// MCP 客户端通过 `roots/list` 声明的工作区根目录（默认本机文件授权根目录；
    /// 仅接受通过安全校验的目录，允许位于服务端 cwd 之外，见 [`JshMcpServer::fetch_client_roots`]）。
    pub local_roots: Vec<PathBuf>,
    /// 启动/构造服务端时的调用目录（`current_dir` 快照；无客户端 roots 时的兜底）。
    pub caller_cwd: Option<PathBuf>,
    /// 是否显式授予了 Dangerous 风险级别（`--mcp-allow dangerous`）。
    /// 未授权时 app 侧必须拒绝会隐式触发命令执行/清理/代理/跳板等危险配置的操作。
    pub dangerous: bool,
}

/// 工具后端：把 MCP 工具调用转成实际命令（由 app 侧接入 EventBus/runtime/store）。
///
/// 授权（风险级别 / 工具白名单）已由 [`JshMcpServer`] 完成，后端只负责参数校验与执行。
#[async_trait::async_trait]
pub trait Backend: Send + Sync + 'static {
    async fn call_tool(&self, tool: &str, args: &Value, ctx: &CallContext) -> Result<Value>;
}

/// 单个工具的完整定义（名称 / 说明 / 风险 / JSON Schema）。
struct ToolSpec {
    name: &'static str,
    description: &'static str,
    risk: ToolRisk,
    schema: Value,
}

fn prop(kind: &str, description: &str) -> Value {
    json!({ "type": kind, "description": description })
}

fn prop_default(kind: &str, description: &str, default: Value) -> Value {
    json!({ "type": kind, "description": description, "default": default })
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": true,
    })
}

/// 全部工具定义。顺序即 GUI 与 tools/list 的展示顺序。
///
/// 能力与风险分级（默认只放行 ReadOnly）：
/// - 连接 / 会话 / 终端 / 命令 / 文件 / 转发 / 传输 / 设置读取为 ReadOnly；
/// - 增删改连接、连接/关闭/重连、写终端输入、文件写入、转发增删、设置更新为 Write；
/// - 命令执行、删除连接/文件、服务端审计面修改为 Dangerous。
fn tool_specs() -> Vec<ToolSpec> {
    vec![
        // ── 连接管理 ──
        ToolSpec {
            name: "list_profiles",
            description: "列出所有已保存的连接配置（id/名称/协议/地址/用户名/分组）。",
            risk: ToolRisk::ReadOnly,
            schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "get_profile",
            description: "按 id 读取单个连接配置的详情（不含密码/私钥明文）。",
            risk: ToolRisk::ReadOnly,
            schema: schema(json!({ "id": prop("string", "连接 id（数字字符串）") }), &["id"]),
        },
        ToolSpec {
            name: "create_profile",
            description: "新建连接。connection 字段与 GUI 新建连接表单一致（name/kind/host/port/username/password/authMethod...）；凭证写入凭证后端，不回显。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "connection": {
                        "type": "object",
                        "description": "NewConnection 表单对象（camelCase）。kind: 0 SSH/1 RDP/2 VNC/3 Telnet/4 FTP/5 SMB/6 串口。",
                        "additionalProperties": true,
                    }
                }),
                &["connection"],
            ),
        },
        ToolSpec {
            name: "update_profile",
            description: "编辑连接。password/keys 留空时保留原凭证；id 不变。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "id": prop("string", "连接 id"),
                    "connection": { "type": "object", "description": "同 create_profile 的 NewConnection 对象", "additionalProperties": true },
                }),
                &["id", "connection"],
            ),
        },
        ToolSpec {
            name: "delete_profile",
            description: "删除连接配置及其凭证（不可恢复）。",
            risk: ToolRisk::Dangerous,
            schema: schema(json!({ "id": prop("string", "连接 id") }), &["id"]),
        },
        ToolSpec {
            name: "connect_profile",
            description: "按 id 创建一个独立的 MCP 无头会话（不出现在操作员窗口、不改变操作员活动会话），返回该会话 sid。后续 read_terminal/send_input/run_command 等请显式传入返回的 sid；省略 sid 时只路由到 MCP 自己的会话。",
            risk: ToolRisk::Write,
            schema: schema(json!({ "id": prop("string", "连接 id") }), &["id"]),
        },
        ToolSpec {
            name: "reconnect_session",
            description: "原地重连 MCP 自己创建的独立会话（复用同一 sid，可省略 profileId/tabId 从当前 MCP 会话推导；不能重连操作员窗口会话）。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "sid": prop("string", "MCP 会话 id"),
                    "profileId": prop("string", "可选：连接 id（旧 MCP 会话已不存在时使用）"),
                    "tabId": prop("string", "可选：标签 id（旧 MCP 会话已不存在时使用）"),
                }),
                &["sid"],
            ),
        },
        ToolSpec {
            name: "close_session",
            description: "关闭会话（SSH 关闭前会按设置做服务端自动清理）。",
            risk: ToolRisk::Write,
            schema: schema(json!({ "sid": prop("string", "会话 id") }), &["sid"]),
        },
        // ── 会话与终端 ──
        ToolSpec {
            name: "list_sessions",
            description: "列出 MCP 独立会话（默认只含 MCP 无头会话，含 id/名称/协议/状态/headless/owner/active/guiActive；不会把操作员窗口会话当作 MCP 目标）。可选 includeGui=true 同时列出操作员会话以供识别。",
            risk: ToolRisk::ReadOnly,
            schema: schema(
                json!({
                    "includeGui": prop_default("boolean", "可选：是否包含操作员窗口会话（默认 false）", json!(false)),
                }),
                &[],
            ),
        },
        ToolSpec {
            name: "read_terminal",
            description: "读取终端纯文本快照（缺省使用当前 MCP 独立会话，不会操作操作员窗口的活动会话）。tail 只返回末尾 N 行，默认 200、上限 2000。",
            risk: ToolRisk::ReadOnly,
            schema: schema(
                json!({
                    "sid": prop("string", "可选：MCP 会话 id（connect_profile 返回）；缺省为当前 MCP 会话"),
                    "tail": prop_default("integer", "可选：只返回末尾 N 行（1–2000，默认 200）", json!(200)),
                }),
                &[],
            ),
        },
        ToolSpec {
            name: "send_input",
            description: "向 MCP 独立会话终端写入原始输入（可含回车）。缺省不会写入操作员窗口的活动会话。",
            risk: ToolRisk::Dangerous,
            schema: schema(
                json!({
                    "sid": prop("string", "可选：MCP 会话 id（connect_profile 返回）；缺省为当前 MCP 会话"),
                    "data": prop("string", "要写入的原始数据（\\r 回车）"),
                }),
                &["data"],
            ),
        },
        ToolSpec {
            name: "run_command",
            description: "在 MCP 独立会话 shell 中执行一条命令并等待结束：唯一哨兵标记 + 超时 + 输出上限。缺省不会使用操作员窗口的活动会话。交互式全屏程序（vim/top）不保证可用。远程临时命令/脚本请在远端临时目录（如 /tmp/<任务>_<pid>，Windows 远端用 %TEMP%）中执行并清理，避免污染用户的工作目录和系统服务。",
            risk: ToolRisk::Dangerous,
            schema: schema(
                json!({
                    "sid": prop("string", "可选：MCP 会话 id（connect_profile 返回）；缺省为当前 MCP 会话"),
                    "command": prop("string", "要执行的命令行"),
                    "timeoutMs": prop_default("integer", "超时毫秒（默认 30000，上限 120000）", json!(30000)),
                    "maxOutputBytes": prop_default("integer", "输出上限字节（默认 65536，上限 262144）", json!(65536)),
                }),
                &["command"],
            ),
        },
        ToolSpec {
            name: "resize_terminal",
            description: "调整终端尺寸（cols × rows）。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "sid": prop("string", "会话 id"),
                    "cols": prop("integer", "列数"),
                    "rows": prop("integer", "行数"),
                }),
                &["sid", "cols", "rows"],
            ),
        },
        // ── 文件 ──
        ToolSpec {
            name: "list_directory",
            description: "列出目录。sid 指定会话时优先用该会话的 SFTP / SMB；无会话则读本机目录。path 缺省为 /。本机路径默认只允许 MCP 工作目录内（优先 JSH_MCP_LOCAL_ROOT；其次客户端 roots/list 声明的 workspace（经安全校验，可位于服务端 cwd 之外）；其次设置项 mcpLocalRoot；均无或不可用时回退到系统临时目录下的 JokerShell_TmpData，绝不使用安装目录），--mcp-allow local-fs 可放开；JokerShell 自身 data/ 与日志始终拒绝。",
            risk: ToolRisk::ReadOnly,
            schema: schema(
                json!({
                    "path": prop_default("string", "目录路径", json!("/")),
                    "sid": prop("string", "可选：会话 id（传 \"local\" 强制操作本机；省略时若有活动远程会话则操作远程，无活动会话或路径为 Windows 盘符路径时操作本机）"),
                }),
                &[],
            ),
        },
        ToolSpec {
            name: "stat_path",
            description: "读取文件/目录元信息（大小、是否目录）。",
            risk: ToolRisk::ReadOnly,
            schema: schema(
                json!({
                    "path": prop("string", "路径"),
                    "sid": prop("string", "可选：会话 id（传 \"local\" 强制操作本机；省略时若有活动远程会话则操作远程，无活动会话或路径为 Windows 盘符路径时操作本机）"),
                }),
                &["path"],
            ),
        },
        ToolSpec {
            name: "read_file",
            description: "读取文本文件（默认上限 256 KB，最大 1 MB）。二进制文件返回明确错误。本机路径默认只允许 MCP 工作目录内（优先 JSH_MCP_LOCAL_ROOT；其次客户端 roots/list 声明的 workspace（经安全校验，可位于服务端 cwd 之外）；其次设置项 mcpLocalRoot；均无或不可用时回退到系统临时目录下的 JokerShell_TmpData，绝不使用安装目录），--mcp-allow local-fs 可放开；JokerShell 自身 data/ 与日志始终拒绝。",
            risk: ToolRisk::ReadOnly,
            schema: schema(
                json!({
                    "path": prop("string", "路径"),
                    "sid": prop("string", "可选：会话 id（传 \"local\" 强制操作本机；省略时若有活动远程会话则操作远程，无活动会话或路径为 Windows 盘符路径时操作本机）"),
                    "maxBytes": prop_default("integer", "读取上限字节（默认 262144，上限 1048576）", json!(262144)),
                }),
                &["path"],
            ),
        },
        ToolSpec {
            name: "write_file",
            description: "覆盖写入文本文件（创建或截断）。内容上限 1 MB。传 sid 可直接写入该会话的远端主机（脚本/配置请直接落到远端临时目录，如 /tmp/<任务>_<pid>，不要先在本地写好再上传）；缺省写入 MCP 本机工作目录。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "path": prop("string", "路径"),
                    "content": prop("string", "文件内容"),
                    "sid": prop("string", "可选：会话 id（传 \"local\" 强制操作本机；省略时若有活动远程会话则操作远程，无活动会话或路径为 Windows 盘符路径时操作本机）"),
                }),
                &["path", "content"],
            ),
        },
        ToolSpec {
            name: "make_directory",
            description: "新建目录（单层，父目录必须存在）。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "path": prop("string", "目录路径"),
                    "sid": prop("string", "可选：会话 id（传 \"local\" 强制操作本机；省略时若有活动远程会话则操作远程，无活动会话或路径为 Windows 盘符路径时操作本机）"),
                }),
                &["path"],
            ),
        },
        ToolSpec {
            name: "rename_path",
            description: "重命名/移动文件或目录。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "from": prop("string", "原路径"),
                    "to": prop("string", "新路径"),
                    "sid": prop("string", "可选：会话 id（传 \"local\" 强制操作本机；省略时若有活动远程会话则操作远程，无活动会话或路径为 Windows 盘符路径时操作本机）"),
                }),
                &["from", "to"],
            ),
        },
        ToolSpec {
            name: "delete_path",
            description: "删除文件；目录会递归删除（不可恢复）。",
            risk: ToolRisk::Dangerous,
            schema: schema(
                json!({
                    "path": prop("string", "路径"),
                    "sid": prop("string", "可选：会话 id（传 \"local\" 强制操作本机；省略时若有活动远程会话则操作远程，无活动会话或路径为 Windows 盘符路径时操作本机）"),
                }),
                &["path"],
            ),
        },
        ToolSpec {
            name: "upload_file",
            description: "上传已存在的本地文件到远端目录并等待完成（SFTP 传输队列或 FTP 会话）。仅用于传输已有本地文件/二进制资产；AI 生成的脚本或文本请直接用 write_file（带 sid）写入远端，无需本地落盘再上传。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "sid": prop("string", "会话 id"),
                    "localPath": prop("string", "本地文件路径"),
                    "remoteDir": prop("string", "远端目标目录"),
                }),
                &["sid", "localPath", "remoteDir"],
            ),
        },
        ToolSpec {
            name: "download_file",
            description: "下载远端文件到本地路径并等待完成（SFTP 传输队列或 FTP 会话）。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "sid": prop("string", "会话 id"),
                    "remotePath": prop("string", "远端文件路径"),
                    "localPath": prop("string", "本地目标路径"),
                }),
                &["sid", "remotePath", "localPath"],
            ),
        },
        ToolSpec {
            name: "upload_compressed",
            description: "压缩上传：本地打包 tar.gz → 上传 → 远端解压到目录。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "sid": prop("string", "会话 id"),
                    "localPath": prop("string", "本地文件或目录"),
                    "remoteDir": prop("string", "远端目标目录"),
                }),
                &["sid", "localPath", "remoteDir"],
            ),
        },
        ToolSpec {
            name: "download_compressed",
            description: "压缩下载：远端打包 tar.gz → 下载 → 本地解压。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "sid": prop("string", "会话 id"),
                    "remotePath": prop("string", "远端文件或目录"),
                    "localDir": prop("string", "本地目标目录"),
                }),
                &["sid", "remotePath", "localDir"],
            ),
        },
        // ── 端口转发 ──
        ToolSpec {
            name: "list_forwards",
            description: "列出某会话的活跃端口转发。",
            risk: ToolRisk::ReadOnly,
            schema: schema(json!({ "sid": prop("string", "会话 id") }), &["sid"]),
        },
        ToolSpec {
            name: "add_forward",
            description: "新增端口转发。kind: L 本地 / R 远程 / D 动态(SOCKS5)。listen 仅允许本机回环地址（127.0.0.1 / localhost / [::1]），端口范围 1–65535。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "sid": prop("string", "会话 id"),
                    "kind": prop("string", "L | R | D（也接受 0/1/2）"),
                    "listen": prop("string", "监听地址，仅允许本机回环地址（127.0.0.1 / localhost / [::1]）与端口 1–65535，如 127.0.0.1:8080"),
                    "target": prop("string", "目标地址，如 10.0.0.5:80（D 可留空）"),
                }),
                &["sid", "kind", "listen"],
            ),
        },
        ToolSpec {
            name: "remove_forward",
            description: "移除端口转发。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "sid": prop("string", "会话 id"),
                    "forwardId": prop("integer", "转发 id（list_forwards 返回）"),
                }),
                &["sid", "forwardId"],
            ),
        },
        // ── 传输队列 ──
        ToolSpec {
            name: "list_transfers",
            description: "列出在途传输任务（会话/方向/源/目标/进度）。",
            risk: ToolRisk::ReadOnly,
            schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "cancel_transfer",
            description: "取消一个在途传输任务。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({ "transferId": prop("integer", "传输任务 id（list_transfers 返回）") }),
                &["transferId"],
            ),
        },
        // ── 设置（安全子集）──
        ToolSpec {
            name: "get_settings",
            description: "读取设置的安全子集（终端/外观/日志开关；不含 AI key、MCP env、凭证）。",
            risk: ToolRisk::ReadOnly,
            schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "update_settings",
            description: "更新安全设置子集：terminal / accent / background / uiScale / uiFontSize / uiDensity。其中 accent / background 仅接受受支持的外观预设 id（当前值可通过 get_settings 读取）。不接受 AI key、凭证、保险库、日志与清理开关。",
            risk: ToolRisk::Write,
            schema: schema(
                json!({
                    "patch": {
                        "type": "object",
                        "description": "AppSettings 的安全子集补丁（camelCase）",
                        "additionalProperties": true,
                    }
                }),
                &["patch"],
            ),
        },
        // ── 服务端修改（最高授权）──
        ToolSpec {
            name: "smb_restricted_admin_status",
            description: "查询目标 Windows 的 RDP 受限管理员开关（只读注册表）。",
            risk: ToolRisk::ReadOnly,
            schema: schema(json!({ "sid": prop("string", "SMB 会话 id") }), &["sid"]),
        },
        ToolSpec {
            name: "smb_enable_restricted_admin",
            description: "直接写目标注册表启用受限管理员（DisableRestrictedAdmin=0，写后回读）。",
            risk: ToolRisk::Dangerous,
            schema: schema(json!({ "sid": prop("string", "SMB 会话 id") }), &["sid"]),
        },
        ToolSpec {
            name: "ssh_server_audit_status",
            description: "查询目标 SSH 登录审计面（uid/sudo/pam_lastlog/auditd）。",
            risk: ToolRisk::ReadOnly,
            schema: schema(json!({ "sid": prop("string", "SSH 会话 id") }), &["sid"]),
        },
        ToolSpec {
            name: "ssh_server_modify",
            description: "修改目标 SSH 登录审计面并回读验证：remove_current_login（去除本次登录记录）/ disable_lastlog / audit_exclude_self / restore。",
            risk: ToolRisk::Dangerous,
            schema: schema(
                json!({
                    "sid": prop("string", "SSH 会话 id"),
                    "action": prop("string", "remove_current_login | disable_lastlog | audit_exclude_self | restore"),
                }),
                &["sid", "action"],
            ),
        },
        ToolSpec {
            name: "cleanup_session",
            description: "清理会话痕迹：本机审计日志行（purgeAudit，默认 true）与服务端登录记录（server，默认 false，沿用清理设置）。",
            risk: ToolRisk::Dangerous,
            schema: schema(
                json!({
                    "sid": prop("string", "会话 id"),
                    "purgeAudit": prop_default("boolean", "删除该会话写入的本机审计日志行", json!(true)),
                    "server": prop_default("boolean", "对目标执行服务端登录记录清理（需清理设置开启）", json!(false)),
                }),
                &["sid"],
            ),
        },
    ]
}

/// 对外公开的工具目录（名称 / 说明 / 风险级），供 `mcp_server_info` 与文档生成使用。
pub fn tool_catalog() -> Vec<ToolDescriptor> {
    tool_specs()
        .into_iter()
        .map(|s| ToolDescriptor {
            name: s.name.to_string(),
            description: s.description.to_string(),
            risk: s.risk,
        })
        .collect()
}

fn tools_json() -> Vec<Value> {
    tool_specs()
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "description": s.description,
                "inputSchema": s.schema,
            })
        })
        .collect()
}

fn find_spec(name: &str) -> Option<ToolSpec> {
    tool_specs().into_iter().find(|s| s.name == name)
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 审计摘要：只写元信息（路径/字节数/会话/退出码），绝不写文件内容、终端文本或参数。
fn audit_summary(name: &str, result: &Result<Value>) -> String {
    let Ok(v) = result else {
        return format!("error: {}", result.as_ref().unwrap_err());
    };
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let meta = match name {
        "read_file" => Some(format!("path={} bytes={}", s("path"), n("size"))),
        "write_file" => Some(format!("path={} bytes={}", s("path"), n("bytes"))),
        "read_terminal" => Some(format!(
            "session={} lines={}",
            s("sessionId"),
            n("totalLines")
        )),
        "run_command" => Some(format!(
            "session={} exit={} timedOut={}",
            s("sessionId"),
            v.get("exitCode")
                .map(|x| x.to_string())
                .unwrap_or_else(|| "null".into()),
            v.get("timedOut").and_then(Value::as_bool).unwrap_or(false)
        )),
        "list_directory" => Some(format!(
            "path={} entries={}",
            s("path"),
            v.get("entries")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0)
        )),
        "list_profiles" | "list_sessions" | "list_transfers" | "list_forwards" => Some(format!(
            "items={}",
            v.as_array().map(|a| a.len()).unwrap_or(0)
        )),
        "upload_file" | "download_file" | "upload_compressed" | "download_compressed" => {
            Some(format!("transfer={} state={}", s("transferId"), s("state")))
        }
        _ => None,
    };
    match meta {
        Some(m) => format!("ok: {m}"),
        None => format!("ok: {}", truncate_chars(&v.to_string(), 120)),
    }
}

/// 审计关联的会话：只看显式的会话参数，不猜测。
fn session_hint(args: &Value) -> Option<String> {
    ["sid", "sessionId", "session"]
        .iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 会访问本机文件系统的工具：仅在调用这些工具时向客户端请求 roots/list，
/// 避免普通连接/会话工具调用被额外的客户端往返拖慢。
fn tool_uses_local_fs(name: &str) -> bool {
    matches!(
        name,
        "list_directory"
            | "read_file"
            | "write_file"
            | "stat_path"
            | "make_directory"
            | "rename_path"
            | "delete_path"
            | "upload_file"
            | "download_file"
            | "upload_compressed"
            | "download_compressed"
    )
}

/// 未授权时的可行动错误：说明缺哪一级、如何开启。
fn auth_error(name: &str, risk: ToolRisk) -> DomainError {
    let level = match risk {
        ToolRisk::ReadOnly => "read",
        ToolRisk::Write => "write",
        ToolRisk::Dangerous => "dangerous",
    };
    DomainError::user(format!(
        "工具 {name}（风险 {risk:?}）未获授权：需要 {level} 级授权。\
         启动 --mcp-server 时加 `--mcp-allow {level}`（或 `--mcp-allow tool:{name}`）后重启；\
         默认策略只放行只读工具。"
    ))
}

/// 单个 tools/call 请求实例的跟踪信息：generation 区分复用同一 JSON-RPC id 的新旧请求。
#[derive(Clone)]
struct RequestSlot {
    generation: u64,
    token: CancelToken,
}

/// MCP 服务端门面。
pub struct JshMcpServer {
    backend: Arc<dyn Backend>,
    policy: std::sync::RwLock<ToolPolicy>,
    audit: std::sync::Mutex<crate::AuditLog>,
    /// 允许访问的连接分组/标签（为空表示不限制）。
    allowed_tags: std::sync::RwLock<Vec<String>>,
    /// 允许访问的连接 IP / 主机 / 别名（与 allowed_tags 取并集，全空表示不限制）。
    allowed_hosts: std::sync::RwLock<Vec<String>>,
    /// 在途请求：规范化 id → 请求实例（generation + 取消令牌）。
    inflight: std::sync::Mutex<HashMap<String, RequestSlot>>,
    /// 已收到但处理任务尚未登记的 tools/call 请求（保证取消通知与请求的到达顺序竞态安全）。
    pending_requests: std::sync::Mutex<HashMap<String, RequestSlot>>,
    /// 单调递增的请求实例代号，避免复用同一 JSON-RPC id 时旧请求的操作误伤新请求。
    next_request_generation: AtomicU64,
    /// 服务端主动发往客户端（stdio writer）的消息通道，用于 `roots/list` 等请求。
    outgoing: std::sync::Mutex<Option<mpsc::Sender<String>>>,
    /// 服务端发起的请求等待客户端响应：规范化 id → oneshot。
    pending_server_requests:
        std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>,
    next_server_request: AtomicU64,
    /// 客户端 `initialize` 是否声明 `capabilities.roots`。
    client_roots_capable: AtomicBool,
    /// 缓存的客户端 roots 目录（`None` = 尚未成功获取）。
    client_roots: std::sync::RwLock<Option<Vec<PathBuf>>>,
    /// 串行化 roots/list 获取，避免并发工具调用重复请求。
    roots_fetch_lock: tokio::sync::Mutex<()>,
    /// 构造服务端时的调用目录快照（调用方 cwd）。
    caller_cwd: Option<PathBuf>,
    /// 并发 tools/call 上限（防止恶意客户端用大量长调用打爆任务/内存）。
    call_semaphore: tokio::sync::Semaphore,
}

impl JshMcpServer {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Self {
            backend,
            policy: std::sync::RwLock::new(ToolPolicy::new()),
            audit: std::sync::Mutex::new(crate::AuditLog::new()),
            allowed_tags: std::sync::RwLock::new(Vec::new()),
            allowed_hosts: std::sync::RwLock::new(Vec::new()),
            inflight: std::sync::Mutex::new(HashMap::new()),
            pending_requests: std::sync::Mutex::new(HashMap::new()),
            next_request_generation: AtomicU64::new(1),
            outgoing: std::sync::Mutex::new(None),
            pending_server_requests: std::sync::Mutex::new(HashMap::new()),
            next_server_request: AtomicU64::new(1),
            client_roots_capable: AtomicBool::new(false),
            client_roots: std::sync::RwLock::new(None),
            roots_fetch_lock: tokio::sync::Mutex::new(()),
            caller_cwd: std::env::current_dir().ok(),
            call_semaphore: tokio::sync::Semaphore::new(MAX_CONCURRENT_TOOL_CALLS),
        }
    }

    /// 清空构造时捕获的调用方 cwd。内置 HTTP MCP 运行在 GUI 进程内，其 cwd 不是
    /// AI 客户端工作目录（安装版通常是安装目录），不应作为本机文件默认工作根；
    /// 清空后 HTTP 模式只使用显式配置/客户端 roots（若可用）或安全临时目录回退。
    pub fn clear_caller_cwd(&mut self) {
        self.caller_cwd = None;
    }

    /// 在请求行被读入时同步登记 tools/call 的 pending 槽位，
    /// 使紧随其后的 `notifications/cancelled` 能按请求实例取消，而不污染后续复用 id 的请求。
    fn note_incoming(&self, line: &str) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match value {
            Value::Array(items) => {
                for item in items {
                    self.note_incoming_value(&item);
                }
            }
            other => self.note_incoming_value(&other),
        }
    }

    fn note_incoming_value(&self, value: &Value) {
        if value.get("method").and_then(Value::as_str) != Some("tools/call") {
            return;
        }
        let Some(id) = value.get("id") else {
            return;
        };
        let key = id_key(id);
        let slot = RequestSlot {
            generation: self.next_request_generation.fetch_add(1, Ordering::SeqCst),
            token: CancelToken::new(),
        };
        self.pending_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, slot);
    }

    fn take_or_create_request_slot(&self, key: &str) -> RequestSlot {
        if let Some(slot) = self
            .pending_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)
        {
            return slot;
        }
        RequestSlot {
            generation: self.next_request_generation.fetch_add(1, Ordering::SeqCst),
            token: CancelToken::new(),
        }
    }

    /// 绑定/解绑 stdio writer 通道（`run_transport` 期间有效）。
    fn set_outgoing(&self, tx: Option<mpsc::Sender<String>>) {
        *self
            .outgoing
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = tx;
    }

    /// 记录客户端 roots 能力；`initialize` 时调用并清空旧缓存。
    fn set_client_roots_capability(&self, capable: bool) {
        self.client_roots_capable.store(capable, Ordering::SeqCst);
        *self
            .client_roots
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 客户端通知 roots 变化：清空缓存，下次工具调用重新获取。
    fn invalidate_client_roots(&self) {
        *self
            .client_roots
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 解析服务端发起请求的客户端响应（没有 `method` 的 JSON-RPC 响应消息）。
    fn resolve_server_request(&self, id: &Value, response: &Value) -> bool {
        let key = id_key(id);
        let sender = self
            .pending_server_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        match sender {
            Some(tx) => {
                let _ = tx.send(response.clone());
                true
            }
            None => false,
        }
    }

    /// 向客户端发起 `roots/list` 请求，解析为本地目录列表。
    async fn fetch_client_roots(&self) -> Option<Vec<PathBuf>> {
        let tx = self
            .outgoing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let seq = self.next_server_request.fetch_add(1, Ordering::SeqCst);
        let id = Value::String(format!("joker-roots-{seq}"));
        let key = id_key(&id);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.pending_server_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), reply_tx);
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "roots/list",
        });
        let Ok(encoded) = serde_json::to_string(&request) else {
            self.pending_server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            return None;
        };
        if tx.try_send(encoded).is_err() {
            self.pending_server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            return None;
        }
        let response = match tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            reply_rx,
        )
        .await
        {
            Ok(Ok(response)) => response,
            _ => {
                self.pending_server_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
                return None;
            }
        };
        // 客户端明确返回错误（不支持/临时失败）时不缓存空结果，下次调用重试。
        if response.get("error").is_some() {
            return None;
        }
        let roots = response
            .pointer("/result/roots")
            .and_then(Value::as_array)?;
        let mut out: Vec<PathBuf> = Vec::new();
        let mut seen: Vec<PathBuf> = Vec::new();
        for root in roots {
            let Some(uri) = root.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(path) = file_uri_to_path(uri) else {
                continue;
            };
            if !client_root_allowed(&path) {
                continue;
            }
            // 去重按规范化后的真实路径判断，但保留原始（已解析 URI 的）路径形态，
            // 避免 Windows 下 canonicalize 的 \\?\ 前缀影响下游路径策略。
            let dedupe_key = path.canonicalize().unwrap_or_else(|_| path.clone());
            if seen.contains(&dedupe_key) {
                continue;
            }
            seen.push(dedupe_key);
            out.push(path);
            if out.len() >= 16 {
                break;
            }
        }
        Some(out)
    }

    /// 获取客户端 workspace roots（带缓存）。客户端未声明 roots 时返回空。
    /// 获取超时/错误时不缓存，后续调用会重试。
    async fn client_roots_for_call(&self) -> Vec<PathBuf> {
        if std::env::var_os("JSH_MCP_LOCAL_ROOT")
            .is_some_and(|v| !v.is_empty())
        {
            return Vec::new();
        }
        if !self.client_roots_capable.load(Ordering::SeqCst) {
            return Vec::new();
        }
        if let Some(cached) = self
            .client_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return cached;
        }
        let _guard = self.roots_fetch_lock.lock().await;
        if let Some(cached) = self
            .client_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return cached;
        }
        let Some(roots) = self.fetch_client_roots().await else {
            // 超时 / 客户端报错 / 当前传输不支持服务端发起请求：不写入永久空缓存。
            return Vec::new();
        };
        *self
            .client_roots
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(roots.clone());
        roots
    }

    /// 预先批准某工具（启动参数 `--mcp-allow tool:<名称>`）。
    pub fn grant(&self, tool: &str) {
        self.policy.write().unwrap().grant(tool);
    }

    /// 预先批准某风险级别（启动参数 `--mcp-allow write/dangerous`）。
    pub fn grant_risk(&self, risk: ToolRisk) {
        self.policy.write().unwrap().grant_risk(risk);
    }

    /// 显式授权本机文件系统访问（启动参数 `--mcp-allow local-fs`）。
    /// 应用自身数据目录/审计日志仍由 app 侧路径策略拒绝。
    pub fn grant_local_fs(&self) {
        self.policy.write().unwrap().grant_scope("local-fs");
    }

    /// 本机文件系统访问是否已显式授权。
    pub fn local_fs_unrestricted(&self) -> bool {
        self.policy.read().unwrap().scope_granted("local-fs")
    }

    /// 限制 MCP 服务端只能访问指定分组/标签的连接（`--mcp-allow tag:<名称>`）。
    /// 可多次调用以允许多个标签；不调用则默认不按标签限制。
    pub fn grant_tag(&self, tag: &str) {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            return;
        }
        {
            let mut tags = self.allowed_tags.write().unwrap();
            if !tags.iter().any(|t| t.eq_ignore_ascii_case(trimmed)) {
                tags.push(trimmed.to_string());
            }
        }
        self.policy
            .write()
            .unwrap()
            .grant_scope(&format!("tag:{trimmed}"));
    }

    /// 当前允许的连接分组/标签快照（空 = 不限制）。
    pub fn allowed_tags(&self) -> Vec<String> {
        self.allowed_tags.read().unwrap().clone()
    }

    /// 限制 MCP 服务端只能访问指定 IP / 主机 / 别名的连接（`--mcp-allow host:<IP或别名>`）。
    /// 与 `grant_tag` 取并集；两者均为空则默认不限制。
    pub fn grant_host(&self, host: &str) {
        let trimmed = host.trim();
        if trimmed.is_empty() {
            return;
        }
        {
            let mut hosts = self.allowed_hosts.write().unwrap();
            if !hosts.iter().any(|h| h.eq_ignore_ascii_case(trimmed)) {
                hosts.push(trimmed.to_string());
            }
        }
        self.policy
            .write()
            .unwrap()
            .grant_scope(&format!("host:{trimmed}"));
    }

    /// 当前允许的连接 IP / 主机 / 别名快照（空 = 不限制）。
    pub fn allowed_hosts(&self) -> Vec<String> {
        self.allowed_hosts.read().unwrap().clone()
    }

    /// 当前授权摘要。
    pub fn policy_summary(&self) -> crate::PolicySummary {
        self.policy.read().unwrap().summary()
    }

    /// 审计落盘文件（MCP 模式无 GUI，落盘是主要出口）。返回设置后的路径。
    pub fn set_audit_file(
        &self,
        path: impl Into<std::path::PathBuf>,
    ) -> std::io::Result<std::path::PathBuf> {
        let path = path.into();
        self.audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_file(path.clone())?;
        Ok(path)
    }

    /// 当前审计文件路径（未设置时为 None）。
    pub fn audit_file(&self) -> Option<std::path::PathBuf> {
        self.audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .file()
            .map(|p| p.to_path_buf())
    }

    /// 审计记录（最近调用，供 UI/日志查看）。
    pub fn audit_entries(&self) -> Vec<crate::AuditEntry> {
        self.audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries()
            .to_vec()
    }

    /// 记录非工具调用的服务端事件（启动授权等）到同一审计出口。
    pub fn record_audit(&self, tool: &str, decision: AuthDecision, summary: &str) {
        self.audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(tool, decision, summary);
    }

    async fn call(&self, name: &str, args: &Value, ctx: &CallContext) -> Result<Value> {
        let Some(spec) = find_spec(name) else {
            return Err(DomainError::user(format!(
                "未知工具: {name}（用 tools/list 查看可用工具）"
            )));
        };
        let descriptor = ToolDescriptor {
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            risk: spec.risk,
        };
        let decision = self
            .policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .decide(&descriptor);
        let result = match decision {
            AuthDecision::Allowed => self.backend.call_tool(name, args, ctx).await,
            AuthDecision::RequiresConfirmation => Err(auth_error(name, spec.risk)),
            AuthDecision::Denied => Err(DomainError::user(format!("工具 {name} 被当前策略拒绝"))),
        };
        let summary = audit_summary(name, &result);
        self.audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_with_session(
                name,
                decision,
                &summary,
                session_hint(args).as_deref(),
            );
        result
    }

    /// 供集成自检与 HTTP 传输使用的单条 JSON-RPC 请求入口（与 stdio 共用同一 `handle`）。
    /// 在调用时（future 首次被轮询前）同步登记 pending 请求，保证紧随其后的取消通知
    /// 不会因任务调度顺序丢失，同时不会污染后续复用同 id 的请求。
    #[doc(hidden)]
    pub fn handle_line<'a>(
        &'a self,
        line: &'a str,
    ) -> impl std::future::Future<Output = Option<Value>> + 'a {
        self.note_incoming(line);
        self.handle(line)
    }

    /// 处理一条 JSON-RPC 消息（可能是单个对象，也可能是批量数组），
    /// 返回响应；纯通知（或全通知批次）返回 None。
    async fn handle(&self, line: &str) -> Option<Value> {
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                // JSON-RPC 2.0：解析错误必须回复 -32700（即使原消息可能是通知）。
                return Some(rpc_error(Value::Null, -32700, "Parse error"));
            }
        };
        // JSON-RPC 2.0 批量请求：数组逐项处理，通知不产生响应。
        // 已知限制：同一批内按顺序处理（合法但不并发）；跨批次的请求由
        // run_stdio 各自 spawn，互不阻塞。批内若同时含长调用与针对它的
        // cancelled 通知，取消要等长调用结束才被处理。
        if let Some(items) = req.as_array() {
            if items.is_empty() {
                return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
            }
            let mut responses = Vec::new();
            for item in items.clone() {
                if let Some(r) = self.handle_value(item).await {
                    responses.push(r);
                }
            }
            return if responses.is_empty() {
                None
            } else {
                Some(Value::Array(responses))
            };
        }
        self.handle_value(req).await
    }

    /// 处理单个 JSON-RPC 消息（对象）。
    async fn handle_value(&self, req: Value) -> Option<Value> {
        if !req.is_object() {
            // 批量数组里的非对象元素：id 未知，按规范回 null id 的 -32600。
            return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
        }
        // 服务端主动请求（如 roots/list）的客户端响应：无 method、带 result/error。
        if req.get("method").is_none()
            && (req.get("result").is_some() || req.get("error").is_some())
        {
            if let Some(id) = req.get("id") {
                self.resolve_server_request(id, &req);
            }
            return None;
        }
        let id = req.get("id").cloned();
        let method = match req.get("method").and_then(Value::as_str) {
            Some(m) => m.to_string(),
            None => {
                // 缺少 method：返回 -32600 Invalid Request，不能静默丢弃导致客户端挂起。
                return Some(rpc_error(
                    id.unwrap_or(Value::Null),
                    -32600,
                    "Invalid Request",
                ));
            }
        };
        let params = req.get("params").cloned().unwrap_or(json!({}));

        // 通知没有 id：取消通知作用到在途请求，其余通知静默处理。
        if id.is_none() {
            if method == "notifications/cancelled" {
                if let Some(rid) = params.get("requestId") {
                    self.cancel_inflight(rid);
                }
            } else if method == "notifications/roots/list_changed" {
                self.invalidate_client_roots();
            }
            return None;
        }
        let id = id.unwrap_or(Value::Null);

        match method.as_str() {
            "initialize" => {
                let Some(version) = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                else {
                    return Some(rpc_error(
                        id,
                        -32602,
                        "Invalid params: initialize 需要 protocolVersion",
                    ));
                };
                let roots_capable = params
                    .get("capabilities")
                    .and_then(|c| c.get("roots"))
                    .is_some();
                self.set_client_roots_capability(roots_capable);
                Some(rpc_result(
                    id,
                    json!({
                        "protocolVersion": negotiate_protocol_version(version),
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {"name": "jokershell", "version": env!("CARGO_PKG_VERSION")},
                        "instructions": "JokerShell MCP 服务端：连接管理、会话/终端、命令执行、文件读写与传输、端口转发、传输队列、设置子集、服务端修改。默认只放行只读工具；写/危险工具需启动时 --mcp-allow 授权。MCP 连接隔离于操作员窗口：connect_profile 创建独立无头会话并返回 sid（不会出现在 GUI 标签栏、不会改变操作员活动会话），后续终端/文件工具请显式使用该 sid；省略 sid 时只使用当前 MCP 会话，绝不默认落到操作员窗口的会话。list_sessions 默认只列出 MCP 独立会话（includeGui=true 可查看操作员会话）。本机文件工具默认只允许 MCP 工作目录内的路径（优先 JSH_MCP_LOCAL_ROOT，其次客户端 roots/list 声明的 workspace，其次设置项 mcpLocalRoot；无可用配置时回退到系统临时目录下的 JokerShell_TmpData，绝不使用安装目录），且任何授权级别都不能读取 JokerShell 自身 data/ 与审计日志。远程操作约定：在远端会话执行临时命令/脚本时，请使用远端临时目录（如 /tmp/<任务名>_<pid>，Windows 远端用 %TEMP%）并在结束后清理，避免污染用户的工作目录和系统服务；需要编写脚本/配置文件时，直接用 write_file 并传入该会话 sid 写入远端目标路径（必要时先 make_directory），不要先在本地写一份再用 upload_file 上传；upload_file 仅用于传输已存在的本地文件/二进制资产。端口转发 listen 仅允许本机回环地址（127.0.0.1 / localhost / [::1]）与端口 1–65535。",
                    }),
                ))
            }
            "ping" => Some(rpc_result(id, json!({}))),
            "tools/list" => Some(rpc_result(id, json!({"tools": tools_json()}))),
            "tools/call" => {
                let key = id_key(&id);
                let slot = self.take_or_create_request_slot(&key);
                let Some(name) = params
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return Some(rpc_error(
                        id,
                        -32602,
                        "Invalid params: tools/call 需要非空 name",
                    ));
                };
                let arguments = match params.get("arguments") {
                    Some(v) if v.is_object() => v.clone(),
                    Some(Value::Null) | None => json!({}),
                    Some(_) => {
                        return Some(rpc_error(
                            id,
                            -32602,
                            "Invalid params: arguments 必须是对象",
                        ))
                    }
                };
                if let Some(missing) = missing_required_args(name, &arguments) {
                    return Some(rpc_error(
                        id,
                        -32602,
                        format!("Invalid params: 缺少参数 {missing}"),
                    ));
                }
                let token = slot.token.clone();
                let generation = slot.generation;
                {
                    let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                    map.insert(
                        key.clone(),
                        RequestSlot {
                            generation,
                            token: token.clone(),
                        },
                    );
                }
                // 并发闸门：排队等待期间仍可被 notifications/cancelled 中断。
                let mut permit: Option<tokio::sync::SemaphorePermit<'_>> = None;
                let mut cancelled_while_waiting = false;
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        cancelled_while_waiting = true;
                    }
                    p = self.call_semaphore.acquire() => {
                        permit = p.ok();
                    }
                }
                let outcome = if cancelled_while_waiting {
                    Err(DomainError::user("调用已取消（notifications/cancelled）"))
                } else if permit.is_none() {
                    Err(DomainError::user("MCP 服务端并发调用槽暂不可用，请稍后重试"))
                } else {
                    let local_roots = if tool_uses_local_fs(name) {
                        self.client_roots_for_call().await
                    } else {
                        Vec::new()
                    };
                    let dangerous = self
                        .policy
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .risk_granted(ToolRisk::Dangerous);
                    let ctx = CallContext {
                        cancel: token.clone(),
                        local_fs_unrestricted: self.local_fs_unrestricted(),
                        allowed_tags: self.allowed_tags(),
                        allowed_hosts: self.allowed_hosts(),
                        local_roots,
                        caller_cwd: self.caller_cwd.clone(),
                        dangerous,
                    };
                    let outcome = self.call(name, &arguments, &ctx).await;
                    drop(permit.take());
                    outcome
                };
                drop(permit);
                self.finish_inflight(&key, generation, &token);
                let payload = match outcome {
                    Ok(value) => json!({
                        "content": [{"type": "text", "text": serde_json::to_string_pretty(&value).unwrap_or_default()}],
                        "isError": false,
                    }),
                    Err(e) => json!({
                        "content": [{"type": "text", "text": e.to_string()}],
                        "isError": true,
                    }),
                };
                Some(rpc_result(id, payload))
            }
            other => Some(rpc_error(id, -32601, format!("Method not found: {other}"))),
        }
    }

    /// 取消在途/待登记的请求（`notifications/cancelled` 的 requestId 与请求 id 同型）。
    ///
    /// 只取消当前实际存在（inflight 或已收到但尚未登记）的请求实例；对已完成或
    /// 未知 id 的延迟/重复取消直接忽略，绝不写入会误伤后续复用同 id 请求的暂存。
    fn cancel_inflight(&self, request_id: &Value) {
        let key = id_key(request_id);
        {
            let map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = map.get(&key) {
                slot.token.cancel();
                return;
            }
        }
        let pending = self
            .pending_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = pending.get(&key) {
            slot.token.cancel();
        }
    }

    /// 请求结束后清理在途表；只在 generation 与令牌都相同时删除，
    /// 避免误删复用同 id 的新请求实例。
    fn finish_inflight(&self, key: &str, generation: u64, token: &CancelToken) {
        let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(key)
            .is_some_and(|slot| slot.generation == generation && slot.token.same(token))
        {
            map.remove(key);
        }
    }

    /// 以 stdio 传输运行 MCP 服务端（阻塞直到客户端关闭 stdin）。
    ///
    /// stdio 没有 token 鉴权：不要在此处打印或校验任何“会话密钥”。
    pub async fn run_stdio(self: Arc<Self>) -> Result<()> {
        tracing::info!("JokerShell MCP 服务端已启动（stdio）");
        self.run_transport(tokio::io::stdin(), tokio::io::stdout())
            .await
    }

    /// 在任意读写流上运行 MCP 传输（stdio 与协议级单测共用）。
    ///
    /// 读取循环只负责分发：每条消息一个独立 task，长调用不会阻塞 ping 或
    /// notifications/cancelled；所有响应经单条 mpsc 通道交由 writer task
    /// 串行写出，避免并发响应字节交错。
    async fn run_transport<R, W>(self: Arc<Self>, input: R, output: W) -> Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::channel::<String>(64);
        // 安装服务端主动请求（roots/list）的写出通道；writer task 负责按行写回客户端。
        self.set_outgoing(Some(tx.clone()));
        let writer = tokio::spawn(async move {
            let mut out = output;
            while let Some(encoded) = rx.recv().await {
                if out.write_all(encoded.as_bytes()).await.is_err()
                    || out.write_all(b"\n").await.is_err()
                    || out.flush().await.is_err()
                {
                    break;
                }
            }
        });

        let mut reader = BufReader::new(input);
        let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        let mut read_error: Option<DomainError> = None;
        loop {
            let raw = match read_bounded_line(&mut reader, MAX_INPUT_LINE_BYTES).await {
                Ok(BoundedLine::Line(line)) => line,
                Ok(BoundedLine::Eof) => break,
                Ok(BoundedLine::TooLong) => {
                    // 超长行已被有界消费/丢弃；回 JSON-RPC 错误后继续服务，
                    // 不中断已并行执行的在途请求。
                    let error = rpc_error(
                        Value::Null,
                        -32600,
                        format!(
                            "Invalid Request: 请求行超过大小上限（{MAX_INPUT_LINE_BYTES} 字节）"
                        ),
                    );
                    if let Ok(encoded) = serde_json::to_string(&error) {
                        let _ = tx.send(encoded).await;
                    }
                    continue;
                }
                Err(e) => {
                    read_error = Some(DomainError::protocol(
                        "mcp",
                        format!("读取请求失败: {e}"),
                    ));
                    break;
                }
            };
            let line = match String::from_utf8(raw) {
                Ok(line) => line,
                Err(_) => {
                    let error = rpc_error(Value::Null, -32700, "Parse error: 请求行不是有效 UTF-8");
                    if let Ok(encoded) = serde_json::to_string(&error) {
                        let _ = tx.send(encoded).await;
                    }
                    continue;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let request = line.trim().to_string();
            // 在派发任务前同步登记 tools/call 的 pending 请求实例，
            // 保证随后到达的 notifications/cancelled 不会因任务调度顺序丢失。
            self.note_incoming(&request);
            let server = self.clone();
            let tx = tx.clone();
            // 已完成的请求句柄不能永久累积（长驻服务端会无限增长）。
            tasks.retain(|t| !t.is_finished());
            tasks.push(tokio::spawn(async move {
                if let Some(response) = server.handle(&request).await {
                    if let Ok(encoded) = serde_json::to_string(&response) {
                        let _ = tx.send(encoded).await;
                    }
                }
            }));
        }
        // 客户端关闭输入即会话结束：中断未完成的调用，避免挂住进程。
        for task in &tasks {
            task.abort();
        }
        self.set_outgoing(None);
        self.pending_server_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        drop(tx);
        let _ = writer.await;
        if let Some(e) = read_error {
            return Err(e);
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Line(Vec<u8>),
    /// 该行超过上限：已有限内存地消费并丢弃到行尾，调用方可回 JSON-RPC 错误后继续读取。
    TooLong,
}

/// 有界按行读取：内存只保留至多 `max_bytes` 的单行；
/// 超限行不保留内容，但会继续消费至换行并返回 [`BoundedLine::TooLong`]，
/// 从而保持流帧同步、不终止整个服务端（也绝不先无界 read_line 再检查）。
async fn read_bounded_line<R>(reader: &mut R, max_bytes: usize) -> std::io::Result<BoundedLine>
where
    R: AsyncBufRead + Unpin,
{
    let mut out: Vec<u8> = Vec::new();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if too_long {
                return Ok(BoundedLine::TooLong);
            }
            if out.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            return Ok(BoundedLine::Line(out));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if too_long {
                reader.consume(take);
                return Ok(BoundedLine::TooLong);
            }
            if out.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Ok(BoundedLine::TooLong);
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(BoundedLine::Line(out));
        }
        let len = available.len();
        if too_long {
            reader.consume(len);
            continue;
        }
        if out.len().saturating_add(len) > max_bytes {
            too_long = true;
            out.clear();
            reader.consume(len);
            continue;
        }
        out.extend_from_slice(available);
        reader.consume(len);
    }
}

#[cfg(windows)]
fn is_unc_or_device_path(path: &Path) -> bool {
    let text = path.to_string_lossy().replace('/', "\\");
    text.starts_with("\\\\") || text.starts_with("\\??\\")
}

#[cfg(not(windows))]
fn is_unc_or_device_path(_path: &Path) -> bool {
    false
}

/// 组件感知的规范化路径前缀判断（Windows 不区分大小写）。
fn path_within(child: &Path, root: &Path) -> bool {
    fn norm(p: &Path) -> String {
        let s = p
            .to_string_lossy()
            .replace('/', std::path::MAIN_SEPARATOR_STR);
        let trimmed = s.trim_end_matches(std::path::MAIN_SEPARATOR);
        let s = if trimmed.is_empty() || trimmed.ends_with(':') {
            format!("{trimmed}{}", std::path::MAIN_SEPARATOR)
        } else {
            trimmed.to_string()
        };
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s
        }
    }
    let c = norm(child);
    let r = norm(root);
    if r.is_empty() {
        return false;
    }
    if c == r {
        return true;
    }
    if r.ends_with(std::path::MAIN_SEPARATOR) {
        c.starts_with(&r)
    } else {
        c.starts_with(&format!("{r}{}", std::path::MAIN_SEPARATOR))
    }
}

/// 客户端 roots 的安全校验：
/// - 必须是存在的目录；
/// - 拒绝文件系统根 / 盘符根、UNC / 设备 / verbatim 路径；
/// - 拒绝用户主目录及其祖先目录（避免一次授权覆盖整个用户目录）。
///
/// 客户端（Claude Desktop / Cursor / VS Code 等）进程 cwd 与服务端 cwd 往往不同，
/// 其通过 `roots/list` 明确声明的工作区目录就是授权根；不再要求位于调用方 cwd 内。
fn client_root_allowed(path: &Path) -> bool {
    if !path.is_dir() || is_unc_or_device_path(path) {
        return false;
    }
    let Ok(canon) = path.canonicalize() else {
        return false;
    };
    // 盘符根 / 文件系统根没有任何 Normal 组件。
    if !canon
        .components()
        .any(|c| matches!(c, Component::Normal(_)))
    {
        return false;
    }
    // 拒绝主目录及主目录的祖先（例如 C:\Users\user、C:\Users、C:\）。
    if let Some(home) = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
    {
        if let Ok(home_canon) = home.canonicalize() {
            if path_within(&home_canon, &canon) {
                return false;
            }
        }
    }
    true
}

/// 解析 MCP roots 的 `file://` URI 为本地路径（支持百分号编码、Windows 盘符与 UNC）。
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let trimmed = uri.split(['?', '#']).next().unwrap_or(uri);
    let prefix = trimmed.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &trimmed[7..];
    if rest.is_empty() {
        return None;
    }
    // file:///path 或 file:///C:/path：没有 authority。
    if rest.starts_with('/') {
        let decoded = percent_decode(rest)?;
        let mut path = decoded;
        #[cfg(windows)]
        {
            let bytes = path.as_bytes();
            if bytes.len() >= 3
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
            {
                path = path[1..].to_string();
            }
        }
        return Some(PathBuf::from(path));
    }
    // file://host/share/path：UNC 路径（Windows）或 //host/path。
    // file://localhost/... 按本机路径处理后缀（常见于本地客户端生成的 URI）。
    let (host, tail) = rest.split_once('/')?;
    let host = host.trim();
    let decoded_tail = percent_decode(tail)?;
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        let mut path = format!("/{decoded_tail}");
        #[cfg(windows)]
        {
            let bytes = path.as_bytes();
            if bytes.len() >= 3
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
            {
                path = path[1..].to_string();
            }
        }
        return Some(PathBuf::from(path));
    }
    let tail = decoded_tail;
    #[cfg(windows)]
    {
        Some(PathBuf::from(format!(
            r"\\{}\{}",
            host,
            tail.replace('/', r"\")
        )))
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from(format!("//{host}/{tail}")))
    }
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// JSON-RPC 成功响应。
fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// JSON-RPC 错误响应。
fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

/// 请求 id 的规范化键：数字 7 与字符串 "7" 是不同请求，不能互相取消。
fn id_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_else(|_| "null".to_string())
}

/// 按工具 schema 的 required 列表检查参数，返回第一个缺失项。
fn missing_required_args(name: &str, args: &Value) -> Option<String> {
    let spec = find_spec(name)?;
    let required = spec.schema.get("required")?.as_array()?.clone();
    required
        .iter()
        .filter_map(Value::as_str)
        .find(|k| args.get(*k).is_none())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingBackend {
        calls: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait::async_trait]
    impl Backend for RecordingBackend {
        async fn call_tool(&self, tool: &str, args: &Value, _ctx: &CallContext) -> Result<Value> {
            self.calls
                .lock()
                .unwrap()
                .push((tool.to_string(), args.clone()));
            match tool {
                "read_file" => Ok(json!({
                    "path": args.get("path").and_then(Value::as_str).unwrap_or(""),
                    "size": 7,
                    "content": "secret-content",
                })),
                "read_terminal" => Ok(json!({
                    "sessionId": args.get("sid").and_then(Value::as_str).unwrap_or("active"),
                    "text": "中".repeat(200),
                    "totalLines": 200,
                })),
                _ => Ok(json!({"ok": true})),
            }
        }
    }

    fn server_with(backend: Arc<RecordingBackend>) -> JshMcpServer {
        JshMcpServer::new(backend)
    }

    fn server() -> JshMcpServer {
        server_with(Arc::new(RecordingBackend::default()))
    }

    #[test]
    fn catalog_covers_core_capabilities_and_has_unique_names() {
        let cat = tool_catalog();
        let names: std::collections::HashSet<_> = cat.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names.len(), cat.len(), "工具名不得重复");
        for name in [
            "list_profiles",
            "create_profile",
            "connect_profile",
            "read_terminal",
            "run_command",
            "read_file",
            "upload_file",
            "add_forward",
            "update_settings",
            "ssh_server_modify",
        ] {
            assert!(names.contains(name), "缺少工具 {name}");
        }
    }

    #[test]
    fn catalog_risk_levels_are_explicit() {
        let cat = tool_catalog();
        let risk = |n: &str| cat.iter().find(|t| t.name == n).map(|t| t.risk);
        assert_eq!(risk("list_profiles"), Some(ToolRisk::ReadOnly));
        assert_eq!(risk("connect_profile"), Some(ToolRisk::Write));
        assert_eq!(risk("run_command"), Some(ToolRisk::Dangerous));
        assert_eq!(risk("write_file"), Some(ToolRisk::Write));
        assert_eq!(risk("delete_path"), Some(ToolRisk::Dangerous));
        assert_eq!(risk("ssh_server_modify"), Some(ToolRisk::Dangerous));
    }

    #[tokio::test]
    async fn default_policy_allows_readonly_and_denies_write_with_hint() {
        let srv = server();
        let read = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_profiles","arguments":{}}}"#)
            .await
            .unwrap();
        assert_eq!(read["result"]["isError"], false);

        let write = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"close_session","arguments":{"sid":"1"}}}"#)
            .await
            .unwrap();
        assert_eq!(write["result"]["isError"], true);
        let msg = write["result"]["content"][0]["text"].as_str().unwrap();
        assert!(msg.contains("--mcp-allow write"), "应给出授权提示: {msg}");
    }

    #[tokio::test]
    async fn risk_grants_unlock_matching_tools_only() {
        let srv = server();
        srv.grant_risk(ToolRisk::Write);
        let write = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"close_session","arguments":{"sid":"1"}}}"#)
            .await
            .unwrap();
        assert_eq!(write["result"]["isError"], false, "{write}");

        // Write 授权不放行 Dangerous。
        let dangerous = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_command","arguments":{"command":"echo hi"}}}"#)
            .await
            .unwrap();
        assert_eq!(dangerous["result"]["isError"], true);
        assert!(dangerous["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("--mcp-allow dangerous"));

        srv.grant_risk(ToolRisk::Dangerous);
        let dangerous = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run_command","arguments":{"command":"echo hi"}}}"#)
            .await
            .unwrap();
        assert_eq!(dangerous["result"]["isError"], false);
    }

    #[tokio::test]
    async fn per_tool_grant_works() {
        let srv = server();
        srv.grant("write_file");
        let ok = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write_file","arguments":{"path":"/tmp/a","content":"x"}}}"#)
            .await
            .unwrap();
        assert_eq!(ok["result"]["isError"], false);
        let denied = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"delete_path","arguments":{"path":"/tmp/a"}}}"#)
            .await
            .unwrap();
        assert_eq!(denied["result"]["isError"], true);
    }

    #[tokio::test]
    async fn policy_summary_reflects_grants() {
        let srv = server();
        assert_eq!(srv.policy_summary(), crate::PolicySummary::default());
        srv.grant_risk(ToolRisk::Write);
        srv.grant("delete_path");
        let s = srv.policy_summary();
        assert_eq!(s.granted_risks, vec!["Write".to_string()]);
        assert_eq!(s.granted_tools, vec!["delete_path".to_string()]);
    }

    #[tokio::test]
    async fn read_terminal_forwards_sid_and_tail() {
        let backend = Arc::new(RecordingBackend::default());
        let srv = server_with(backend.clone());
        let resp = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_terminal","arguments":{"sid":"42","tail":5}}}"#)
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let calls = backend.calls.lock().unwrap();
        assert_eq!(calls[0].0, "read_terminal");
        assert_eq!(calls[0].1["sid"], "42");
        assert_eq!(calls[0].1["tail"], 5);
    }

    #[tokio::test]
    async fn audit_summary_never_leaks_file_content() {
        let srv = server();
        let resp = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"/tmp/secret"}}}"#)
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let entries = srv.audit_entries();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].result.contains("path=/tmp/secret"));
        assert!(!entries[0].result.contains("secret-content"));
        assert!(!entries[0].timestamp.is_empty());
    }

    #[tokio::test]
    async fn audit_file_is_jsonl_without_args() {
        let dir = std::env::temp_dir().join(format!("jsh-mcp-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("logs").join("mcp-audit.log");
        let srv = server();
        srv.set_audit_file(&path).unwrap();
        srv.handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_terminal","arguments":{"sid":"7","tail":3}}}"#)
            .await
            .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"tool\":\"read_terminal\""));
        assert!(raw.contains("\"session\":\"7\""));
        assert!(!raw.contains("tail"), "不得记录参数: {raw}");
        for line in raw.lines() {
            let v: Value = serde_json::from_str(line).expect("审计文件必须是 JSON Lines");
            assert!(v.get("ts").is_some());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stdio_has_no_token_gate() {
        // 诚实化：tools/call 不需要任何 token 参数，只读工具直接可用。
        let srv = server();
        let resp = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_sessions","arguments":{}}}"#)
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false);
    }

    #[tokio::test]
    async fn unknown_tool_is_actionable_error() {
        let srv = server();
        let resp = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#)
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("tools/list"));
    }

    #[tokio::test]
    async fn malformed_json_returns_parse_error() {
        let resp = server().handle_line("not json").await.unwrap();
        assert_eq!(resp["error"]["code"], -32700);
        assert_eq!(resp["id"], Value::Null);
    }

    #[tokio::test]
    async fn missing_method_returns_invalid_request() {
        let resp = server().handle_line("{}").await.unwrap();
        assert_eq!(resp["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn ping_still_works() {
        let resp = server()
            .handle_line("{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":1}")
            .await
            .unwrap();
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"], json!({}));
    }

    #[test]
    fn truncate_chars_is_safe() {
        assert_eq!(truncate_chars(&"中".repeat(10), 3), "中".repeat(3));
        assert_eq!(truncate_chars("abc", 10), "abc");
    }

    #[tokio::test]
    async fn initialize_negotiates_protocol_version() {
        let srv = server();
        let same = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#)
            .await
            .unwrap();
        assert_eq!(same["result"]["protocolVersion"], "2024-11-05");
        // 不支持的版本：降级为服务端最新支持版本，而不是原样回显。
        let unknown = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#)
            .await
            .unwrap();
        assert_eq!(
            unknown["result"]["protocolVersion"],
            SUPPORTED_PROTOCOL_VERSIONS[0]
        );
        // 缺少 protocolVersion：-32602。
        let missing = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{}}"#)
            .await
            .unwrap();
        assert_eq!(missing["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn invalid_params_return_minus_32602() {
        let srv = server();
        for request in [
            // tools/call 缺 name
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#,
            // run_command 缺必填 command
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_command","arguments":{}}}"#,
            // arguments 不是对象
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_file","arguments":"x"}}"#,
            // read_file 缺必填 path
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_file","arguments":{}}}"#,
        ] {
            let resp = srv.handle_line(request).await.unwrap();
            assert_eq!(resp["error"]["code"], -32602, "{request} → {resp}");
        }
    }

    #[tokio::test]
    async fn batch_requests_follow_jsonrpc() {
        let srv = server();
        let resp = srv
            .handle_line(
                r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"},5]"#,
            )
            .await
            .unwrap();
        let arr = resp.as_array().expect("批量响应应为数组");
        assert_eq!(arr.len(), 2, "通知不应产生响应: {resp}");
        assert_eq!(arr[0]["id"], 1);
        assert_eq!(arr[1]["error"]["code"], -32600);
        // 全通知批次：无响应。
        assert!(srv
            .handle_line(r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#)
            .await
            .is_none());
        // 空批次：按规范回单个 -32600 错误对象（不是空数组）。
        let empty = srv.handle_line("[]").await.unwrap();
        assert!(empty.is_object());
        assert_eq!(empty["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn policy_summary_includes_local_fs_scope() {
        let srv = server();
        assert!(!srv.local_fs_unrestricted());
        assert!(srv.policy_summary().granted_scopes.is_empty());
        srv.grant_local_fs();
        assert!(srv.local_fs_unrestricted());
        assert_eq!(
            srv.policy_summary().granted_scopes,
            vec!["local-fs".to_string()]
        );
    }

    /// 模拟长调用：通知已开始后一直等到取消令牌被置位。
    struct SlowBackend {
        started: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl Backend for SlowBackend {
        async fn call_tool(&self, _tool: &str, _args: &Value, ctx: &CallContext) -> Result<Value> {
            self.started.notify_one();
            ctx.cancel.cancelled().await;
            Err(DomainError::user("已取消"))
        }
    }

    #[tokio::test]
    async fn transport_runs_requests_concurrently_and_cancels() {
        let started = Arc::new(tokio::sync::Notify::new());
        let srv = Arc::new(JshMcpServer::new(Arc::new(SlowBackend {
            started: started.clone(),
        })));
        srv.grant_risk(ToolRisk::Dangerous);

        let (mut client_in, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_out) = tokio::io::duplex(64 * 1024);
        let runner = tokio::spawn({
            let srv = srv.clone();
            async move { srv.run_transport(server_in, server_out).await }
        });

        client_in
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{\"name\":\"run_command\",\"arguments\":{\"command\":\"sleep 60\"}}}\n",
            )
            .await
            .unwrap();
        // 等后端真正开始执行，确保 id=7 已登记在途。
        started.notified().await;
        // 长调用期间 ping 必须照常返回（旧实现串行 read→handle，这里读不到）。
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        // 取消 id=7。
        client_in
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":7}}\n",
            )
            .await
            .unwrap();

        let mut reader = BufReader::new(client_out);
        let mut ids = Vec::new();
        for _ in 0..2 {
            let mut line = String::new();
            let n = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                reader.read_line(&mut line),
            )
            .await
            .expect("读取响应超时")
            .unwrap();
            if n == 0 {
                break;
            }
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            ids.push(v["id"].clone());
        }
        assert!(
            ids.contains(&json!(8)),
            "长调用期间 ping 必须能返回: {ids:?}"
        );
        assert!(ids.contains(&json!(7)), "取消后应返回 id=7 的结果: {ids:?}");

        drop(client_in);
        runner.await.unwrap().unwrap();
    }

    #[derive(Default)]
    struct RootsRecorder {
        roots: Mutex<Vec<PathBuf>>,
        caller_cwd: Mutex<Option<PathBuf>>,
    }

    #[async_trait::async_trait]
    impl Backend for RootsRecorder {
        async fn call_tool(&self, _tool: &str, _args: &Value, ctx: &CallContext) -> Result<Value> {
            *self.roots.lock().unwrap() = ctx.local_roots.clone();
            *self.caller_cwd.lock().unwrap() = ctx.caller_cwd.clone();
            Ok(json!({"ok": true}))
        }
    }

    fn path_to_file_uri(path: &std::path::Path) -> String {
        let text = path.to_string_lossy();
        #[cfg(windows)]
        {
            format!("file:///{}", text.replace('\\', "/"))
        }
        #[cfg(not(windows))]
        {
            format!("file://{text}")
        }
    }

    #[test]
    fn parses_file_roots_uris() {
        #[cfg(windows)]
        {
            assert_eq!(
                file_uri_to_path("file:///D:/work/My%20Project"),
                Some(PathBuf::from("D:/work/My Project"))
            );
            assert_eq!(
                file_uri_to_path("file://fileserver/share/a%20b"),
                Some(PathBuf::from(r"\\fileserver\share\a b"))
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                file_uri_to_path("file:///work/My%20Project"),
                Some(PathBuf::from("/work/My Project"))
            );
            assert_eq!(
                file_uri_to_path("file://fileserver/share/a%20b"),
                Some(PathBuf::from("//fileserver/share/a b"))
            );
        }
        assert_eq!(file_uri_to_path("https://example.com/x"), None);
        assert_eq!(file_uri_to_path("file:///bad%2"), None);
    }

    #[tokio::test]
    async fn stdio_requests_and_uses_client_roots() {
        let backend = Arc::new(RootsRecorder::default());
        let srv = Arc::new(JshMcpServer::new(backend.clone()));
        let (mut client_in, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_out) = tokio::io::duplex(64 * 1024);
        let runner = tokio::spawn({
            let srv = srv.clone();
            async move { srv.run_transport(server_in, server_out).await }
        });
        let mut reader = BufReader::new(client_out);
        async fn read_json(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
            let mut line = String::new();
            let n = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                reader.read_line(&mut line),
            )
            .await
            .expect("读取服务端消息超时")
            .unwrap();
            assert!(n > 0);
            serde_json::from_str(line.trim()).unwrap()
        }

        client_in
            .write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{"roots":{"listChanged":true}},"clientInfo":{"name":"test","version":"1"}}}"#,
            )
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        let init = read_json(&mut reader).await;
        assert_eq!(init["id"], 1);

        client_in
            .write_all(
                br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"x.txt"}}}"#,
            )
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        let roots_req = read_json(&mut reader).await;
        assert_eq!(roots_req["method"], "roots/list");
        let request_id = roots_req["id"].clone();
        let cwd = std::env::current_dir().unwrap();
        let reply = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {
                "roots": [{"uri": path_to_file_uri(&cwd), "name": "workspace"}]
            }
        });
        client_in
            .write_all(reply.to_string().as_bytes())
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        let tool_resp = read_json(&mut reader).await;
        assert_eq!(tool_resp["id"], 2);
        assert_eq!(tool_resp["result"]["isError"], false);
        let recorded = backend.roots.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].canonicalize().ok(),
            cwd.canonicalize().ok()
        );

        drop(client_in);
        runner.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn caller_cwd_is_captured_without_client_roots() {
        let backend = Arc::new(RootsRecorder::default());
        let srv = JshMcpServer::new(backend.clone());
        let _ = srv
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}"#,
            )
            .await
            .unwrap();
        let resp = srv
            .handle_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_profiles","arguments":{}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false);
        assert!(backend.roots.lock().unwrap().is_empty());
        assert!(backend.caller_cwd.lock().unwrap().is_some());
    }

    #[test]
    fn client_roots_allow_advertised_workspaces_and_reject_unsafe_dirs() {
        let base = std::env::temp_dir().join(format!("jsh-mcp-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cwd = base.join("workspace");
        let inside = cwd.join("sub");
        let outside = base.join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // 客户端明确声明的 workspace 根（即使在服务端 cwd 外）都允许。
        assert!(client_root_allowed(&cwd));
        assert!(client_root_allowed(&inside));
        assert!(client_root_allowed(&outside));
        // 文件系统根 / 盘符根始终拒绝。
        #[cfg(windows)]
        {
            assert!(!client_root_allowed(Path::new(r"C:\")));
            assert!(!client_root_allowed(Path::new(r"\\localhost\C$\Windows")));
        }
        #[cfg(not(windows))]
        {
            assert!(!client_root_allowed(Path::new("/")));
        }
        // 用户主目录及其祖先始终拒绝。
        if let Some(home) = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
        {
            if home.is_dir() {
                assert!(!client_root_allowed(&home));
                if let Some(parent) = home.parent() {
                    assert!(!client_root_allowed(parent));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parses_localhost_file_roots_uris() {
        #[cfg(windows)]
        {
            assert_eq!(
                file_uri_to_path("file://localhost/D:/work/My%20Project"),
                Some(PathBuf::from("D:/work/My Project"))
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                file_uri_to_path("file://localhost/work/My%20Project"),
                Some(PathBuf::from("/work/My Project"))
            );
        }
    }

    #[tokio::test]
    async fn bounded_line_reader_discards_oversize_line_and_keeps_framing() {
        let data = b"12345\nabcdef\nok\n";
        let mut reader = BufReader::new(&data[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            BoundedLine::Line(b"12345\n".to_vec())
        );
        // 第二行含换行共 7 字节；上限 4 时消费整行并返回 TooLong，后续行仍可读。
        assert_eq!(
            read_bounded_line(&mut reader, 4).await.unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut reader, 4).await.unwrap(),
            BoundedLine::Line(b"ok\n".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 4).await.unwrap(),
            BoundedLine::Eof
        );
        // 超长无换行直到 EOF 同样返回 TooLong，不无界累积内存。
        let long = vec![b'a'; 64];
        let mut reader = BufReader::new(&long[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 16).await.unwrap(),
            BoundedLine::TooLong
        );
    }

    #[tokio::test]
    async fn stdio_transport_reports_oversize_line_and_continues_serving() {
        let srv = Arc::new(JshMcpServer::new(Arc::new(RecordingBackend::default())));
        let (mut client_in, server_in) = tokio::io::duplex(256 * 1024);
        let (server_out, client_out) = tokio::io::duplex(64 * 1024);
        let runner = tokio::spawn({
            let srv = srv.clone();
            async move { srv.run_transport(server_in, server_out).await }
        });
        let mut big = vec![b'x'; MAX_INPUT_LINE_BYTES + 16];
        big.push(b'\n');
        client_in.write_all(&big).await.unwrap();
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();

        let mut reader = BufReader::new(client_out);
        async fn read_one(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
            let mut line = String::new();
            let n = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                reader.read_line(&mut line),
            )
            .await
            .expect("读取响应超时")
            .unwrap();
            assert!(n > 0);
            serde_json::from_str::<Value>(line.trim()).unwrap()
        }
        let first = read_one(&mut reader).await;
        assert_eq!(first["error"]["code"], -32600, "{first}");
        let second = read_one(&mut reader).await;
        assert_eq!(second["id"], 1, "{second}");
        assert_eq!(second["result"], json!({}), "{second}");

        drop(client_in);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), runner)
            .await
            .expect("服务端应正常结束")
            .unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    struct ConcurrencyBackend {
        current: AtomicU64,
        max_seen: AtomicU64,
    }

    #[async_trait::async_trait]
    impl Backend for ConcurrencyBackend {
        async fn call_tool(&self, _tool: &str, _args: &Value, _ctx: &CallContext) -> Result<Value> {
            let now = self.current.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_seen.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            self.current.fetch_sub(1, Ordering::SeqCst);
            Ok(json!({"ok": true}))
        }
    }

    #[tokio::test]
    async fn concurrent_tool_calls_are_bounded_by_semaphore() {
        let backend = Arc::new(ConcurrencyBackend {
            current: AtomicU64::new(0),
            max_seen: AtomicU64::new(0),
        });
        let srv = Arc::new(JshMcpServer::new(backend.clone()));
        srv.grant_risk(ToolRisk::Dangerous);
        let (mut client_in, server_in) = tokio::io::duplex(256 * 1024);
        let (server_out, client_out) = tokio::io::duplex(256 * 1024);
        let runner = tokio::spawn({
            let srv = srv.clone();
            async move { srv.run_transport(server_in, server_out).await }
        });
        let total = MAX_CONCURRENT_TOOL_CALLS + 8;
        let mut payload = String::new();
        for i in 0..total {
            payload.push_str(&format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{i},\"method\":\"tools/call\",\"params\":{{\"name\":\"run_command\",\"arguments\":{{\"command\":\"echo hi\"}}}}}}\n"
            ));
        }
        client_in.write_all(payload.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client_out);
        let mut responses = 0usize;
        for _ in 0..total {
            let mut line = String::new();
            let n = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                reader.read_line(&mut line),
            )
            .await
            .expect("并发调用响应超时")
            .unwrap();
            assert!(n > 0);
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(v["result"]["isError"], false);
            responses += 1;
        }
        assert_eq!(responses, total);
        assert!(
            backend.max_seen.load(Ordering::SeqCst) <= MAX_CONCURRENT_TOOL_CALLS as u64,
            "并发数超过上限: {}",
            backend.max_seen.load(Ordering::SeqCst)
        );
        drop(client_in);
        runner.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn dangerous_grant_is_propagated_into_call_context() {
        let srv = server();
        let ctx = CallContext {
            dangerous: srv
                .policy
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .risk_granted(ToolRisk::Dangerous),
            ..Default::default()
        };
        assert!(!ctx.dangerous);
        srv.grant_risk(ToolRisk::Dangerous);
        let ctx = CallContext {
            dangerous: srv
                .policy
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .risk_granted(ToolRisk::Dangerous),
            ..Default::default()
        };
        assert!(ctx.dangerous);
    }

    #[tokio::test]
    async fn null_arguments_are_accepted_as_empty_object() {
        let backend = Arc::new(RecordingBackend::default());
        let srv = server_with(backend.clone());
        let resp = srv
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_profiles","arguments":null}}"#,
            )
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false, "{resp}");
        let calls = backend.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, json!({}));
    }

    struct CancelFirstBackend {
        calls: AtomicU64,
        first_started: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl Backend for CancelFirstBackend {
        async fn call_tool(&self, _tool: &str, _args: &Value, ctx: &CallContext) -> Result<Value> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                self.first_started.notify_one();
                ctx.cancel.cancelled().await;
                Err(DomainError::user("已取消"))
            } else {
                Ok(json!({"ok": true}))
            }
        }
    }

    #[tokio::test]
    async fn stale_cancellation_does_not_kill_reused_request_id() {
        let backend = Arc::new(CancelFirstBackend {
            calls: AtomicU64::new(0),
            first_started: Arc::new(tokio::sync::Notify::new()),
        });
        let srv = Arc::new(JshMcpServer::new(backend.clone()));
        srv.grant_risk(ToolRisk::Dangerous);

        // 1) 旧请求 id=5 在途时被取消并完成。
        let call = tokio::spawn({
            let srv = srv.clone();
            async move {
                srv.handle_line(
                    r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"run_command","arguments":{"command":"sleep"}}}"#,
                )
                .await
                .unwrap()
            }
        });
        backend.first_started.notified().await;
        srv.handle_line(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":5}}"#,
        )
        .await;
        let first = call.await.unwrap();
        assert_eq!(first["result"]["isError"], true, "{first}");

        // 2) 陈旧/重复的取消通知到达（此时 id=5 已不在途），不得污染后续请求。
        srv.handle_line(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":5}}"#,
        )
        .await;
        // 3) 未知 id 的取消通知也不得被暂存后误伤下一请求。
        srv.handle_line(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99}}"#,
        )
        .await;

        // 4) 复用 id=5 的新请求必须正常执行。
        let second = srv
            .handle_line(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"run_command","arguments":{"command":"echo ok"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(second["id"], 5, "{second}");
        assert_eq!(second["result"]["isError"], false, "{second}");
    }

    #[tokio::test]
    async fn cancellation_racing_before_registration_still_cancels_pending_request() {
        let backend = Arc::new(CancelFirstBackend {
            calls: AtomicU64::new(0),
            first_started: Arc::new(tokio::sync::Notify::new()),
        });
        let srv = Arc::new(JshMcpServer::new(backend));
        srv.grant_risk(ToolRisk::Dangerous);
        let (mut client_in, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_out) = tokio::io::duplex(64 * 1024);
        let runner = tokio::spawn({
            let srv = srv.clone();
            async move { srv.run_transport(server_in, server_out).await }
        });
        // 请求与取消在同一批字节中到达，验证 pending 槽位竞态安全。
        client_in
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{\"name\":\"run_command\",\"arguments\":{\"command\":\"sleep\"}}}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":7}}\n",
            )
            .await
            .unwrap();
        let mut reader = BufReader::new(client_out);
        let mut line = String::new();
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            reader.read_line(&mut line),
        )
        .await
        .expect("读取响应超时")
        .unwrap();
        assert!(n > 0);
        let v: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(v["id"], 7, "{v}");
        assert_eq!(v["result"]["isError"], true, "{v}");
        assert!(v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("取消"));
        drop(client_in);
        runner.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn stdio_accepts_client_workspace_root_outside_caller_cwd() {
        let backend = Arc::new(RootsRecorder::default());
        let srv = Arc::new(JshMcpServer::new(backend.clone()));
        let workspace =
            std::env::temp_dir().join(format!("jsh-mcp-external-workspace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut client_in, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_out) = tokio::io::duplex(64 * 1024);
        let runner = tokio::spawn({
            let srv = srv.clone();
            async move { srv.run_transport(server_in, server_out).await }
        });
        async fn read_json(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
            let mut line = String::new();
            let n = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                reader.read_line(&mut line),
            )
            .await
            .expect("读取服务端消息超时")
            .unwrap();
            assert!(n > 0);
            serde_json::from_str(line.trim()).unwrap()
        }
        let mut reader = BufReader::new(client_out);
        client_in
            .write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{"roots":{}}}}"#,
            )
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        assert_eq!(read_json(&mut reader).await["id"], 1);
        client_in
            .write_all(
                br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"x"}}}"#,
            )
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        let roots_req = read_json(&mut reader).await;
        assert_eq!(roots_req["method"], "roots/list");
        let reply = json!({
            "jsonrpc": "2.0",
            "id": roots_req["id"],
            "result": { "roots": [{ "uri": path_to_file_uri(&workspace), "name": "workspace" }] }
        });
        client_in
            .write_all(reply.to_string().as_bytes())
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        let tool_resp = read_json(&mut reader).await;
        assert_eq!(tool_resp["id"], 2);
        assert_eq!(tool_resp["result"]["isError"], false, "{tool_resp}");
        let recorded = backend.roots.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        assert_eq!(
            recorded[0].canonicalize().ok(),
            workspace.canonicalize().ok()
        );
        drop(client_in);
        runner.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[tokio::test]
    async fn roots_list_error_is_not_cached_and_retried_later() {
        let backend = Arc::new(RootsRecorder::default());
        let srv = Arc::new(JshMcpServer::new(backend.clone()));
        let workspace =
            std::env::temp_dir().join(format!("jsh-mcp-retry-workspace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut client_in, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_out) = tokio::io::duplex(64 * 1024);
        let runner = tokio::spawn({
            let srv = srv.clone();
            async move { srv.run_transport(server_in, server_out).await }
        });
        async fn read_json(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
            let mut line = String::new();
            let n = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                reader.read_line(&mut line),
            )
            .await
            .expect("读取服务端消息超时")
            .unwrap();
            assert!(n > 0);
            serde_json::from_str(line.trim()).unwrap()
        }
        let mut reader = BufReader::new(client_out);
        client_in
            .write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{"roots":{}}}}"#,
            )
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        assert_eq!(read_json(&mut reader).await["id"], 1);

        // 第一次 roots/list 返回错误 -> 不缓存空结果，工具调用仍以空 roots 完成。
        client_in
            .write_all(
                br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"x"}}}"#,
            )
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        let roots_req1 = read_json(&mut reader).await;
        assert_eq!(roots_req1["method"], "roots/list");
        let error_reply = json!({
            "jsonrpc": "2.0",
            "id": roots_req1["id"],
            "error": { "code": -32601, "message": "roots unsupported" }
        });
        client_in
            .write_all(error_reply.to_string().as_bytes())
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        let first_tool = read_json(&mut reader).await;
        assert_eq!(first_tool["id"], 2, "{first_tool}");
        assert!(backend.roots.lock().unwrap().is_empty());

        // 第二次调用应重新发起 roots/list（而非命中永久空缓存），成功后采用客户端根。
        client_in
            .write_all(
                br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"x"}}}"#,
            )
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        let roots_req2 = read_json(&mut reader).await;
        assert_eq!(roots_req2["method"], "roots/list", "{roots_req2}");
        let ok_reply = json!({
            "jsonrpc": "2.0",
            "id": roots_req2["id"],
            "result": { "roots": [{ "uri": path_to_file_uri(&workspace), "name": "workspace" }] }
        });
        client_in
            .write_all(ok_reply.to_string().as_bytes())
            .await
            .unwrap();
        client_in.write_all(b"\n").await.unwrap();
        let second_tool = read_json(&mut reader).await;
        assert_eq!(second_tool["id"], 3, "{second_tool}");
        let recorded = backend.roots.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        assert_eq!(
            recorded[0].canonicalize().ok(),
            workspace.canonicalize().ok()
        );
        drop(client_in);
        runner.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&workspace);
    }
}
