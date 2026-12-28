//! AI 自动工具调用的 MCP 适配层。
//!
//! 把 `jsh-mcp` 的已连接服务器工具目录、`ToolPolicy` 授权决策、资源 scope
//! 与用户在 UI 中的确认等待接到 [`jsh_ai::AgentToolHost`]，让通用的 Agent
//! 循环无需了解 MCP 细节。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use jsh_ai::{AgentToolHost, Authorization, ResolvedTool, ToolNameMap, ToolSpec};
use jsh_core::DomainError;
use jsh_mcp::AuthDecision;

use crate::runtime::{AiRunControl, McpRegistry, McpToolEntry};

/// 动态会话主机查询回调：替代启动前静态快照，确保多轮 Agent 中途打开的新会话也能正确校验 scope。
pub type SessionHostLookup = Arc<dyn Fn(u64) -> Option<String> + Send + Sync>;

/// MCP 工具宿主：每次 AI 请求创建一个，固定该请求的会话/主机上下文。
#[allow(dead_code)]
pub struct McpAgentHost {
    mcp: Arc<McpRegistry>,
    /// 当前会话目标主机（用于服务器 scope 判定；无会话为空串）。
    host: String,
    run: Arc<AiRunControl>,
    /// 本轮工具目录（已按 scope/策略过滤并排序）。
    entries: Vec<McpToolEntry>,
    /// 会话 id → 目标主机动态查询器（用于显式 sid 的 scope 判定）。
    session_hosts: SessionHostLookup,
    /// 公开名 ↔ 来源映射；`tools()` 首次调用时填充。
    names: Mutex<ToolNameMap>,
}

impl McpAgentHost {
    pub fn new(
        mcp: Arc<McpRegistry>,
        host: String,
        run: Arc<AiRunControl>,
        entries: Vec<McpToolEntry>,
        session_hosts: SessionHostLookup,
    ) -> Self {
        Self {
            mcp,
            host,
            run,
            entries,
            session_hosts,
            names: Mutex::new(ToolNameMap::new()),
        }
    }

    fn entry(&self, server: &str, tool: &str) -> Option<&McpToolEntry> {
        self.entries
            .iter()
            .find(|e| e.server == server && e.name == tool)
    }
}

#[async_trait]
impl AgentToolHost for McpAgentHost {
    async fn tools(&self) -> Vec<ToolSpec> {
        // 只把 ToolPolicy 允许且服务器 scope 放行的工具交给模型；
        // 被拒绝的工具不进入上下文。按 (server, tool) 排序注册，公开名跨进程稳定。
        let visible: Vec<&McpToolEntry> = self
            .entries
            .iter()
            .filter(|e| {
                self.mcp
                    .scope_permits(&e.server, &self.host, &e.name, e.risk)
                    && self.mcp.decision(&e.server, &e.name) != AuthDecision::Denied
            })
            .collect();
        let map = jsh_ai::agent::stable_tool_names(
            visible.iter().map(|e| (e.server.as_str(), e.name.as_str())),
        );
        let specs = visible
            .iter()
            .filter_map(|e| {
                let name = map.public_name(&e.server, &e.name)?.to_string();
                Some(ToolSpec {
                    name,
                    // 描述来自外部服务器：统一脱敏，避免凭证类字样进入模型上下文。
                    description: jsh_ai::redact(&e.description),
                    input_schema: if e.input_schema.is_object() {
                        e.input_schema.clone()
                    } else {
                        serde_json::json!({ "type": "object" })
                    },
                })
            })
            .collect();
        *self.names.lock().unwrap() = map;
        specs
    }

    async fn resolve(&self, public_name: &str) -> Option<ResolvedTool> {
        let names = self.names.lock().unwrap();
        let (server, tool) = names.resolve(public_name)?;
        let entry = self.entry(server, tool)?;
        Some(ResolvedTool {
            public_name: public_name.to_string(),
            server: entry.server.clone(),
            tool: entry.name.clone(),
            risk: entry.risk.as_str().to_string(),
        })
    }

    async fn authorization(&self, tool: &ResolvedTool) -> Authorization {
        // 资源 scope 在 tools() 已过滤；这里再判一次，防止工具清单过期。
        let risk = jsh_mcp::infer_tool_risk(&tool.tool);
        if !self
            .mcp
            .scope_permits(&tool.server, &self.host, &tool.tool, risk)
        {
            return Authorization::Denied(format!(
                "服务器 {} 的访问范围（scope）不允许工具 {}（主机 {host:?}）",
                tool.server,
                tool.tool,
                host = self.host
            ));
        }
        match self.mcp.decision(&tool.server, &tool.tool) {
            AuthDecision::Allowed => Authorization::Allowed,
            // 写/危险工具一律要求 UI 显式确认（即使全局“写操作需确认”被关掉）。
            AuthDecision::RequiresConfirmation => Authorization::NeedsConfirmation,
            AuthDecision::Denied => {
                Authorization::Denied(format!("ToolPolicy 拒绝调用 {}/{}", tool.server, tool.tool))
            }
        }
    }

    async fn confirm(&self, call_id: &str, _tool: &ResolvedTool, _args_summary: &str) -> bool {
        let Some(mut rx) = self.run.register(call_id) else {
            return false;
        };
        // 等待用户答复；取消或长时间无响应（10 分钟）按拒绝处理，避免运行永久挂起。
        tokio::select! {
            _ = self.run.cancel.cancelled() => false,
            _ = tokio::time::sleep(std::time::Duration::from_secs(600)) => false,
            result = &mut rx => result.unwrap_or(false),
        }
    }

    async fn execute(&self, tool: &ResolvedTool, args: &str) -> jsh_core::Result<String> {
        let value: serde_json::Value = serde_json::from_str(args).map_err(|e| {
            DomainError::user(format!(
                "工具参数不是合法 JSON，未执行 {}/{}: {e}",
                tool.server, tool.tool
            ))
        })?;
        if !value.is_object() {
            return Err(DomainError::user("工具参数必须是 JSON 对象"));
        }
        // 显式 sid 可能指向另一台主机：按该会话的 host 再判一次 scope，
        // 不能只用发起提问的会话（allowed_hosts 白名单会被绕过）。
        if let Some(host) =
            explicit_target_host(&self.session_hosts, &value).map_err(DomainError::user)?
        {
            let risk = jsh_mcp::infer_tool_risk(&tool.tool);
            if !self
                .mcp
                .scope_permits(&tool.server, &host, &tool.tool, risk)
            {
                return Err(DomainError::user(format!(
                    "服务器 {} 的访问范围（scope）不允许该会话上的工具 {}（主机 {host:?}）",
                    tool.server, tool.tool
                )));
            }
        }
        let outcome = self
            .mcp
            .call_tool_authorized(&tool.server, &tool.tool, value, true)
            .await?;
        Ok(outcome.output)
    }
}

/// 工具参数里显式会话对应的主机：没有显式会话返回 `Ok(None)`；
/// 会话未知返回 `Ok(Some(""))`（配置 allowed_hosts 时即拒绝，fail-closed）。
///
/// 参数存在但类型/格式不对时返回错误，绝不静默跳过主机检查：
/// 模型常把 sid 写成数字，跳过检查会让工具在另一台主机上执行。
fn explicit_target_host(
    session_hosts: &SessionHostLookup,
    args: &serde_json::Value,
) -> Result<Option<String>, String> {
    let Some(value) = ["sid", "sessionId", "session"]
        .iter()
        .find_map(|k| args.get(*k))
    else {
        return Ok(None);
    };
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(raw) if raw.trim().is_empty() => Ok(None),
        serde_json::Value::String(raw) => {
            let sid = raw
                .parse::<u64>()
                .map_err(|_| format!("无效的会话 id: {raw}"))?;
            Ok(Some(session_hosts(sid).unwrap_or_default()))
        }
        other => Err(format!("会话 id 必须是字符串，收到: {other}")),
    }
}

// ─── 组合宿主：内置工具 + 外部 MCP 工具 ─────────────────────────────────

/// 把多个工具宿主合成一个：工具清单按宿主顺序合并（同名先到先得），
/// 授权 / 确认 / 执行都委托给声明该工具的宿主。
///
/// 内置工具名不带前缀，MCP 工具名形如 `server__tool`，正常不会重名；
/// 万一重名，先注册的宿主（内置）优先，外部工具不会被静默顶替。
pub struct CompositeAgentHost {
    hosts: Vec<Arc<dyn AgentToolHost>>,
    /// 公开工具名 → 宿主下标（`tools()` 时重建）。
    owner: Mutex<HashMap<String, usize>>,
}

impl CompositeAgentHost {
    pub fn new(hosts: Vec<Arc<dyn AgentToolHost>>) -> Self {
        Self {
            hosts,
            owner: Mutex::new(HashMap::new()),
        }
    }

    fn owner_of(&self, public_name: &str) -> Option<usize> {
        self.owner.lock().unwrap().get(public_name).copied()
    }

    fn host_of(&self, public_name: &str) -> Option<&Arc<dyn AgentToolHost>> {
        self.owner_of(public_name).and_then(|i| self.hosts.get(i))
    }
}

#[async_trait]
impl AgentToolHost for CompositeAgentHost {
    async fn tools(&self) -> Vec<ToolSpec> {
        let mut out: Vec<ToolSpec> = Vec::new();
        let mut owner: HashMap<String, usize> = HashMap::new();
        for (i, host) in self.hosts.iter().enumerate() {
            for spec in host.tools().await {
                if out.iter().any(|s| s.name == spec.name) {
                    continue;
                }
                owner.insert(spec.name.clone(), i);
                out.push(spec);
            }
        }
        *self.owner.lock().unwrap() = owner;
        out
    }

    async fn resolve(&self, public_name: &str) -> Option<ResolvedTool> {
        self.host_of(public_name)?.resolve(public_name).await
    }

    async fn authorization(&self, tool: &ResolvedTool) -> Authorization {
        match self.host_of(&tool.public_name) {
            Some(host) => host.authorization(tool).await,
            None => Authorization::Denied(format!("工具 {} 不在本轮工具清单中", tool.public_name)),
        }
    }

    async fn confirm(&self, call_id: &str, tool: &ResolvedTool, args_summary: &str) -> bool {
        match self.host_of(&tool.public_name) {
            Some(host) => host.confirm(call_id, tool, args_summary).await,
            None => false,
        }
    }

    async fn execute(&self, tool: &ResolvedTool, args: &str) -> jsh_core::Result<String> {
        match self.host_of(&tool.public_name) {
            Some(host) => host.execute(tool, args).await,
            None => Err(DomainError::user(format!(
                "工具 {} 不在本轮工具清单中",
                tool.public_name
            ))),
        }
    }
}

// ─── 内置 JokerShell 工具宿主（不依赖外部 MCP 客户端）────────────────────────

/// JokerShell 内置 AI 工具宿主：直接把终端读取、连接/会话查询、文件读写、
/// 命令执行等能力提供给内置 AI 助手，受 `AiAccessPolicy` 与 UI 确认卡片管控。
pub struct BuiltinAgentHost {
    runtime: Arc<crate::runtime::AppRuntime>,
    default_sid: Option<jsh_core::SessionId>,
    host: String,
    policy: jsh_ai::AiAccessPolicy,
    run: Arc<AiRunControl>,
    session_hosts: SessionHostLookup,
}

impl BuiltinAgentHost {
    pub fn new(
        runtime: Arc<crate::runtime::AppRuntime>,
        default_sid: Option<jsh_core::SessionId>,
        host: String,
        policy: jsh_ai::AiAccessPolicy,
        run: Arc<AiRunControl>,
        session_hosts: SessionHostLookup,
    ) -> Self {
        Self {
            runtime,
            default_sid,
            host,
            policy,
            run,
            session_hosts,
        }
    }

    fn tool_action(name: &str) -> Option<jsh_ai::AiAction> {
        match name {
            "list_sessions" => Some(jsh_ai::AiAction::ListSessions),
            "read_terminal" => Some(jsh_ai::AiAction::ReadTerminal),
            "run_command" | "send_input" => Some(jsh_ai::AiAction::WriteTerminal),
            "list_directory" => Some(jsh_ai::AiAction::FileList),
            "read_file" => Some(jsh_ai::AiAction::FileRead),
            _ => None,
        }
    }

    fn tool_risk(name: &str) -> &'static str {
        match name {
            "run_command" | "send_input" => "Dangerous",
            "write_file" => "Write",
            _ => "ReadOnly",
        }
    }

    fn resolve_target_sid(
        &self,
        args: &serde_json::Value,
    ) -> Result<Option<jsh_core::SessionId>, DomainError> {
        if let Some(raw) = args
            .get("sid")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let sid = raw
                .parse::<u64>()
                .map(jsh_core::SessionId)
                .map_err(|_| DomainError::user(format!("无效的会话 id: {raw}")))?;
            return Ok(Some(sid));
        }
        Ok(self.default_sid)
    }

    fn check_local_safe(&self, path: &std::path::Path) -> Result<(), DomainError> {
        let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let data_dir = self
            .runtime
            .data_dir()
            .canonicalize()
            .unwrap_or_else(|_| self.runtime.data_dir().to_path_buf());
        if abs.starts_with(&data_dir) {
            return Err(DomainError::user(
                "安全限制：AI 不可访问 JokerShell 自身数据/日志目录",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl AgentToolHost for BuiltinAgentHost {
    async fn tools(&self) -> Vec<ToolSpec> {
        use serde_json::json;
        let all = vec![
            (
                "list_profiles",
                "列出 JokerShell 已保存的连接配置（名称、协议、主机、端口、分组，不含密码）。",
                json!({ "type": "object", "properties": {} }),
            ),
            (
                "list_sessions",
                "列出当前打开的会话（sid、名称、协议、状态、是否当前活动会话）。",
                json!({ "type": "object", "properties": {} }),
            ),
            (
                "read_terminal",
                "读取当前或指定会话终端末尾的文本输出（用于分析报错、日志、命令结果）。",
                json!({
                    "type": "object",
                    "properties": {
                        "sid": { "type": "string", "description": "可选：会话 id，省略则读当前会话" },
                        "tail": { "type": "integer", "description": "返回末尾行数（默认 150，最大 1000）" }
                    }
                }),
            ),
            (
                "list_directory",
                "列出远程 SFTP 会话（或无远程会话时的本机）指定目录的文件清单。",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "目录路径（如 /var/log 或 .）" },
                        "sid": { "type": "string", "description": "可选：SSH 会话 id" }
                    },
                    "required": ["path"]
                }),
            ),
            (
                "read_file",
                "读取远程 SFTP 会话（或本机）指定文本文件内容（最多返回 64KB，自动脱敏）。",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "文件路径" },
                        "sid": { "type": "string", "description": "可选：SSH 会话 id" }
                    },
                    "required": ["path"]
                }),
            ),
            (
                "run_command",
                "在当前或指定终端会话中执行一条单行命令并返回输出（危险操作：需用户审批确认）。",
                json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "要执行的单行命令" },
                        "sid": { "type": "string", "description": "可选：会话 id" }
                    },
                    "required": ["command"]
                }),
            ),
            (
                "send_input",
                "向当前或指定终端发送原始输入文本（危险操作：需用户审批确认）。",
                json!({
                    "type": "object",
                    "properties": {
                        "data": { "type": "string", "description": "原始输入（回车用 \\r）" },
                        "sid": { "type": "string", "description": "可选：会话 id" }
                    },
                    "required": ["data"]
                }),
            ),
        ];

        all.into_iter()
            .filter(|(name, _, _)| {
                // MSRV 1.80：不用 is_none_or（1.82 才稳定）。
                Self::tool_action(name).map_or(true, |act| self.policy.allows_action(&act))
            })
            .map(|(name, desc, schema)| ToolSpec {
                name: name.to_string(),
                description: desc.to_string(),
                input_schema: schema,
            })
            .collect()
    }

    async fn resolve(&self, public_name: &str) -> Option<ResolvedTool> {
        let name = public_name
            .strip_prefix("jokershell__")
            .unwrap_or(public_name);
        match name {
            "list_profiles" | "list_sessions" | "read_terminal" | "list_directory"
            | "read_file" | "run_command" | "send_input" => Some(ResolvedTool {
                public_name: public_name.to_string(),
                server: "JokerShell".into(),
                tool: name.to_string(),
                risk: Self::tool_risk(name).into(),
            }),
            _ => None,
        }
    }

    async fn authorization(&self, tool: &ResolvedTool) -> Authorization {
        if !self.policy.allows_host(&self.host) {
            return Authorization::Denied(format!("主机 {:?} 不在 AI 允许列表中", self.host));
        }
        if let Some(act) = Self::tool_action(&tool.tool) {
            if !self.policy.allows_action(&act) {
                return Authorization::Denied(format!("AI 策略未允许动作 {act:?}"));
            }
        }
        if matches!(tool.risk.as_str(), "Write" | "Dangerous") {
            // 危险操作（命令执行、写终端等）在自动工具调用路径始终确认；
            // 普通写操作才遵循“写操作需确认”开关。
            if tool.risk == "Dangerous" || self.policy.require_confirm_for_write {
                Authorization::NeedsConfirmation
            } else {
                Authorization::Allowed
            }
        } else {
            Authorization::Allowed
        }
    }

    async fn confirm(&self, call_id: &str, _tool: &ResolvedTool, _args_summary: &str) -> bool {
        let Some(mut rx) = self.run.register(call_id) else {
            return false;
        };
        tokio::select! {
            _ = self.run.cancel.cancelled() => false,
            _ = tokio::time::sleep(std::time::Duration::from_secs(600)) => false,
            result = &mut rx => result.unwrap_or(false),
        }
    }

    async fn execute(&self, tool: &ResolvedTool, args: &str) -> jsh_core::Result<String> {
        let value: serde_json::Value = if args.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(args).map_err(|e| {
                DomainError::user(format!("工具参数不是合法 JSON（{}）: {e}", tool.tool))
            })?
        };
        if let Some(host) =
            explicit_target_host(&self.session_hosts, &value).map_err(DomainError::user)?
        {
            if !self.policy.allows_host(&host) {
                return Err(DomainError::user(format!(
                    "目标会话主机 {host:?} 不在 AI 允许列表中"
                )));
            }
        }

        match tool.tool.as_str() {
            "list_profiles" => {
                let Some(store) = self.runtime.store_ref() else {
                    return Ok("[]".into());
                };
                let items: Vec<serde_json::Value> = store
                    .profiles()
                    .iter()
                    .map(|p| {
                        serde_json::json!({
                            "id": p.id.get().to_string(),
                            "name": p.name,
                            "protocol": format!("{:?}", p.protocol),
                            "host": p.host,
                            "port": p.port,
                            "group": jsh_core::group_of(p),
                        })
                    })
                    .collect();
                Ok(serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into()))
            }
            "list_sessions" => {
                let active = self.runtime.active_session_id().await;
                let items: Vec<serde_json::Value> = self
                    .runtime
                    .sessions_snapshot()
                    .iter()
                    .map(|s| {
                        let profile = self
                            .runtime
                            .store_ref()
                            .and_then(|st| st.profile(s.profile_id));
                        serde_json::json!({
                            "sid": s.id.get().to_string(),
                            "name": profile.as_ref().map(|p| p.name.as_str()).unwrap_or(""),
                            "host": profile.as_ref().map(|p| p.host.as_str()).unwrap_or(""),
                            "protocol": profile.as_ref().map(|p| format!("{:?}", p.protocol)).unwrap_or_default(),
                            "state": format!("{:?}", s.state),
                            "active": active == Some(s.id),
                        })
                    })
                    .collect();
                Ok(serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into()))
            }
            "read_terminal" => {
                let sid = self.resolve_target_sid(&value)?;
                let tail = value
                    .get("tail")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(150)
                    .clamp(1, 1000) as usize;
                let text = self.runtime.terminal_text(sid).await;
                let lines: Vec<&str> = text.lines().collect();
                let start = lines.len().saturating_sub(tail);
                let slice = lines[start..].join("\n");
                Ok(jsh_ai::redact(&slice))
            }
            "list_directory" => {
                use jsh_core::FileSystem;
                let path = value
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DomainError::user("缺少 path 参数"))?;
                let sid = self.resolve_target_sid(&value)?;
                let remote_sftp = match sid {
                    Some(s) => self.runtime.ensure_sftp(s).await,
                    None => None,
                };
                if let Some(sftp) = remote_sftp {
                    let entries = sftp.readdir(path).await?;
                    let items: Vec<serde_json::Value> = entries
                        .into_iter()
                        .take(200)
                        .map(|e| {
                            serde_json::json!({
                                "name": e.name,
                                "isDir": e.is_dir,
                                "size": e.size,
                            })
                        })
                        .collect();
                    return Ok(serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into()));
                }
                let p = std::path::Path::new(path);
                self.check_local_safe(p)?;
                let rd = std::fs::read_dir(p)
                    .map_err(|e| DomainError::user(format!("列目录失败: {e}")))?;
                let mut items = Vec::new();
                for entry in rd.flatten().take(200) {
                    let meta = entry.metadata().ok();
                    items.push(serde_json::json!({
                        "name": entry.file_name().to_string_lossy(),
                        "isDir": meta.as_ref().is_some_and(|m| m.is_dir()),
                        "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
                    }));
                }
                Ok(serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into()))
            }
            "read_file" => {
                use jsh_core::FileSystem;
                let path = value
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DomainError::user("缺少 path 参数"))?;
                let sid = self.resolve_target_sid(&value)?;
                let limit = 64 * 1024;
                let remote_sftp = match sid {
                    Some(s) => self.runtime.ensure_sftp(s).await,
                    None => None,
                };
                let bytes = if let Some(sftp) = remote_sftp {
                    sftp.read(path, 0, limit + 1).await?
                } else {
                    let p = std::path::Path::new(path);
                    self.check_local_safe(p)?;
                    std::fs::read(p).map_err(|e| DomainError::user(format!("读取文件失败: {e}")))?
                };
                let truncated = bytes.len() > limit;
                let content = String::from_utf8_lossy(&bytes[..bytes.len().min(limit)]).to_string();
                let redacted = jsh_ai::redact(&content);
                if truncated {
                    Ok(format!("{redacted}\n…（文件超过 64KB，已截断）"))
                } else {
                    Ok(redacted)
                }
            }
            "send_input" => {
                let sid = self
                    .resolve_target_sid(&value)?
                    .ok_or_else(|| DomainError::user("当前没有活动会话"))?;
                let data = value
                    .get("data")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| DomainError::user("缺少 data 参数"))?;
                self.runtime.write_pty_direct(sid, data.as_bytes()).await;
                Ok(format!(
                    "已向会话 {} 发送 {} 字节输入",
                    sid.get(),
                    data.len()
                ))
            }
            "run_command" => {
                let sid = self
                    .resolve_target_sid(&value)?
                    .ok_or_else(|| DomainError::user("当前没有活动会话"))?;
                let command = value
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| DomainError::user("缺少 command 参数"))?;
                if command.contains('\r') || command.contains('\n') {
                    return Err(DomainError::user("run_command 仅支持单行命令"));
                }
                let mut rx = self.runtime.bus_ref().subscribe();
                let payload = format!("{command}\r");
                self.runtime.write_pty_direct(sid, payload.as_bytes()).await;
                // 收集随后 3 秒内的增量输出（并在安静 800ms 后提前返回，体验流畅）。
                let mut raw = Vec::<u8>::new();
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(12);
                let mut idle = tokio::time::Duration::from_secs(3);
                loop {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() || raw.len() >= 32 * 1024 {
                        break;
                    }
                    match tokio::time::timeout(left.min(idle), rx.recv()).await {
                        Ok(Ok(jsh_protocol::Event::TerminalOutput { session_id, chunk }))
                            if session_id == sid =>
                        {
                            raw.extend_from_slice(&chunk);
                            idle = tokio::time::Duration::from_millis(800);
                        }
                        Ok(Ok(_)) => {}
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                        Ok(Err(_)) | Err(_) => break,
                    }
                }
                let text = String::from_utf8_lossy(&raw);
                Ok(jsh_ai::redact(&text))
            }
            other => Err(DomainError::user(format!("未知内置工具: {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use jsh_mcp::ToolRisk;

    /// 组合宿主的委托测试桩：每个宿主只提供一个同名工具。
    struct FakeHost {
        name: &'static str,
    }

    #[async_trait]
    impl AgentToolHost for FakeHost {
        async fn tools(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: self.name.into(),
                description: String::new(),
                input_schema: serde_json::json!({ "type": "object" }),
            }]
        }
        async fn resolve(&self, public_name: &str) -> Option<ResolvedTool> {
            (public_name == self.name).then(|| ResolvedTool {
                public_name: public_name.into(),
                server: "fake".into(),
                tool: self.name.into(),
                risk: "ReadOnly".into(),
            })
        }
        async fn authorization(&self, _tool: &ResolvedTool) -> Authorization {
            Authorization::Allowed
        }
        async fn confirm(&self, _call_id: &str, _tool: &ResolvedTool, _args: &str) -> bool {
            true
        }
        async fn execute(&self, tool: &ResolvedTool, _args: &str) -> jsh_core::Result<String> {
            Ok(format!("{}:{}", self.name, tool.tool))
        }
    }

    #[tokio::test]
    async fn composite_merges_tools_and_delegates_to_the_owner() {
        let a: Arc<dyn AgentToolHost> = Arc::new(FakeHost { name: "a" });
        let b: Arc<dyn AgentToolHost> = Arc::new(FakeHost { name: "b" });
        let c = CompositeAgentHost::new(vec![a, b]);
        let tools = c.tools().await;
        assert_eq!(tools.len(), 2);

        let resolved = c.resolve("b").await.expect("b 应能解析");
        assert_eq!(c.authorization(&resolved).await, Authorization::Allowed);
        assert!(c.confirm("id", &resolved, "{}").await);
        assert_eq!(c.execute(&resolved, "{}").await.unwrap(), "b:b");
        assert!(c.resolve("missing").await.is_none());

        // 未登记的调用不得执行。
        let unknown = ResolvedTool {
            public_name: "missing".into(),
            server: "fake".into(),
            tool: "missing".into(),
            risk: "ReadOnly".into(),
        };
        assert!(c.execute(&unknown, "{}").await.is_err());
        assert!(!c.confirm("id", &unknown, "{}").await);
        assert!(matches!(
            c.authorization(&unknown).await,
            Authorization::Denied(_)
        ));
    }

    fn entry(server: &str, name: &str, description: &str, risk: ToolRisk) -> McpToolEntry {
        McpToolEntry {
            server: server.into(),
            name: name.into(),
            description: description.into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
            }),
            risk,
        }
    }

    fn host(entries: Vec<McpToolEntry>) -> McpAgentHost {
        McpAgentHost::new(
            Arc::new(McpRegistry::default()),
            "srv.example".into(),
            Arc::new(AiRunControl::new(None)),
            entries,
            Arc::new(|_| None),
        )
    }

    #[tokio::test]
    async fn tools_are_namespaced_and_resolve_back() {
        let h = host(vec![
            entry("server-a", "read_file", "读文件", ToolRisk::ReadOnly),
            entry("server-b", "read_file", "读文件", ToolRisk::ReadOnly),
        ]);
        let specs = h.tools().await;
        assert_eq!(specs.len(), 2);
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"server-a__read_file"));
        assert!(names.contains(&"server-b__read_file"));
        assert_eq!(specs[0].input_schema["type"], "object");

        let resolved = h.resolve("server-b__read_file").await.expect("应能反解");
        assert_eq!(resolved.server, "server-b");
        assert_eq!(resolved.tool, "read_file");
        assert!(h.resolve("nope").await.is_none());
    }

    #[tokio::test]
    async fn descriptions_are_redacted() {
        let h = host(vec![entry(
            "s",
            "t",
            "connect with password=hunter2",
            ToolRisk::ReadOnly,
        )]);
        let specs = h.tools().await;
        assert!(!specs[0].description.contains("hunter2"));
    }

    #[tokio::test]
    async fn write_tool_needs_confirmation_readonly_is_allowed() {
        let h = host(vec![
            entry("s", "read_file", "", ToolRisk::ReadOnly),
            entry("s", "write_file", "", ToolRisk::Write),
            entry("s", "delete_path", "", ToolRisk::Dangerous),
        ]);
        let _ = h.tools().await;
        let read = h.resolve("s__read_file").await.unwrap();
        let write = h.resolve("s__write_file").await.unwrap();
        let delete = h.resolve("s__delete_path").await.unwrap();
        assert_eq!(h.authorization(&read).await, Authorization::Allowed);
        assert_eq!(
            h.authorization(&write).await,
            Authorization::NeedsConfirmation
        );
        assert_eq!(
            h.authorization(&delete).await,
            Authorization::NeedsConfirmation
        );
    }

    #[tokio::test]
    async fn execute_rejects_invalid_json() {
        let h = host(vec![entry("s", "read_file", "", ToolRisk::ReadOnly)]);
        let _ = h.tools().await;
        let tool = h.resolve("s__read_file").await.unwrap();
        assert!(h.execute(&tool, "not-json").await.is_err());
        assert!(h.execute(&tool, "[1,2]").await.is_err());
    }

    /// 显式 sid 要按该会话自己的主机判定；未知会话返回空主机（fail-closed）。
    #[test]
    fn explicit_sid_maps_to_its_own_host() {
        let mut map = std::collections::HashMap::new();
        map.insert(7u64, "prod-1".to_string());
        let hosts: SessionHostLookup = Arc::new(move |sid| map.get(&sid).cloned());
        assert_eq!(
            explicit_target_host(&hosts, &serde_json::json!({ "sid": "7" })).unwrap(),
            Some("prod-1".to_string())
        );
        assert_eq!(
            explicit_target_host(&hosts, &serde_json::json!({ "sessionId": "8" })).unwrap(),
            Some(String::new())
        );
        assert_eq!(
            explicit_target_host(&hosts, &serde_json::json!({ "command": "ls" })).unwrap(),
            None
        );
        // 存在但格式不对的 sid 必须报错，不能跳过主机检查。
        assert!(explicit_target_host(&hosts, &serde_json::json!({ "sid": "abc" })).is_err());
        assert!(explicit_target_host(&hosts, &serde_json::json!({ "sid": 42 })).is_err());
    }
}
