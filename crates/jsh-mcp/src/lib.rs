//! MCP 客户端：官方 SDK（rmcp）stdio 连接 + 工具最小权限授权、危险调用确认、调用审计。

pub mod access;
pub mod client;
pub mod server;

use std::collections::{HashMap, HashSet};

use jsh_core::{DomainError, Result};
use serde::{Deserialize, Serialize};

/// 工具权限级别。
// 顺序即风险高低：ReadOnly < Write < Dangerous（供 McpResourceScope::max_risk 比较）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ToolRisk {
    ReadOnly,
    Write,
    Dangerous,
}

impl ToolRisk {
    /// 稳定的展示名（CLI 授权参数与 MCP 工具清单共用）。
    pub fn as_str(&self) -> &'static str {
        match self {
            ToolRisk::ReadOnly => "ReadOnly",
            ToolRisk::Write => "Write",
            ToolRisk::Dangerous => "Dangerous",
        }
    }
}

/// 按工具名推断风险级别。外部 MCP 工具通常不携带 risk 元数据，
/// 因此客户端/服务端统一按此规则评估：识别不出的工具一律视为危险操作，
/// 必须由用户显式确认后才能执行（绝不静默放行写操作）。
pub fn infer_tool_risk(name: &str) -> ToolRisk {
    // 内置工具名与 `server::tool_catalog` 的风险级别逐一显式对齐。
    // 关键词规则只作为外部 MCP 工具的兜底：例如 `download_file` 同时含
    // “download”（读词）与“write”语义，必须先按精确名称判为 Write；
    // `send_input` 含 “send”（写词）但实为可执行命令的 Dangerous。
    match name {
        // ReadOnly
        "list_profiles" | "get_profile" | "list_sessions" | "read_terminal"
        | "list_directory" | "stat_path" | "read_file" | "list_forwards" | "list_transfers"
        | "get_settings" | "smb_restricted_admin_status" | "ssh_server_audit_status" => {
            return ToolRisk::ReadOnly;
        }
        // Write
        "create_profile" | "update_profile" | "connect_profile" | "reconnect_session"
        | "close_session" | "resize_terminal" | "write_file" | "make_directory"
        | "rename_path" | "upload_file" | "download_file" | "upload_compressed"
        | "download_compressed" | "add_forward" | "remove_forward" | "cancel_transfer"
        | "update_settings" => return ToolRisk::Write,
        // Dangerous
        "delete_profile" | "send_input" | "run_command" | "write_terminal" | "delete_path"
        | "smb_enable_restricted_admin" | "ssh_server_modify" | "cleanup_session" => {
            return ToolRisk::Dangerous;
        }
        _ => {}
    }
    let n = name.to_ascii_lowercase();
    // 危险关键词优先（避免 "remove" 被 "move" 先匹配成 Write）。
    if [
        "delete", "remove", "exec", "execute", "run", "shell", "bash", "kill", "format", "drop",
        "reset", "shutdown", "truncate",
    ]
    .iter()
    .any(|p| n.contains(p))
    {
        return ToolRisk::Dangerous;
    }
    // 写关键词必须先于读关键词判断：`read_write_file` / `get_or_create`
    // 这类名字同时含读写词，按读放行会把写操作静默当只读。
    if [
        "write", "edit", "create", "update", "set", "move", "copy", "upload", "send", "open",
        "click", "type", "put", "add", "insert", "replace", "rename", "mkdir", "make", "save",
        "patch", "post", "grant", "revoke",
    ]
    .iter()
    .any(|p| n.contains(p))
    {
        return ToolRisk::Write;
    }
    if [
        "read", "list", "get", "fetch", "search", "query", "stat", "status", "describe", "inspect",
        "view", "show", "find", "download",
    ]
    .iter()
    .any(|p| n.contains(p))
    {
        return ToolRisk::ReadOnly;
    }
    ToolRisk::Dangerous
}

/// MCP 工具描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub risk: ToolRisk,
}

/// 授权决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthDecision {
    Allowed,
    RequiresConfirmation,
    Denied,
}

/// 工具授权策略：只读自动放行，写/危险需确认，未登记工具拒绝。
#[derive(Debug, Default)]
pub struct ToolPolicy {
    granted: HashSet<String>,
    /// (server, tool) 作用域授权：用户在某个 MCP 服务器上确认过某个工具，
    /// 不应自动放行另一台服务器上的同名工具。
    granted_scoped: HashSet<(String, String)>,
    granted_risk: HashSet<ToolRisk>,
    /// 非工具级的作用域授权（如本机文件系统访问 `local-fs`）。
    granted_scopes: HashSet<String>,
}

impl ToolPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// 预先批准某工具（UI 用户确认后调用）。
    pub fn grant(&mut self, tool: &str) {
        self.granted.insert(tool.to_string());
    }

    /// 批准一个命名作用域（如 `local-fs`：允许本机任意路径，应用自身数据仍受保护）。
    pub fn grant_scope(&mut self, scope: &str) {
        self.granted_scopes.insert(scope.to_string());
    }

    /// 作用域是否已授权。
    pub fn scope_granted(&self, scope: &str) -> bool {
        self.granted_scopes.contains(scope)
    }

    /// 按服务器作用域批准工具；推荐使用此接口而非全局 `grant`。
    pub fn grant_for(&mut self, server: &str, tool: &str) {
        self.granted_scoped
            .insert((server.to_string(), tool.to_string()));
    }

    /// 按风险级别批量批准。
    pub fn grant_risk(&mut self, risk: ToolRisk) {
        self.granted_risk.insert(risk);
    }

    /// 是否已按风险级别授权（不计工具名白名单）。
    /// 供 app 侧做“危险字段/危险连接配置需要显式 dangerous 授权”的判定。
    pub fn risk_granted(&self, risk: ToolRisk) -> bool {
        self.granted_risk.contains(&risk)
    }

    /// 撤销批准。
    pub fn revoke(&mut self, tool: &str) {
        self.granted.remove(tool);
        self.granted_scoped.retain(|(_, t)| t != tool);
    }

    /// 撤销某服务器上的工具授权。
    pub fn revoke_for(&mut self, server: &str, tool: &str) {
        self.granted_scoped
            .remove(&(server.to_string(), tool.to_string()));
    }

    pub fn decide(&self, tool: &ToolDescriptor) -> AuthDecision {
        if self.granted.contains(&tool.name) || self.granted_risk.contains(&tool.risk) {
            return AuthDecision::Allowed;
        }
        match tool.risk {
            ToolRisk::ReadOnly => AuthDecision::Allowed,
            ToolRisk::Write | ToolRisk::Dangerous => AuthDecision::RequiresConfirmation,
        }
    }

    /// 按服务器作用域判定：只接受该 server 上被明确批准的工具，
    /// 绝不借用全局 grant 或其他服务器的同名工具授权。
    pub fn decide_for(&self, server: &str, tool: &ToolDescriptor) -> AuthDecision {
        if self
            .granted_scoped
            .contains(&(server.to_string(), tool.name.clone()))
            || self.granted_risk.contains(&tool.risk)
        {
            return AuthDecision::Allowed;
        }
        match tool.risk {
            ToolRisk::ReadOnly => AuthDecision::Allowed,
            ToolRisk::Write | ToolRisk::Dangerous => AuthDecision::RequiresConfirmation,
        }
    }

    /// 当前授权摘要（GUI 设置页 / MCP 服务信息展示用）。
    pub fn summary(&self) -> PolicySummary {
        let mut risks: Vec<String> = self
            .granted_risk
            .iter()
            .map(|r| r.as_str().to_string())
            .collect();
        risks.sort();
        let mut tools: Vec<String> = self.granted.iter().cloned().collect();
        tools.extend(self.granted_scoped.iter().map(|(_, t)| t.clone()));
        tools.sort();
        tools.dedup();
        let mut scopes: Vec<String> = self.granted_scopes.iter().cloned().collect();
        scopes.sort();
        PolicySummary {
            granted_risks: risks,
            granted_tools: tools,
            granted_scopes: scopes,
        }
    }
}

/// 授权策略的只读摘要（序列化给前端）。
/// 字段与前端的 camelCase 约定一致（嵌套结构不受父 DTO 的 rename_all 影响）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicySummary {
    pub granted_risks: Vec<String>,
    pub granted_tools: Vec<String>,
    /// 非工具级作用域授权（`local-fs` 等）；旧前端可忽略。
    #[serde(default)]
    pub granted_scopes: Vec<String>,
}

/// 审计记录（不含参数中的敏感信息，由调用方保证脱敏）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub tool: String,
    pub decision: String,
    pub result: String,
    /// ISO-8601 时间戳；旧记录缺失时为空。
    #[serde(default)]
    pub timestamp: String,
    /// 关联会话 id（可空）。
    #[serde(default)]
    pub session: Option<String>,
}

/// 调用审计日志：内存环形保留 + 可选落盘（MCP 独立进程没有 GUI，落盘是主要出口）。
#[derive(Debug, Default)]
pub struct AuditLog {
    entries: Vec<AuditEntry>,
    file: Option<std::path::PathBuf>,
}

/// 内存中保留的最大条目数，避免长驻 MCP 进程无界增长。
const MAX_AUDIT_ENTRIES: usize = 512;
/// 审计文件单文件上限（8 MiB）；超过后轮转到 `<path>.1`，避免无限占盘。
const MAX_AUDIT_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// 轮转备份路径（`mcp-audit.log` → `mcp-audit.log.1`）。
fn audit_rotate_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    std::path::PathBuf::from(os)
}

/// 按 Unix 权限要求打开追加审计文件（不存在则创建，0600）。
fn open_audit_append(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// 当前审计文件达到上限时轮转到 `.1`（仅保留一个历史备份）。
fn rotate_audit_if_needed(path: &std::path::Path) {
    let too_large = std::fs::metadata(path)
        .map(|m| m.len() >= MAX_AUDIT_FILE_BYTES)
        .unwrap_or(false);
    if !too_large {
        return;
    }
    let backup = audit_rotate_path(path);
    let _ = std::fs::remove_file(&backup);
    if let Err(e) = std::fs::rename(path, &backup) {
        tracing::warn!(
            "轮转 MCP 审计文件失败 {}: {e}",
            path.display()
        );
    }
}

impl AuditLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加写入的审计文件（JSON Lines）。父目录会自动创建。
    /// Unix 下目录权限收紧为 0700，审计文件创建为 0600。
    pub fn set_file(&mut self, path: impl Into<std::path::PathBuf>) -> std::io::Result<()> {
        let path = path.into();
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        // 立即以正确权限创建/打开一次，避免文件落盘前使用宽松默认 umask。
        let file = open_audit_append(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        drop(file);
        self.file = Some(path);
        Ok(())
    }

    pub fn file(&self) -> Option<&std::path::Path> {
        self.file.as_deref()
    }

    pub fn record(&mut self, tool: &str, decision: AuthDecision, result: &str) {
        self.record_with_session(tool, decision, result, None);
    }

    pub fn record_with_session(
        &mut self,
        tool: &str,
        decision: AuthDecision,
        result: &str,
        session: Option<&str>,
    ) {
        let entry = AuditEntry {
            tool: tool.to_string(),
            decision: format!("{decision:?}"),
            result: result.to_string(),
            timestamp: chrono::Local::now().to_rfc3339(),
            session: session.map(str::to_string),
        };
        if let Some(path) = &self.file {
            #[derive(Serialize)]
            struct Line<'a> {
                ts: &'a str,
                tool: &'a str,
                decision: &'a str,
                session: Option<&'a str>,
                summary: &'a str,
            }
            let line = Line {
                ts: &entry.timestamp,
                tool: &entry.tool,
                decision: &entry.decision,
                session: entry.session.as_deref(),
                summary: &entry.result,
            };
            rotate_audit_if_needed(path);
            match open_audit_append(path) {
                Ok(mut f) => {
                    use std::io::Write;
                    if let Ok(encoded) = serde_json::to_string(&line) {
                        let _ = writeln!(f, "{encoded}");
                    }
                }
                Err(e) => tracing::warn!("写 MCP 审计文件失败 {}: {e}", path.display()),
            }
        }
        self.entries.push(entry);
        if self.entries.len() > MAX_AUDIT_ENTRIES {
            let excess = self.entries.len() - MAX_AUDIT_ENTRIES;
            self.entries.drain(..excess);
        }
    }

    pub fn entries(&self) -> &[AuditEntry] {
        &self.entries
    }
}

/// 工具注册表 + 授权 + 审计的门面。
#[derive(Debug, Default)]
pub struct McpClient {
    tools: HashMap<String, ToolDescriptor>,
    policy: ToolPolicy,
    audit: AuditLog,
}

impl McpClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: ToolDescriptor) {
        self.tools.insert(tool.name.clone(), tool);
    }

    /// 请求调用工具。未登记返回错误；需确认时返回明确错误（由 UI 确认后重新请求并 grant）。
    pub fn invoke(&mut self, name: &str) -> Result<AuthDecision> {
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| DomainError::protocol("mcp", format!("未登记的工具: {name}")))?;
        let decision = self.policy.decide(tool);
        let result = match decision {
            AuthDecision::Allowed => "executed",
            AuthDecision::RequiresConfirmation => "pending-confirmation",
            AuthDecision::Denied => "denied",
        };
        self.audit.record(name, decision, result);
        Ok(decision)
    }

    pub fn grant(&mut self, tool: &str) {
        self.policy.grant(tool);
    }

    pub fn audit(&self) -> &[AuditEntry] {
        self.audit.entries()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, risk: ToolRisk) -> ToolDescriptor {
        ToolDescriptor {
            name: name.into(),
            description: String::new(),
            risk,
        }
    }

    #[test]
    fn readonly_auto_allowed() {
        assert_eq!(
            ToolPolicy::new().decide(&tool("read", ToolRisk::ReadOnly)),
            AuthDecision::Allowed
        );
    }

    #[test]
    fn dangerous_requires_confirmation() {
        assert_eq!(
            ToolPolicy::new().decide(&tool("rm", ToolRisk::Dangerous)),
            AuthDecision::RequiresConfirmation
        );
    }

    #[test]
    fn grant_then_allowed() {
        let mut p = ToolPolicy::new();
        p.grant("rm");
        assert_eq!(
            p.decide(&tool("rm", ToolRisk::Dangerous)),
            AuthDecision::Allowed
        );
    }

    #[test]
    fn scoped_grant_does_not_authorize_same_tool_on_another_server() {
        let mut p = ToolPolicy::new();
        p.grant_for("server-a", "write_terminal");
        assert_eq!(
            p.decide_for("server-a", &tool("write_terminal", ToolRisk::Dangerous)),
            AuthDecision::Allowed
        );
        assert_eq!(
            p.decide_for("server-b", &tool("write_terminal", ToolRisk::Dangerous)),
            AuthDecision::RequiresConfirmation
        );
        p.revoke_for("server-a", "write_terminal");
        assert_eq!(
            p.decide_for("server-a", &tool("write_terminal", ToolRisk::Dangerous)),
            AuthDecision::RequiresConfirmation
        );
    }

    #[test]
    fn unregistered_tool_is_error() {
        let mut c = McpClient::new();
        assert!(c.invoke("nope").is_err());
    }

    #[test]
    fn infer_risk_is_conservative() {
        assert_eq!(infer_tool_risk("list_directory"), ToolRisk::ReadOnly);
        assert_eq!(infer_tool_risk("read_file"), ToolRisk::ReadOnly);
        assert_eq!(infer_tool_risk("connect_profile"), ToolRisk::Write);
        assert_eq!(infer_tool_risk("write_terminal"), ToolRisk::Dangerous);
        // 同时含读写关键词时按写处理，不能被 “read” 抢先判成只读。
        assert_eq!(infer_tool_risk("read_write_file"), ToolRisk::Write);
        assert_eq!(infer_tool_risk("get_or_create"), ToolRisk::Write);
        // 内置工具的精确风险：download 是写操作，send_input 是危险操作。
        assert_eq!(infer_tool_risk("download_file"), ToolRisk::Write);
        assert_eq!(infer_tool_risk("download_compressed"), ToolRisk::Write);
        assert_eq!(infer_tool_risk("upload_file"), ToolRisk::Write);
        assert_eq!(infer_tool_risk("upload_compressed"), ToolRisk::Write);
        assert_eq!(infer_tool_risk("send_input"), ToolRisk::Dangerous);
        assert_eq!(infer_tool_risk("run_command"), ToolRisk::Dangerous);
        // 未知工具不得静默放行
        assert_eq!(infer_tool_risk("do_something"), ToolRisk::Dangerous);
    }

    #[test]
    fn inferred_risk_matches_catalog_for_all_builtin_tools() {
        for tool in crate::server::tool_catalog() {
            assert_eq!(
                infer_tool_risk(&tool.name),
                tool.risk,
                "工具 {} 的风险推断与目录不一致",
                tool.name
            );
        }
    }

    #[test]
    fn audit_log_rotates_at_size_limit_and_stays_jsonl() {
        let dir = std::env::temp_dir().join(format!("jsh-mcp-audit-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("mcp-audit.log");
        let mut log = AuditLog::new();
        log.set_file(&path).unwrap();
        // 预置超限审计文件（合法 JSONL 行）。
        let line = format!(
            "{}\n",
            serde_json::json!({"ts":"old","tool":"t","decision":"Allowed","summary":"x"})
        );
        let mut big = String::new();
        while big.len() as u64 <= MAX_AUDIT_FILE_BYTES {
            big.push_str(&line);
        }
        std::fs::write(&path, &big).unwrap();
        log.record_with_session("read_file", AuthDecision::Allowed, "ok: path=a", None);
        let backup = audit_rotate_path(&path);
        assert!(backup.exists(), "旧审计文件应轮转到 .1");
        assert_eq!(std::fs::metadata(&backup).unwrap().len(), big.len() as u64);
        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 1);
        let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v["tool"], "read_file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_log_creates_parent_and_restricts_modes_on_unix() {
        let dir = std::env::temp_dir().join(format!("jsh-mcp-audit-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let parent = dir.join("logs");
        let path = parent.join("mcp-audit.log");
        let mut log = AuditLog::new();
        log.set_file(&path).unwrap();
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_records_audit() {
        let mut c = McpClient::new();
        c.register(tool("run", ToolRisk::Write));
        assert_eq!(c.invoke("run").unwrap(), AuthDecision::RequiresConfirmation);
        c.grant("run");
        assert_eq!(c.invoke("run").unwrap(), AuthDecision::Allowed);
        assert_eq!(c.audit().len(), 2);
    }

    #[test]
    fn policy_summary_serializes_camel_case_for_ui() {
        // 嵌套结构不受父 DTO rename_all 影响，必须自己声明 camelCase（前端按此读取）。
        let mut p = ToolPolicy::new();
        p.grant_risk(ToolRisk::Write);
        p.grant_scope("local-fs");
        let v = serde_json::to_value(p.summary()).unwrap();
        assert_eq!(v["grantedRisks"], serde_json::json!(["Write"]));
        assert_eq!(v["grantedScopes"], serde_json::json!(["local-fs"]));
        assert!(v.get("granted_risks").is_none());
    }
}
