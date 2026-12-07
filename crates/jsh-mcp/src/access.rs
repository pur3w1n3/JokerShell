//! MCP 资源访问范围：限制 AI 可访问的目标机器与可执行的动作。
//!
//! 外部 AI 客户端（Claude Desktop / Cursor / Cline 等）接入后，仅靠工具风险级别
//! 授权还不够：还应能限定「能连哪台机器」「能调哪些工具」。本模块用
//! [`McpResourceScope`] 把 host 白名单、工具黑白名单与风险上限组合成一道前置闸门。

use serde::{Deserialize, Serialize};

use crate::ToolDescriptor;

/// 轻量 glob 匹配：`*` 匹配任意字符序列（含空串），`?` 匹配单个字符。
/// 用于主机白名单（如 `prod-*`）与工具名匹配（如 `read_*`）。
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    // 最近一个 `*` 在 pattern 中的位置，以及它当前吞到的 text 位置。
    // usize::MAX 作为哨兵表示尚未遇到 `*`。
    let (mut star_pi, mut star_ti) = (usize::MAX, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = pi;
            star_ti = ti;
            pi += 1;
        } else if star_pi != usize::MAX {
            // 回溯：让上一个 `*` 多吞一个字符再重试。
            pi = star_pi + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    // 尾部剩余的 `*` 可以匹配空串。
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// AI 可访问的机器与动作范围。
///
/// - `allowed_hosts`：目标机器白名单，空 = 不限制；支持 `*` 通配（`"*"` 表示全部）。
/// - `allowed_tools`：工具名白名单，空 = 不限制；支持 glob。
/// - `denied_tools`：显式拒绝，优先级高于 `allowed_tools`。
/// - `max_risk`：允许的最高风险级别，默认 `Dangerous`（ReadOnly < Write < Dangerous）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpResourceScope {
    pub allowed_hosts: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub denied_tools: Vec<String>,
    pub max_risk: crate::ToolRisk,
}

impl Default for McpResourceScope {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            allowed_tools: Vec::new(),
            denied_tools: Vec::new(),
            max_risk: crate::ToolRisk::Dangerous,
        }
    }
}

impl McpResourceScope {
    pub fn new() -> Self {
        Self::default()
    }

    /// 综合判定：风险上限、工具黑名单、工具白名单、主机白名单全部满足才放行。
    pub fn permits(&self, host: &str, tool: &ToolDescriptor) -> bool {
        // 风险级别超过上限直接拒绝（ReadOnly < Write < Dangerous）。
        if tool.risk > self.max_risk {
            return false;
        }
        // 显式拒绝优先于一切白名单。
        if self.denied_tools.iter().any(|p| glob_match(p, &tool.name)) {
            return false;
        }
        // 工具白名单（空 = 不限制）。
        if !self.allowed_tools.is_empty()
            && !self.allowed_tools.iter().any(|p| glob_match(p, &tool.name))
        {
            return false;
        }
        // 主机白名单（空 = 不限制）。
        if !self.allowed_hosts.is_empty() && !self.allowed_hosts.iter().any(|p| glob_match(p, host))
        {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolRisk;

    fn tool(name: &str, risk: ToolRisk) -> ToolDescriptor {
        ToolDescriptor {
            name: name.into(),
            description: String::new(),
            risk,
        }
    }

    #[test]
    fn tool_risk_ordering() {
        assert!(ToolRisk::ReadOnly < ToolRisk::Write);
        assert!(ToolRisk::Write < ToolRisk::Dangerous);
        assert_eq!(
            ToolRisk::Dangerous.max(ToolRisk::ReadOnly),
            ToolRisk::Dangerous
        );
    }

    #[test]
    fn empty_scope_permits_everything() {
        let s = McpResourceScope::default();
        assert_eq!(s.max_risk, ToolRisk::Dangerous);
        assert!(s.permits("any-host", &tool("write_terminal", ToolRisk::Dangerous)));
    }

    #[test]
    fn host_whitelist_and_wildcard() {
        let s = McpResourceScope {
            allowed_hosts: vec!["prod-*".into(), "localhost".into()],
            ..Default::default()
        };
        assert!(s.permits("prod-web-01", &tool("read", ToolRisk::ReadOnly)));
        assert!(s.permits("localhost", &tool("read", ToolRisk::ReadOnly)));
        assert!(!s.permits("dev-01", &tool("read", ToolRisk::ReadOnly)));

        let all = McpResourceScope {
            allowed_hosts: vec!["*".into()],
            ..Default::default()
        };
        assert!(all.permits("literally-anything", &tool("read", ToolRisk::ReadOnly)));
    }

    #[test]
    fn tool_allow_deny_and_glob() {
        let s = McpResourceScope {
            allowed_tools: vec!["read_*".into(), "list_*".into()],
            ..Default::default()
        };
        assert!(s.permits("h", &tool("read_terminal", ToolRisk::ReadOnly)));
        assert!(s.permits("h", &tool("list_directory", ToolRisk::ReadOnly)));
        assert!(!s.permits("h", &tool("connect_profile", ToolRisk::Write)));

        // denied_tools 优先于 allowed_tools（后者为 "*" 全放行）。
        let s2 = McpResourceScope {
            allowed_tools: vec!["*".into()],
            denied_tools: vec!["write_terminal".into(), "delete_*".into()],
            ..Default::default()
        };
        assert!(!s2.permits("h", &tool("write_terminal", ToolRisk::Write)));
        assert!(!s2.permits("h", &tool("delete_all", ToolRisk::Dangerous)));
        assert!(s2.permits("h", &tool("read_terminal", ToolRisk::ReadOnly)));
    }

    #[test]
    fn max_risk_limit() {
        let s = McpResourceScope {
            max_risk: ToolRisk::ReadOnly,
            ..Default::default()
        };
        assert!(s.permits("h", &tool("read", ToolRisk::ReadOnly)));
        assert!(!s.permits("h", &tool("write", ToolRisk::Write)));
        assert!(!s.permits("h", &tool("rm", ToolRisk::Dangerous)));

        let s2 = McpResourceScope {
            max_risk: ToolRisk::Write,
            ..Default::default()
        };
        assert!(s2.permits("h", &tool("write", ToolRisk::Write)));
        assert!(!s2.permits("h", &tool("rm", ToolRisk::Dangerous)));
    }

    #[test]
    fn combined_decision() {
        let s = McpResourceScope {
            allowed_hosts: vec!["prod-*".into()],
            allowed_tools: vec!["read_*".into(), "list_*".into(), "connect_profile".into()],
            denied_tools: vec!["list_sessions".into()],
            max_risk: ToolRisk::Write,
        };
        assert!(s.permits("prod-1", &tool("read_terminal", ToolRisk::ReadOnly)));
        assert!(s.permits("prod-1", &tool("connect_profile", ToolRisk::Write)));
        assert!(!s.permits("dev-1", &tool("read_terminal", ToolRisk::ReadOnly)));
        assert!(!s.permits("prod-1", &tool("list_sessions", ToolRisk::ReadOnly)));
        assert!(!s.permits("prod-1", &tool("write_terminal", ToolRisk::Dangerous)));
    }

    #[test]
    fn serde_uses_defaults_for_missing_fields() {
        let s: McpResourceScope = serde_json::from_str("{}").unwrap();
        assert_eq!(s, McpResourceScope::default());

        let s2: McpResourceScope =
            serde_json::from_str(r#"{"allowed_hosts":["h1"],"max_risk":"ReadOnly"}"#).unwrap();
        assert_eq!(s2.allowed_hosts, vec!["h1".to_string()]);
        assert_eq!(s2.max_risk, ToolRisk::ReadOnly);
        assert!(s2.allowed_tools.is_empty());
        assert!(s2.denied_tools.is_empty());
    }
}
