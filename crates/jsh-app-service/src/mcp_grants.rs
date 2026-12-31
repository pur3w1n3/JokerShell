//! MCP 服务端启动授权：`--mcp-allow` / `JSH_MCP_ALLOW` 解析与应用。
//!
//! 默认只放行只读工具；写 / 危险工具必须显式授权：
//! - `--mcp-allow write`       放行 Write 级工具（连接、关闭会话、文件写入…）
//! - `--mcp-allow dangerous`   放行 Dangerous 级工具（命令执行、删除、服务端修改），隐含 write
//! - `--mcp-allow tool:<名称>` 只放行某个工具（可与上面组合，逗号分隔可重复传）
//! - `--mcp-allow local-fs`    允许本机文件工具访问默认授权目录之外的路径
//!   （默认仅允许调用 MCP 的目录：优先客户端 `roots/list` 声明的 workspace 根目录，
//!   roots 须通过安全校验：已存在目录、非 UNC/设备/verbatim、非盘符/文件系统根、
//!   非主目录或其祖先；通过后接受任意 workspace，不要求位于调用方 cwd 内；
//!   未声明有效 roots 时回退到启动服务端时捕获的调用方 cwd，
//!   或由 `JSH_MCP_LOCAL_ROOT` 显式指定；应用自身 data/ 与日志始终拒绝）
//!
//! 授权决定会在 `--mcp-server` 启动时写入 stderr 与 MCP 审计文件，便于事后对账。

use jsh_mcp::{PolicySummary, ToolRisk};

/// 解析后的授权集合。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpGrants {
    pub write: bool,
    pub dangerous: bool,
    pub tools: Vec<String>,
    /// 是否允许本机文件系统访问任意路径（仍不可访问应用自身数据）。
    pub local_fs: bool,
    /// 允许访问的连接分组/标签（`--mcp-allow tag:<名称>`）；为空表示不按标签限制。
    pub tags: Vec<String>,
    /// 允许访问的连接 IP / 主机通配（`--mcp-allow host:<IP或主机模式>`）；与 `tags` 取并集。
    /// 兼容解析 `alias:`/`name:`（存入时去掉前缀）：`host:`/`ip:` 只匹配目标 host /
    /// host:port；`alias:`/`name:` 以及旧配置中的裸连接名兼容匹配连接显示名
    /// （trim、大小写不敏感、支持 `*` 通配）。显示名可被 Write 授权编辑，安全要求高时
    /// 请优先使用 host/tag 范围。
    pub hosts: Vec<String>,
}

impl McpGrants {
    /// 从命令行与可选环境变量解析。未知取值返回可行动的错误。
    pub fn parse(args: &[String], env: Option<&str>) -> Result<Self, String> {
        let mut grants = Self::default();
        let mut values: Vec<String> = Vec::new();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            if arg == "--mcp-allow" {
                let v = it.next().ok_or_else(|| {
                    "--mcp-allow 缺少取值（read / write / dangerous / local-fs / tool:<名称>）"
                        .to_string()
                })?;
                values.push(v.clone());
            } else if let Some(v) = arg.strip_prefix("--mcp-allow=") {
                values.push(v.to_string());
            }
        }
        if let Some(env) = env {
            values.push(env.to_string());
        }
        for value in values {
            for item in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let lower = item.to_ascii_lowercase();
                match lower.as_str() {
                    // read 是默认级别：显式写出也接受，便于 self-documenting 配置。
                    "read" | "readonly" | "read-only" => {}
                    "write" => grants.write = true,
                    "dangerous" | "danger" | "all" | "*" => {
                        grants.write = true;
                        grants.dangerous = true;
                    }
                    "local-fs" | "local_fs" | "fs:local" => grants.local_fs = true,
                    _ if lower.starts_with("tool:") => {
                        let tool = item[5..].trim();
                        if tool.is_empty() {
                            return Err("--mcp-allow tool: 缺少工具名".into());
                        }
                        grants.tools.push(tool.to_string());
                    }
                    _ if lower.starts_with("tag:") || lower.starts_with("group:") => {
                        let prefix_len = if lower.starts_with("tag:") { 4 } else { 6 };
                        let tag = item[prefix_len..].trim();
                        if tag.is_empty() {
                            return Err("--mcp-allow tag: 缺少连接标签名".into());
                        }
                        if !grants.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
                            grants.tags.push(tag.to_string());
                        }
                    }
                    _ if lower.starts_with("host:")
                        || lower.starts_with("ip:")
                        || lower.starts_with("alias:")
                        || lower.starts_with("name:") =>
                    {
                        let prefix_len = item.find(':').map(|i| i + 1).unwrap_or(0);
                        let host = item[prefix_len..].trim();
                        if host.is_empty() {
                            return Err("--mcp-allow host: 缺少 IP 或连接别名".into());
                        }
                        if !grants.hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
                            grants.hosts.push(host.to_string());
                        }
                    }
                    _ => {
                        return Err(format!(
                            "未知授权级别: {item}（支持 read / write / dangerous / local-fs / tool:<名称> / tag:<分组> / host:<IP或别名>）"
                        ));
                    }
                }
            }
        }
        grants.tools.sort();
        grants.tools.dedup();
        Ok(grants)
    }

    /// 把授权应用到 MCP 服务端实例（host 列表由 app 侧按 profile_matches_scope 解析：
    /// 裸值兼容主机与连接显示名别名）。
    pub fn apply(&self, server: &jsh_mcp::server::JshMcpServer) {
        if self.write {
            server.grant_risk(ToolRisk::Write);
        }
        if self.dangerous {
            server.grant_risk(ToolRisk::Write);
            server.grant_risk(ToolRisk::Dangerous);
        }
        if self.local_fs {
            server.grant_local_fs();
        }
        for tool in &self.tools {
            server.grant(tool);
        }
        for tag in &self.tags {
            server.grant_tag(tag);
        }
        for host in &self.hosts {
            server.grant_host(host);
        }
    }

    /// 与 `apply` 一致的摘要（mcp_server_info 展示 / 审计写入）。
    pub fn summary(&self) -> PolicySummary {
        let mut risks = Vec::new();
        if self.write {
            risks.push(ToolRisk::Write.as_str().to_string());
        }
        if self.dangerous {
            risks.push(ToolRisk::Dangerous.as_str().to_string());
        }
        let mut scopes = Vec::new();
        if self.local_fs {
            scopes.push("local-fs".to_string());
        }
        for tag in &self.tags {
            scopes.push(format!("tag:{tag}"));
        }
        for host in &self.hosts {
            scopes.push(format!("host:{host}"));
        }
        PolicySummary {
            granted_risks: risks,
            granted_tools: self.tools.clone(),
            granted_scopes: scopes,
        }
    }

    /// 人类可读的授权描述（日志 / 审计）。
    pub fn describe(&self) -> String {
        let level = if self.dangerous {
            "dangerous（含 write）"
        } else if self.write {
            "write"
        } else {
            "read（默认，仅只读）"
        };
        let mut extras = Vec::new();
        if self.local_fs {
            extras.push("本机任意路径(local-fs)".to_string());
        }
        for tag in &self.tags {
            extras.push(format!("连接标签(tag:{tag})"));
        }
        for host in &self.hosts {
            extras.push(format!("连接/主机(host:{host})"));
        }
        extras.extend(self.tools.iter().cloned());
        let tools = if extras.is_empty() {
            String::new()
        } else {
            format!("；额外授权: {}", extras.join(", "))
        };
        format!("授权级别 {level}{tools}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn default_is_read_only() {
        let g = McpGrants::parse(&args(&[]), None).unwrap();
        assert_eq!(g, McpGrants::default());
        assert!(g.summary().granted_risks.is_empty());
    }

    #[test]
    fn write_and_dangerous() {
        let g = McpGrants::parse(&args(&["--mcp-allow", "write"]), None).unwrap();
        assert!(g.write && !g.dangerous);
        let g = McpGrants::parse(&args(&["--mcp-allow=dangerous"]), None).unwrap();
        assert!(g.write && g.dangerous);
        assert_eq!(
            g.summary().granted_risks,
            vec!["Write".to_string(), "Dangerous".to_string()]
        );
    }

    #[test]
    fn tag_scope_parses_and_summarizes() {
        let g =
            McpGrants::parse(&args(&["--mcp-allow", "write,tag:生产环境,tag:测试"]), None).unwrap();
        assert!(g.write);
        assert_eq!(g.tags, vec!["生产环境".to_string(), "测试".to_string()]);
        assert_eq!(
            g.summary().granted_scopes,
            vec!["tag:生产环境".to_string(), "tag:测试".to_string()]
        );
        assert!(g.describe().contains("tag:生产环境"));
    }

    #[test]
    fn host_and_alias_scope_parses_and_summarizes() {
        let g = McpGrants::parse(
            &args(&[
                "--mcp-allow",
                "read,host:192.168.1.10,alias:生产Web,ip:10.0.0.*,name:bastion-*",
            ]),
            None,
        )
        .unwrap();
        assert_eq!(
            g.hosts,
            vec![
                "192.168.1.10".to_string(),
                "生产Web".to_string(),
                "10.0.0.*".to_string(),
                "bastion-*".to_string(),
            ]
        );
        assert_eq!(
            g.summary().granted_scopes,
            vec![
                "host:192.168.1.10".to_string(),
                "host:生产Web".to_string(),
                "host:10.0.0.*".to_string(),
                "host:bastion-*".to_string(),
            ]
        );
        assert!(g.describe().contains("host:生产Web"));
        assert!(g.describe().contains("host:bastion-*"));
    }

    #[test]
    fn comma_separated_and_tool_whitelist() {
        let g =
            McpGrants::parse(&args(&["--mcp-allow", "read,write,tool:delete_path"]), None).unwrap();
        assert!(g.write && !g.dangerous);
        assert_eq!(g.tools, vec!["delete_path".to_string()]);
        assert_eq!(g.summary().granted_tools, vec!["delete_path".to_string()]);
    }

    #[test]
    fn env_is_merged() {
        let g = McpGrants::parse(&args(&[]), Some("dangerous")).unwrap();
        assert!(g.dangerous);
    }

    #[test]
    fn local_fs_scope_is_explicit() {
        let g = McpGrants::parse(&args(&[]), None).unwrap();
        assert!(!g.local_fs);
        assert!(g.summary().granted_scopes.is_empty());
        // 别名均等价；local-fs 不隐含 write。
        for flag in ["local-fs", "fs:local", "local_fs"] {
            let g = McpGrants::parse(&args(&["--mcp-allow", flag]), None).unwrap();
            assert!(g.local_fs, "{flag}");
            assert!(!g.write, "local-fs 不应放开写工具");
            assert_eq!(g.summary().granted_scopes, vec!["local-fs".to_string()]);
            assert!(g.describe().contains("local-fs"));
        }
    }

    #[test]
    fn unknown_level_is_error() {
        let err = McpGrants::parse(&args(&["--mcp-allow", "root"]), None).unwrap_err();
        assert!(err.contains("未知授权级别"), "{err}");
        assert!(McpGrants::parse(&args(&["--mcp-allow"]), None).is_err());
    }
}
