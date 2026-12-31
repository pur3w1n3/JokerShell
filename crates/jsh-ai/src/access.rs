//! AI 访问与动作限制数据模型（供 app/UI 序列化保存策略）。
//!
//! 空白名单表示"不限制"；`allowed_hosts` 支持 `*` 通配与精确匹配；
//! `require_confirm_for_write` 控制写动作是否需要用户确认。

use serde::{Deserialize, Serialize};

/// AI 可执行的动作。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AiAction {
    /// 读取终端输出
    ReadTerminal,
    /// 向终端输入命令（写动作）
    WriteTerminal,
    /// 列出会话
    ListSessions,
    /// 列出已保存的连接配置（仅主机/名称等元信息）
    ListProfiles,
    /// 列出文件
    FileList,
    /// 读取文件内容
    FileRead,
    /// 调用指定 MCP 工具（写动作：可能对外部系统产生副作用）
    CallTool(String),
}

impl AiAction {
    /// 该动作是否会改变状态（写动作）。写动作在策略开启时须确认。
    pub fn is_write(&self) -> bool {
        matches!(self, AiAction::WriteTerminal | AiAction::CallTool(_))
    }
}

/// AI 访问策略：限制可访问的主机与可执行的动作。
///
/// 序列化为 camelCase（前端契约）；每个字段保留 snake_case 别名，
/// 旧版本写下的配置仍可读入。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AiAccessPolicy {
    /// 主机/IP 白名单，空 = 不限制；支持 `*` 通配与精确匹配（大小写敏感）。
    #[serde(alias = "allowed_hosts")]
    pub allowed_hosts: Vec<String>,
    /// 允许的动作，空 = 不限制。
    #[serde(alias = "allowed_actions")]
    pub allowed_actions: Vec<AiAction>,
    /// 写动作是否需要用户确认，默认 true。
    #[serde(alias = "require_confirm_for_write")]
    pub require_confirm_for_write: bool,
}

impl Default for AiAccessPolicy {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            allowed_actions: Vec::new(),
            require_confirm_for_write: true,
        }
    }
}

impl AiAccessPolicy {
    /// 主机是否在白名单内（空白名单 = 允许所有主机）。
    ///
    /// 同时用原值和去掉端口后的主机名匹配：调用方有的地方传 `host:port`
    /// （会话 endpoint），有的地方只有 `host`（显式 sid），同一个白名单
    /// 条目不能因为端口而两种路径结论不同。
    pub fn allows_host(&self, host: &str) -> bool {
        if self.allowed_hosts.is_empty() {
            return true;
        }
        let bare = without_port(host);
        self.allowed_hosts
            .iter()
            .any(|pattern| glob_match(pattern, host) || glob_match(pattern, bare))
    }

    /// 动作是否被允许（空列表 = 允许所有动作）。
    pub fn allows_action(&self, action: &AiAction) -> bool {
        self.allowed_actions.is_empty() || self.allowed_actions.contains(action)
    }

    /// 该动作是否需要用户确认（仅当策略开启写动作确认且动作是写动作时）。
    pub fn requires_confirmation(&self, action: &AiAction) -> bool {
        self.require_confirm_for_write && action.is_write()
    }
}

/// 去掉 `host:port` 的端口部分，用于主机白名单兼容匹配。
///
/// 只处理明确的 `host:数字端口` 形式：IPv6 必须带方括号（`[::1]:22`）；
/// 裸 IPv6（`fe80::1`）本身含多个冒号，原样返回，绝不截断成 `fe80:`。
fn without_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return match rest.find(']') {
            Some(end) => &rest[..end],
            None => host,
        };
    }
    match host.rsplit_once(':') {
        Some((h, p))
            if !h.is_empty()
                && !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && !h.contains(':') =>
        {
            h
        }
        _ => host,
    }
}

/// 简单 glob 匹配：`*` 匹配任意字符序列（含空），其余字符精确匹配；大小写敏感。
///
/// 采用经典的"星号回溯"双指针算法，支持一个模式中多个 `*`。
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut retry = 0usize;

    while ti < text.len() {
        if pi < pattern.len() && pattern[pi] == text[ti] {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            pi += 1;
            retry = ti;
        } else if let Some(s) = star {
            // 回溯：让上一个 `*` 多吃一个字符。
            retry += 1;
            ti = retry;
            pi = s + 1;
        } else {
            return false;
        }
    }
    // 末尾剩余的 `*` 可以匹配空串。
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_allowlist_allows_everything() {
        let policy = AiAccessPolicy::default();
        assert!(policy.allows_host("any-host.example.com"));
        assert!(policy.allows_host("10.1.2.3"));
        assert!(policy.allows_action(&AiAction::WriteTerminal));
        assert!(policy.allows_action(&AiAction::CallTool("anything".into())));
    }

    #[test]
    fn host_exact_and_wildcard_matching() {
        let policy = AiAccessPolicy {
            allowed_hosts: vec!["server1".into(), "10.0.0.*".into(), "192.*.*.5".into()],
            ..Default::default()
        };
        assert!(policy.allows_host("server1"));
        assert!(policy.allows_host("10.0.0.7"));
        assert!(policy.allows_host("192.168.1.5"));
        assert!(!policy.allows_host("server2"));
        assert!(!policy.allows_host("10.0.1.7"));
        assert!(!policy.allows_host("192.168.1.6"));

        // 单独的全通配符与空串
        let all = AiAccessPolicy {
            allowed_hosts: vec!["*".into()],
            ..Default::default()
        };
        assert!(all.allows_host("whatever-host"));
    }

    #[test]
    fn host_allowlist_matches_with_or_without_port() {
        // 会话 endpoint 是 host:port，显式 sid 路径只有 host：同一模式必须都命中。
        let policy = AiAccessPolicy {
            allowed_hosts: vec!["server1".into()],
            ..Default::default()
        };
        assert!(policy.allows_host("server1"));
        assert!(policy.allows_host("server1:22"));
        // 带端口的模式仍精确匹配 endpoint。
        let with_port = AiAccessPolicy {
            allowed_hosts: vec!["server1:2222".into()],
            ..Default::default()
        };
        assert!(with_port.allows_host("server1:2222"));
        assert!(!with_port.allows_host("server1:22"));
        // 裸 IPv6 不能被当成 host:port 截断。
        let v6 = AiAccessPolicy {
            allowed_hosts: vec!["fe80::1".into()],
            ..Default::default()
        };
        assert!(v6.allows_host("fe80::1"));
        assert_eq!(without_port("fe80::1"), "fe80::1");
        assert_eq!(without_port("[::1]:22"), "::1");
        assert_eq!(without_port("server1:22"), "server1");
    }

    #[test]
    fn host_matching_is_case_sensitive() {
        let policy = AiAccessPolicy {
            allowed_hosts: vec!["ServerA".into()],
            ..Default::default()
        };
        assert!(policy.allows_host("ServerA"));
        assert!(!policy.allows_host("servera"));
    }

    #[test]
    fn action_allowlist() {
        let policy = AiAccessPolicy {
            allowed_actions: vec![AiAction::ReadTerminal, AiAction::FileRead],
            ..Default::default()
        };
        assert!(policy.allows_action(&AiAction::ReadTerminal));
        assert!(policy.allows_action(&AiAction::FileRead));
        assert!(!policy.allows_action(&AiAction::WriteTerminal));
        assert!(!policy.allows_action(&AiAction::ListSessions));
        assert!(!policy.allows_action(&AiAction::ListProfiles));

        // CallTool 精确匹配工具名
        let tools = AiAccessPolicy {
            allowed_actions: vec![AiAction::CallTool("search".into())],
            ..Default::default()
        };
        assert!(tools.allows_action(&AiAction::CallTool("search".into())));
        assert!(!tools.allows_action(&AiAction::CallTool("delete".into())));
    }

    #[test]
    fn write_confirmation_flag() {
        let policy = AiAccessPolicy::default();
        assert!(policy.require_confirm_for_write);
        assert!(policy.requires_confirmation(&AiAction::WriteTerminal));
        assert!(policy.requires_confirmation(&AiAction::CallTool("search".into())));
        assert!(!policy.requires_confirmation(&AiAction::ReadTerminal));
        assert!(!policy.requires_confirmation(&AiAction::FileRead));

        let no_confirm = AiAccessPolicy {
            require_confirm_for_write: false,
            ..Default::default()
        };
        assert!(!no_confirm.requires_confirmation(&AiAction::WriteTerminal));
    }

    #[test]
    fn serde_roundtrip() {
        let policy = AiAccessPolicy {
            allowed_hosts: vec!["host-*".into()],
            allowed_actions: vec![AiAction::ReadTerminal, AiAction::CallTool("deploy".into())],
            require_confirm_for_write: false,
        };
        let json = serde_json::to_string(&policy).unwrap();
        let back: AiAccessPolicy = serde_json::from_str(&json).unwrap();
        assert_eq!(back, policy);
        assert!(json.contains("readTerminal"));
        assert!(json.contains("callTool"));
        let list_profiles = serde_json::to_string(&AiAction::ListProfiles).unwrap();
        assert_eq!(list_profiles, "\"listProfiles\"");
        // 前端按 camelCase 读取；不能序列化成蛇形。
        assert!(json.contains("\"allowedHosts\""), "{json}");
        assert!(json.contains("\"requireConfirmForWrite\""), "{json}");
        // 旧 snake_case 配置仍必须能读入。
        let legacy: AiAccessPolicy = serde_json::from_str(
            r#"{"allowed_hosts":["h"],"allowed_actions":["readTerminal"],"require_confirm_for_write":false}"#,
        )
        .unwrap();
        assert_eq!(legacy.allowed_hosts, vec!["h"]);
        assert!(!legacy.require_confirm_for_write);

        // 缺省字段走 Default（require_confirm_for_write 应为 true）
        let partial: AiAccessPolicy = serde_json::from_str(r#"{"allowed_hosts":[]}"#).unwrap();
        assert!(partial.require_confirm_for_write);
    }
}
