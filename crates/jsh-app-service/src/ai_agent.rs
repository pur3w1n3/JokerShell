//! AI 自动工具调用的 MCP 适配层。
//!
//! 把 `jsh-mcp` 的已连接服务器工具目录、`ToolPolicy` 授权决策、资源 scope
//! 与用户在 UI 中的确认等待接到 [`jsh_ai::AgentToolHost`]，让通用的 Agent
//! 循环无需了解 MCP 细节。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use jsh_ai::{
    AgentToolHost, AiAccessPolicy, AiAction, Authorization, ResolvedTool, ToolNameMap, ToolSpec,
};
use jsh_core::DomainError;
use jsh_mcp::{AuthDecision, ToolRisk};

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
    /// AI 访问策略（主机 / 动作白名单），对 MCP 工具同样生效。
    policy: AiAccessPolicy,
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
        policy: AiAccessPolicy,
    ) -> Self {
        Self {
            mcp,
            host,
            run,
            entries,
            session_hosts,
            policy,
            names: Mutex::new(ToolNameMap::new()),
        }
    }

    fn entry(&self, server: &str, tool: &str) -> Option<&McpToolEntry> {
        self.entries
            .iter()
            .find(|e| e.server == server && e.name == tool)
    }
}

fn sanitize_json_strings(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => {
            serde_json::Value::String(jsh_ai::sanitize_for_display(s))
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(sanitize_json_strings).collect())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(jsh_ai::sanitize_for_display(k), sanitize_json_strings(v));
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

/// `sid: "local"` 哨兵在显式目标主机检查中使用的标记：它不是远程会话，
/// 不绑定主机，不能按 allowed_hosts/scope 当作真实主机名来判定。
const LOCAL_TARGET_HOST: &str = "local";

fn is_local_sid_sentinel(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case("local")
}

/// MCP 工具动作白名单匹配（空列表 = 不限制，保持既有语义）：
/// - `"*"`：允许任意 MCP 工具；
/// - 裸工具名 `tool`：兼容旧配置；
/// - `server:tool` / `server__tool`：按服务器限定，避免跨服务器同名工具越权。
fn allows_call_tool(policy: &AiAccessPolicy, server: &str, tool: &str, public_name: Option<&str>) -> bool {
    if policy.allowed_actions.is_empty() {
        return true;
    }
    let colon = format!("{server}:{tool}");
    let dunder = format!("{server}__{tool}");
    policy.allowed_actions.iter().any(|action| match action {
        AiAction::CallTool(pattern) => {
            let p = pattern.trim();
            p == "*"
                || p == tool
                || p == colon
                || p == dunder
                || public_name.is_some_and(|name| p == name)
        }
        _ => false,
    })
}

/// 空参数 / `null` / 空白统一按空对象处理，其余必须是 JSON 对象。
fn normalize_tool_args(args: &str) -> jsh_core::Result<serde_json::Value> {
    if args.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    let value: serde_json::Value = serde_json::from_str(args)
        .map_err(|e| DomainError::user(format!("工具参数不是合法 JSON: {e}")))?;
    match value {
        serde_json::Value::Null => Ok(serde_json::json!({})),
        serde_json::Value::Object(map) => Ok(serde_json::Value::Object(map)),
        _ => Err(DomainError::user("工具参数必须是 JSON 对象")),
    }
}

#[async_trait]
impl AgentToolHost for McpAgentHost {
    async fn tools(&self) -> Vec<ToolSpec> {
        if !self.policy.allows_host(&self.host) {
            *self.names.lock().unwrap() = ToolNameMap::new();
            return Vec::new();
        }
        // 只把 ToolPolicy / AI 访问策略允许且服务器 scope 放行的工具交给模型；
        // 被拒绝的工具不进入上下文。按 (server, tool) 排序注册，公开名跨进程稳定。
        let visible: Vec<&McpToolEntry> = self
            .entries
            .iter()
            .filter(|e| {
                allows_call_tool(&self.policy, &e.server, &e.name, None)
                    && self
                        .mcp
                        .scope_permits(&e.server, &self.host, &e.name, e.risk)
                    && self.mcp.decision_for_risk(&e.server, &e.name, e.risk)
                        != AuthDecision::Denied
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
                    // 描述来自外部服务器：统一脱敏并清洗控制/双向字符。
                    description: jsh_ai::sanitize_for_display(&jsh_ai::redact(&e.description)),
                    input_schema: if e.input_schema.is_object() {
                        sanitize_json_strings(&e.input_schema)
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

    async fn authorization(&self, tool: &ResolvedTool, args: &str) -> Authorization {
        let Some(entry) = self.entry(&tool.server, &tool.tool) else {
            return Authorization::Denied(format!(
                "未知工具 {}/{}（不在工具目录中）",
                tool.server, tool.tool
            ));
        };
        let risk = entry.risk;
        if !self.policy.allows_host(&self.host) {
            return Authorization::Denied(format!(
                "主机 {:?} 不在 AI 允许列表中",
                self.host
            ));
        }
        if !allows_call_tool(&self.policy, &tool.server, &tool.tool, Some(&tool.public_name)) {
            return Authorization::Denied(format!(
                "AI 策略未允许动作 CallTool({})（或 {}/{} 未在动作白名单中）",
                tool.tool, tool.server, tool.tool
            ));
        }
        // 参数带显式 sid 时：提前按目标会话主机检查访问策略与 scope（fail-closed）。
        if !args.trim().is_empty() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(args) {
                if value.is_object() {
                    match explicit_target_host(&self.session_hosts, &value) {
                        Ok(Some(host)) if host != LOCAL_TARGET_HOST => {
                            if !self.policy.allows_host(&host) {
                                return Authorization::Denied(format!(
                                    "目标会话主机 {host:?} 不在 AI 允许列表中"
                                ));
                            }
                            if !self
                                .mcp
                                .scope_permits(&tool.server, &host, &tool.tool, risk)
                            {
                                return Authorization::Denied(format!(
                                    "服务器 {} 的访问范围（scope）不允许该会话上的工具 {}（主机 {host:?}）",
                                    tool.server, tool.tool
                                ));
                            }
                        }
                        Ok(_) => {}
                        Err(e) => return Authorization::Denied(e),
                    }
                }
            }
        }
        // 资源 scope 在 tools() 已过滤；这里再判一次，防止工具清单过期。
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
        let decision = self
            .mcp
            .decision_for_risk(&tool.server, &tool.tool, risk);
        match decision {
            AuthDecision::Denied => {
                Authorization::Denied(format!("ToolPolicy 拒绝调用 {}/{}", tool.server, tool.tool))
            }
            // 写/危险工具一律要求 UI 显式确认（即使全局授权/写确认关闭）。
            _ if risk != ToolRisk::ReadOnly => Authorization::NeedsConfirmation,
            AuthDecision::Allowed => Authorization::Allowed,
            AuthDecision::RequiresConfirmation => Authorization::NeedsConfirmation,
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
        let value = normalize_tool_args(args).map_err(|e| {
            DomainError::user(format!(
                "未执行 {}/{}: {e}",
                tool.server, tool.tool
            ))
        })?;
        let Some(entry) = self.entry(&tool.server, &tool.tool) else {
            return Err(DomainError::user(format!(
                "未知工具 {}/{}（不在工具目录中）",
                tool.server, tool.tool
            )));
        };
        let risk = entry.risk;
        // 执行前重新检查策略与 scope，防止工具清单/授权状态过期。
        if !self.policy.allows_host(&self.host) {
            return Err(DomainError::user(format!(
                "主机 {:?} 不在 AI 允许列表中",
                self.host
            )));
        }
        if !allows_call_tool(&self.policy, &tool.server, &tool.tool, Some(&tool.public_name)) {
            return Err(DomainError::user(format!(
                "AI 策略未允许动作 CallTool({})（或 {}/{} 未在动作白名单中）",
                tool.tool, tool.server, tool.tool
            )));
        }
        if !self
            .mcp
            .scope_permits(&tool.server, &self.host, &tool.tool, risk)
        {
            return Err(DomainError::user(format!(
                "服务器 {} 的访问范围（scope）不允许工具 {}（主机 {host:?}）",
                tool.server,
                tool.tool,
                host = self.host
            )));
        }
        if self
            .mcp
            .decision_for_risk(&tool.server, &tool.tool, risk)
            == AuthDecision::Denied
        {
            return Err(DomainError::user(format!(
                "ToolPolicy 拒绝调用 {}/{}",
                tool.server, tool.tool
            )));
        }
        // 显式 sid 可能指向另一台主机：按该会话的 host 再判一次政策与 scope，
        // 不能只用发起提问的会话（allowed_hosts 白名单会被绕过）。
        if let Some(host) =
            explicit_target_host(&self.session_hosts, &value).map_err(DomainError::user)?
        {
            if host != LOCAL_TARGET_HOST {
                if !self.policy.allows_host(&host) {
                    return Err(DomainError::user(format!(
                        "目标会话主机 {host:?} 不在 AI 允许列表中"
                    )));
                }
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
        serde_json::Value::String(raw) if is_local_sid_sentinel(raw) => {
            Ok(Some(LOCAL_TARGET_HOST.to_string()))
        }
        serde_json::Value::String(raw) => {
            let sid = raw
                .trim()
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

    async fn authorization(&self, tool: &ResolvedTool, args: &str) -> Authorization {
        match self.host_of(&tool.public_name) {
            Some(host) => host.authorization(tool, args).await,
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
            "list_profiles" => Some(jsh_ai::AiAction::ListProfiles),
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

    /// 参数是否显式指定 `sid: "local"` 本机文件哨兵（也支持 `LOCAL`）。
    fn is_explicit_local(args: &serde_json::Value) -> bool {
        args.get("sid")
            .and_then(serde_json::Value::as_str)
            .is_some_and(is_local_sid_sentinel)
    }

    fn resolve_target_sid(
        &self,
        args: &serde_json::Value,
    ) -> Result<Option<jsh_core::SessionId>, DomainError> {
        if Self::is_explicit_local(args) {
            return Ok(None);
        }
        if let Some(raw) = args
            .get("sid")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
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

    /// 目标会话是否为本机 Local profile；`sid: "local"` 或无会话目标（default_sid 也为空）按本机处理。
    #[allow(dead_code)]
    fn target_is_local(&self, args: &serde_json::Value) -> Result<bool, DomainError> {
        if Self::is_explicit_local(args) {
            return Ok(true);
        }
        let sid = self.resolve_target_sid(args)?;
        let Some(sid) = sid else {
            return Ok(true);
        };
        if self.runtime.is_container_session(sid) {
            return Ok(false);
        }
        let Some(profile) = self.runtime.session_profile(sid) else {
            return Ok(false);
        };
        Ok(profile.protocol == jsh_core::Protocol::Local)
    }

    /// 解析本地文件访问目标：只有显式 Local 会话（`sid: local` 或无会话）才允许走本机文件系统；
    /// 未知会话、容器会话、无 SFTP 的非本地会话一律报错，绝不静默回退到本机。
    async fn resolve_file_target(
        &self,
        args: &serde_json::Value,
    ) -> Result<FileAccessTarget, DomainError> {
        if Self::is_explicit_local(args) {
            return Ok(FileAccessTarget::Local);
        }
        let Some(sid) = self.resolve_target_sid(args)? else {
            return Ok(FileAccessTarget::Local);
        };
        if self.runtime.is_container_session(sid) {
            return Err(DomainError::user(format!(
                "会话 {} 是容器会话，暂不支持该文件操作（不会回退到本机文件系统）",
                sid.get()
            )));
        }
        if !self
            .runtime
            .sessions_snapshot()
            .iter()
            .any(|s| s.id == sid)
        {
            return Err(DomainError::user(format!(
                "会话 {} 不存在（不会回退到本机文件系统）",
                sid.get()
            )));
        }
        let profile = self.runtime.session_profile(sid);
        if let Some(profile) = &profile {
            if profile.protocol == jsh_core::Protocol::Local {
                return Ok(FileAccessTarget::Local);
            }
        }
        if let Some(sftp) = self.runtime.ensure_sftp(sid).await {
            return Ok(FileAccessTarget::Sftp(sftp));
        }
        let proto = profile
            .map(|p| format!("{:?}", p.protocol))
            .unwrap_or_else(|| "未知".into());
        Err(DomainError::user(format!(
            "会话 {}（{proto}）不支持 SFTP 文件访问，已拒绝回退到本机文件系统",
            sid.get()
        )))
    }

    fn local_roots(&self) -> Result<Vec<std::path::PathBuf>, DomainError> {
        let env_value = std::env::var_os("JSH_AI_LOCAL_ROOT").filter(|v| !v.is_empty());
        let home_dirs: Vec<std::path::PathBuf> = ["HOME", "USERPROFILE"]
            .iter()
            .filter_map(|key| std::env::var_os(key))
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .collect();
        let cwd = std::env::current_dir().ok();
        compute_local_roots(env_value.as_deref(), &home_dirs, cwd.as_deref())
    }

    fn check_local_safe(&self, path: &std::path::Path) -> Result<(), DomainError> {
        let abs = canonical_or_parent(path);
        let mut protected: Vec<std::path::PathBuf> = vec![
            self.runtime.data_dir().to_path_buf(),
            self.runtime.audit.dir().to_path_buf(),
        ];
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                protected.push(dir.join("data"));
                protected.push(dir.join("logs"));
            }
        }
        for p in protected {
            let p_abs = canonical_or_parent(&p);
            if abs.starts_with(&p_abs) {
                return Err(DomainError::user(
                    "安全限制：AI 不可访问 JokerShell 自身数据/日志目录",
                ));
            }
        }
        Ok(())
    }

    fn resolve_local_path(&self, path: &str) -> Result<std::path::PathBuf, DomainError> {
        let roots = self.local_roots()?;
        let canon = resolve_local_path_in_roots(&roots, path)?;
        self.check_local_safe(&canon)?;
        Ok(canon)
    }
}

/// Local 文件访问目标：显式 Local 会话或无会话时走受限本机根目录；
/// 非本地会话只能走 SFTP。
enum FileAccessTarget {
    Local,
    Sftp(Arc<jsh_sftp::SftpFileSystem>),
}

/// canonicalize 不存在路径时退回到「规范化父目录 + 文件名」，兼容 Windows
/// `\\?\` 前缀比较（保护目录可能尚未创建）。
fn canonical_or_parent(p: &std::path::Path) -> std::path::PathBuf {
    if let Ok(c) = p.canonicalize() {
        return c;
    }
    if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
        if let Ok(cp) = parent.canonicalize() {
            return cp.join(name);
        }
    }
    p.to_path_buf()
}

/// 计算 AI 本机文件允许根目录（多个，已 canonicalize / 去重）。
///
/// - `JSH_AI_LOCAL_ROOT` 显式指定时按平台路径列表分隔符（`std::env::split_paths`）
///   拆分，全部使用显式列表（不隐式追加 home/cwd）；
/// - 未设置时默认包含用户主目录（HOME / USERPROFILE）与当前工作目录（去重）。
/// - 第一个根目录是相对路径的解析基准。
fn compute_local_roots(
    env_value: Option<&std::ffi::OsStr>,
    home_dirs: &[std::path::PathBuf],
    cwd: Option<&std::path::Path>,
) -> Result<Vec<std::path::PathBuf>, DomainError> {
    const HINT: &str = "可用环境变量 JSH_AI_LOCAL_ROOT 指定允许访问的本机根目录（多个目录用系统路径分隔符分隔，例如 Windows 用 ;、Unix 用 :）";
    let mut out: Vec<std::path::PathBuf> = Vec::new();
    if let Some(raw) = env_value.filter(|v| !v.is_empty()) {
        let entries: Vec<std::path::PathBuf> = std::env::split_paths(raw)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        if entries.is_empty() {
            return Err(DomainError::user(format!(
                "JSH_AI_LOCAL_ROOT 未包含有效目录；{HINT}"
            )));
        }
        for entry in entries {
            let abs = if entry.is_absolute() {
                entry.clone()
            } else if let Some(cwd) = cwd {
                cwd.join(&entry)
            } else {
                entry.clone()
            };
            let canon = abs.canonicalize().map_err(|e| {
                DomainError::user(format!(
                    "JSH_AI_LOCAL_ROOT 指定的目录 {} 不可用: {e}；{HINT}",
                    entry.display()
                ))
            })?;
            if !canon.is_dir() {
                return Err(DomainError::user(format!(
                    "JSH_AI_LOCAL_ROOT 指定的路径 {} 不是目录；{HINT}",
                    entry.display()
                )));
            }
            let dup = out.iter().any(|existing| {
                existing == &canon
                    || (cfg!(windows)
                        && existing
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&canon.to_string_lossy()))
            });
            if !dup {
                out.push(canon);
            }
        }
        return Ok(out);
    }
    // 默认根目录：home 优先，其次当前目录；不存在的候选跳过。
    let mut candidates: Vec<std::path::PathBuf> = home_dirs.to_vec();
    if let Some(cwd) = cwd {
        candidates.push(cwd.to_path_buf());
    }
    for candidate in candidates {
        if candidate.as_os_str().is_empty() {
            continue;
        }
        if let Ok(canon) = candidate.canonicalize() {
            if !canon.is_dir() {
                continue;
            }
            let dup = out.iter().any(|existing| {
                existing == &canon
                    || (cfg!(windows)
                        && existing
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&canon.to_string_lossy()))
            });
            if !dup {
                out.push(canon);
            }
        }
    }
    if out.is_empty() {
        return Err(DomainError::user(format!(
            "无法确定 AI 本机文件根目录（HOME/USERPROFILE 与当前目录均不可用）；{HINT}"
        )));
    }
    Ok(out)
}

/// 将请求路径解析到允许根目录集合内并 canonicalize（解析符号链接），越界返回错误。
/// 相对路径以第一个根目录为基准；绝对路径必须落在任一配置根目录内。
fn resolve_local_path_in_roots(
    roots: &[std::path::PathBuf],
    path: &str,
) -> Result<std::path::PathBuf, DomainError> {
    if roots.is_empty() {
        return Err(DomainError::user(
            "AI 本机文件根目录未配置；可用环境变量 JSH_AI_LOCAL_ROOT 指定",
        ));
    }
    let normalized_roots: Vec<std::path::PathBuf> = roots
        .iter()
        .map(|r| r.canonicalize().unwrap_or_else(|_| r.clone()))
        .collect();
    let primary = &normalized_roots[0];
    let raw = std::path::Path::new(path);
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        primary.join(raw)
    };
    let canon = candidate
        .canonicalize()
        .map_err(|e| DomainError::user(format!("本地路径不存在或无法访问: {e}")))?;
    if normalized_roots.iter().any(|root| canon.starts_with(root)) {
        return Ok(canon);
    }
    let listed = normalized_roots
        .iter()
        .map(|r| r.display().to_string())
        .collect::<Vec<_>>()
        .join("；");
    Err(DomainError::user(format!(
        "安全限制：AI 本机文件访问仅允许以下根目录内的路径：{listed}。可用环境变量 JSH_AI_LOCAL_ROOT 指定多个根目录（平台路径列表分隔符分隔）"
    )))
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

    async fn authorization(&self, tool: &ResolvedTool, args: &str) -> Authorization {
        if !self.policy.allows_host(&self.host) {
            return Authorization::Denied(format!("主机 {:?} 不在 AI 允许列表中", self.host));
        }
        let Some(act) = Self::tool_action(&tool.tool) else {
            return Authorization::Denied(format!("未知或未授权动作 {:?}", tool.tool));
        };
        if !self.policy.allows_action(&act) {
            return Authorization::Denied(format!("AI 策略未允许动作 {act:?}"));
        }
        // 显式 sid 指向的主机也必须通过 AI 主机白名单（`sid: local` 哨兵不绑定远程主机）。
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(args.trim()) {
            if value.is_object() {
                match explicit_target_host(&self.session_hosts, &value) {
                    Ok(Some(host))
                        if host != LOCAL_TARGET_HOST && !self.policy.allows_host(&host) =>
                    {
                        return Authorization::Denied(format!(
                            "目标会话主机 {host:?} 不在 AI 允许列表中"
                        ));
                    }
                    Err(e) => return Authorization::Denied(e),
                    _ => {}
                }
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
        let value = normalize_tool_args(args).map_err(|e| {
            DomainError::user(format!("工具参数不合法（{}）: {e}", tool.tool))
        })?;
        if !self.policy.allows_host(&self.host) {
            return Err(DomainError::user(format!(
                "主机 {:?} 不在 AI 允许列表中",
                self.host
            )));
        }
        let Some(action) = Self::tool_action(&tool.tool) else {
            return Err(DomainError::user(format!(
                "未知或未授权动作 {:?}",
                tool.tool
            )));
        };
        if !self.policy.allows_action(&action) {
            return Err(DomainError::user(format!(
                "AI 策略未允许动作 {action:?}"
            )));
        }
        if let Some(host) =
            explicit_target_host(&self.session_hosts, &value).map_err(DomainError::user)?
        {
            if host != LOCAL_TARGET_HOST && !self.policy.allows_host(&host) {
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
                    .filter(|p| self.policy.allows_host(&p.endpoint()))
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
                    .filter_map(|s| {
                        let profile = self
                            .runtime
                            .store_ref()
                            .and_then(|st| st.profile(s.profile_id));
                        let profile_host = profile
                            .as_ref()
                            .map(|p| p.endpoint())
                            .unwrap_or_default();
                        if !self.policy.allows_host(&profile_host) {
                            return None;
                        }
                        Some(serde_json::json!({
                            "sid": s.id.get().to_string(),
                            "name": profile.as_ref().map(|p| p.name.as_str()).unwrap_or(""),
                            "host": profile.as_ref().map(|p| p.host.as_str()).unwrap_or(""),
                            "protocol": profile.as_ref().map(|p| format!("{:?}", p.protocol)).unwrap_or_default(),
                            "state": format!("{:?}", s.state),
                            "active": active == Some(s.id),
                        }))
                    })
                    .collect();
                Ok(serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into()))
            }
            "read_terminal" => {
                if Self::is_explicit_local(&value) {
                    return Err(DomainError::user(
                        "sid: local 仅用于本机文件工具；读取终端需要具体会话 id",
                    ));
                }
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
                match self.resolve_file_target(&value).await? {
                    FileAccessTarget::Sftp(sftp) => {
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
                        Ok(serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into()))
                    }
                    FileAccessTarget::Local => {
                        let p = self.resolve_local_path(path)?;
                        let rd = std::fs::read_dir(&p)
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
                }
            }
            "read_file" => {
                use jsh_core::FileSystem;
                use std::io::Read;
                let path = value
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DomainError::user("缺少 path 参数"))?;
                let limit = 64 * 1024;
                let bytes = match self.resolve_file_target(&value).await? {
                    FileAccessTarget::Sftp(sftp) => sftp.read(path, 0, limit + 1).await?,
                    FileAccessTarget::Local => {
                        let p = self.resolve_local_path(path)?;
                        let file = std::fs::File::open(&p)
                            .map_err(|e| DomainError::user(format!("读取文件失败: {e}")))?;
                        let mut buf = Vec::with_capacity(limit + 1);
                        file.take((limit as u64) + 1)
                            .read_to_end(&mut buf)
                            .map_err(|e| DomainError::user(format!("读取文件失败: {e}")))?;
                        buf
                    }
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
                if Self::is_explicit_local(&value) {
                    return Err(DomainError::user(
                        "sid: local 仅用于本机文件工具；发送输入需要具体会话 id",
                    ));
                }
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
                if Self::is_explicit_local(&value) {
                    return Err(DomainError::user(
                        "sid: local 仅用于本机文件工具；执行命令需要具体会话 id",
                    ));
                }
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
        async fn authorization(&self, _tool: &ResolvedTool, _args: &str) -> Authorization {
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
        assert_eq!(
            c.authorization(&resolved, "{}").await,
            Authorization::Allowed
        );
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
            c.authorization(&unknown, "{}").await,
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
        host_with_policy(entries, AiAccessPolicy::default())
    }

    fn host_with_policy(entries: Vec<McpToolEntry>, policy: AiAccessPolicy) -> McpAgentHost {
        McpAgentHost::new(
            Arc::new(McpRegistry::default()),
            "srv.example".into(),
            Arc::new(AiRunControl::new(None)),
            entries,
            Arc::new(|_| None),
            policy,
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
        assert_eq!(h.authorization(&read, "{}").await, Authorization::Allowed);
        assert_eq!(
            h.authorization(&write, "{}").await,
            Authorization::NeedsConfirmation
        );
        assert_eq!(
            h.authorization(&delete, "{}").await,
            Authorization::NeedsConfirmation
        );
    }

    #[tokio::test]
    async fn mcp_tools_and_authorization_enforce_ai_policy() {
        let entries = vec![
            entry("s", "read_file", "", ToolRisk::ReadOnly),
            entry("s", "write_file", "", ToolRisk::Write),
            entry("s", "delete_path", "", ToolRisk::Dangerous),
        ];
        let policy = AiAccessPolicy {
            allowed_hosts: vec!["srv.example".into()],
            allowed_actions: vec![
                jsh_ai::AiAction::CallTool("read_file".into()),
                jsh_ai::AiAction::CallTool("write_file".into()),
            ],
            require_confirm_for_write: true,
        };
        let h = host_with_policy(entries.clone(), policy.clone());
        let specs = h.tools().await;
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"s__read_file"));
        assert!(names.contains(&"s__write_file"));
        assert!(
            !names.contains(&"s__delete_path"),
            "未被 CallTool(name) 允许的工具必须从清单中过滤"
        );
        // 即使绕过清单，授权也必须拒绝。
        assert!(matches!(
            h.authorization(
                &ResolvedTool {
                    public_name: "s__delete_path".into(),
                    server: "s".into(),
                    tool: "delete_path".into(),
                    risk: "Dangerous".into(),
                },
                "{}"
            )
            .await,
            Authorization::Denied(_)
        ));

        // 主机白名单拒绝时清单为空且授权/执行失败。
        let denied = host_with_policy(
            entries,
            AiAccessPolicy {
                allowed_hosts: vec!["other-host".into()],
                ..Default::default()
            },
        );
        assert!(denied.tools().await.is_empty());
        let tool = denied.resolve("s__read_file").await;
        // 工具清单未构建，resolve 为 None；直接构造 ResolvedTool 验证授权拒绝。
        assert!(tool.is_none());
        assert!(matches!(
            denied
                .authorization(
                    &ResolvedTool {
                        public_name: "s__read_file".into(),
                        server: "s".into(),
                        tool: "read_file".into(),
                        risk: "ReadOnly".into(),
                    },
                    "{}"
                )
                .await,
            Authorization::Denied(_)
        ));
    }

    #[tokio::test]
    async fn mcp_authorization_uses_entry_risk_not_name_inference() {
        // 工具名看似只读，但目录条目标注为 Write：必须要求确认。
        let entries = vec![entry("s", "download_file", "", ToolRisk::Write)];
        let h = host(entries);
        let _ = h.tools().await;
        let tool = h.resolve("s__download_file").await.unwrap();
        assert_eq!(tool.risk, "Write");
        assert_eq!(
            h.authorization(&tool, "{}").await,
            Authorization::NeedsConfirmation
        );
    }

    #[tokio::test]
    async fn mcp_execute_rechecks_policy_and_explicit_host_policy() {
        let mut map = std::collections::HashMap::new();
        map.insert(7u64, "blocked-host".to_string());
        let hosts: SessionHostLookup = Arc::new(move |sid| map.get(&sid).cloned());
        let h = McpAgentHost::new(
            Arc::new(McpRegistry::default()),
            "srv.example".into(),
            Arc::new(AiRunControl::new(None)),
            vec![entry("s", "read_file", "", ToolRisk::ReadOnly)],
            hosts,
            AiAccessPolicy {
                allowed_hosts: vec!["srv.example".into()],
                ..Default::default()
            },
        );
        let _ = h.tools().await;
        let tool = h.resolve("s__read_file").await.unwrap();
        let err = h
            .execute(&tool, r#"{"sid":"7","path":"/etc/passwd"}"#)
            .await
            .expect_err("显式 sid 指向白名单外主机必须拒绝");
        assert!(err.to_string().contains("目标会话主机"), "{err}");

        // 动作白名单在执行时再次校验（绕过 authorization 直接调用）。
        let h2 = host_with_policy(
            vec![entry("s", "read_file", "", ToolRisk::ReadOnly)],
            AiAccessPolicy {
                allowed_actions: vec![jsh_ai::AiAction::ReadTerminal],
                ..Default::default()
            },
        );
        let _ = h2.tools().await;
        let tool = ResolvedTool {
            public_name: "s__read_file".into(),
            server: "s".into(),
            tool: "read_file".into(),
            risk: "ReadOnly".into(),
        };
        let err = h2.execute(&tool, "{}").await.expect_err("动作未允许");
        assert!(err.to_string().contains("CallTool"), "{err}");
    }

    #[test]
    fn local_path_resolution_supports_multiple_roots_and_rejects_escape() {
        let base = std::env::temp_dir().join(format!(
            "jsh_ai_local_root_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("root");
        let root2 = base.join("root2");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&root2).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("ok.txt"), b"ok").unwrap();
        std::fs::write(root2.join("ok2.txt"), b"ok2").unwrap();
        std::fs::write(outside.join("secret.txt"), b"secret").unwrap();

        let roots = vec![
            root.canonicalize().unwrap(),
            root2.canonicalize().unwrap(),
        ];
        assert_eq!(
            resolve_local_path_in_roots(&roots, "ok.txt").unwrap(),
            root.join("ok.txt").canonicalize().unwrap()
        );
        // 任一允许根目录中的绝对路径均允许。
        assert_eq!(
            resolve_local_path_in_roots(&roots, &root2.join("ok2.txt").to_string_lossy())
                .unwrap(),
            root2.join("ok2.txt").canonicalize().unwrap()
        );
        assert!(
            resolve_local_path_in_roots(&roots, "../outside/secret.txt").is_err(),
            "路径穿越必须拒绝"
        );
        assert!(resolve_local_path_in_roots(&roots, "missing.txt").is_err());

        // 符号链接逃逸任一 root 必须拒绝。
        let link = root.join("link.txt");
        #[cfg(windows)]
        let symlink_res = std::os::windows::fs::symlink_file(outside.join("secret.txt"), &link);
        #[cfg(unix)]
        let symlink_res = std::os::unix::fs::symlink(outside.join("secret.txt"), &link);
        #[cfg(not(any(windows, unix)))]
        let symlink_res: std::io::Result<()> = Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlink not supported",
        ));
        if symlink_res.is_ok() {
            assert!(
                resolve_local_path_in_roots(&roots, "link.txt").is_err(),
                "符号链接指向 root 外必须拒绝"
            );
        }
        // 根目录外绝对路径拒绝，错误消息列出允许根目录并提示 JSH_AI_LOCAL_ROOT。
        let err = resolve_local_path_in_roots(&roots, &outside.join("secret.txt").to_string_lossy())
            .unwrap_err()
            .to_string();
        assert!(err.contains("JSH_AI_LOCAL_ROOT"), "{err}");
        assert!(err.contains(&root2.canonicalize().unwrap().display().to_string()), "{err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn local_roots_env_path_list_and_default_home_cwd() {
        let base = std::env::temp_dir().join(format!(
            "jsh_ai_local_roots_cfg_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let a = base.join("a");
        let b = base.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        // 平台路径列表分隔符拆分多个根目录，保持顺序（第一个为相对路径基准）。
        let joined = std::env::join_paths([&a, &b]).unwrap();
        let roots = compute_local_roots(Some(&joined), &[], None).unwrap();
        assert_eq!(
            roots,
            vec![a.canonicalize().unwrap(), b.canonicalize().unwrap()]
        );
        // 显式设置时不再追加 home/cwd。
        let roots = compute_local_roots(Some(&joined), &[base.clone()], Some(&base)).unwrap();
        assert_eq!(roots.len(), 2);

        // 未设置环境变量：默认包含 home 与 cwd，并去重。
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let roots = compute_local_roots(None, &[home.clone(), home.clone()], Some(&a)).unwrap();
        assert!(roots.contains(&home.canonicalize().unwrap()));
        assert!(roots.contains(&a.canonicalize().unwrap()));
        assert_eq!(roots.len(), 2);
        let roots = compute_local_roots(None, &[a.clone()], Some(&a)).unwrap();
        assert_eq!(roots.len(), 1);

        // 无效显式目录报错并提示 JSH_AI_LOCAL_ROOT。
        let bad = std::env::join_paths([a.join("missing")]).unwrap();
        let err = compute_local_roots(Some(&bad), &[], None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("JSH_AI_LOCAL_ROOT"), "{err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn call_tool_policy_supports_wildcard_and_server_qualified_patterns() {
        let entries = vec![
            entry("server-a", "search", "", ToolRisk::ReadOnly),
            entry("server-b", "search", "", ToolRisk::ReadOnly),
            entry("server-b", "delete", "", ToolRisk::ReadOnly),
        ];
        // "*" 允许全部工具。
        let wildcard = host_with_policy(
            entries.clone(),
            AiAccessPolicy {
                allowed_actions: vec![jsh_ai::AiAction::CallTool("*".into())],
                ..Default::default()
            },
        );
        assert_eq!(wildcard.tools().await.len(), 3);

        // server:tool 仅允许指定服务器上的工具，不因同名放行另一台服务器。
        let qualified = host_with_policy(
            entries.clone(),
            AiAccessPolicy {
                allowed_actions: vec![jsh_ai::AiAction::CallTool("server-a:search".into())],
                ..Default::default()
            },
        );
        let names: Vec<String> = qualified
            .tools()
            .await
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, vec!["server-a__search".to_string()]);
        let blocked = ResolvedTool {
            public_name: "server-b__search".into(),
            server: "server-b".into(),
            tool: "search".into(),
            risk: "ReadOnly".into(),
        };
        assert!(matches!(
            qualified.authorization(&blocked, "{}").await,
            Authorization::Denied(_)
        ));
        assert!(qualified.execute(&blocked, "{}").await.is_err());

        // server__tool / 公开名风格与裸名旧配置同样生效。
        let dunder = host_with_policy(
            entries.clone(),
            AiAccessPolicy {
                allowed_actions: vec![jsh_ai::AiAction::CallTool("server-b__delete".into())],
                ..Default::default()
            },
        );
        assert_eq!(dunder.tools().await.len(), 1);
        let bare = host_with_policy(
            entries,
            AiAccessPolicy {
                allowed_actions: vec![jsh_ai::AiAction::CallTool("delete".into())],
                ..Default::default()
            },
        );
        assert_eq!(bare.tools().await.len(), 1);
    }

    #[tokio::test]
    async fn execute_accepts_empty_and_null_arguments_as_empty_object() {
        let h = host(vec![entry("s", "read_file", "", ToolRisk::ReadOnly)]);
        let _ = h.tools().await;
        let tool = h.resolve("s__read_file").await.unwrap();
        // 无工具服务器时会在调用阶段报未连接，但参数解析必须已经通过（不是 JSON 参数错误）。
        for args in ["", "   ", "null"] {
            let err = h.execute(&tool, args).await.unwrap_err().to_string();
            assert!(!err.contains("合法 JSON") && !err.contains("JSON 对象"), "{args}: {err}");
        }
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
        // local/LOCAL 哨兵是合法本机目标，不能被当成非法会话 id 拒绝。
        assert_eq!(
            explicit_target_host(&hosts, &serde_json::json!({ "sid": "local" })).unwrap(),
            Some(LOCAL_TARGET_HOST.to_string())
        );
        assert_eq!(
            explicit_target_host(&hosts, &serde_json::json!({ "sid": "LOCAL" })).unwrap(),
            Some(LOCAL_TARGET_HOST.to_string())
        );
        assert!(is_local_sid_sentinel(" local "));
    }

    #[tokio::test]
    async fn local_sid_sentinel_passes_policy_even_with_allowed_hosts_and_builtin_local_tools() {
        let mut map = std::collections::HashMap::new();
        map.insert(7u64, "prod-1".to_string());
        let hosts: SessionHostLookup = Arc::new(move |sid| map.get(&sid).cloned());
        let h = McpAgentHost::new(
            Arc::new(McpRegistry::default()),
            "prod-1".into(),
            Arc::new(AiRunControl::new(None)),
            vec![entry("s", "read_file", "", ToolRisk::ReadOnly)],
            hosts,
            AiAccessPolicy {
                allowed_hosts: vec!["prod-1".into()],
                ..Default::default()
            },
        );
        let _ = h.tools().await;
        let tool = ResolvedTool {
            public_name: "s__read_file".into(),
            server: "s".into(),
            tool: "read_file".into(),
            risk: "ReadOnly".into(),
        };
        assert_eq!(
            h.authorization(&tool, r#"{"sid":"local","path":"foo"}"#)
                .await,
            Authorization::Allowed
        );
        // 执行路径同样不应因 local 哨兵被误判为白名单外主机（会继续到 MCP 未连接错误）。
        let err = h
            .execute(&tool, r#"{"sid":"local","path":"foo"}"#)
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains("目标会话主机"), "{err}");
    }
}
