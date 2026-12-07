//! 端口转发：本地(L)/远程(R)/动态(D/SOCKS5) 三种 Forwarder。

pub mod forwarder;
pub mod socks5;

pub use forwarder::{Forwarder, ForwarderHandle};

use std::collections::HashMap;

use jsh_core::{DomainError, ForwardKind, ForwardRule, Result, SessionId};
use tokio::sync::RwLock;
use tracing::info;

pub use socks5::{connect_success_response, greeting_response, parse_connect_request, SocksTarget};

/// 转发规则运行时状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardState {
    Listening,
    Active(u32),
    Error(String),
    Stopped,
}

/// 转发规则管理器：跟踪规则与状态，实际 channel 操作由协议层驱动。
pub struct ForwardManager {
    rules: RwLock<HashMap<u64, (ForwardRule, ForwardState)>>,
    next_id: u64,
}

impl Default for ForwardManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ForwardManager {
    pub fn new() -> Self {
        Self {
            rules: RwLock::new(HashMap::new()),
            next_id: 1,
        }
    }

    /// 添加规则并返回其 ID。校验 listen/target 非空。
    pub async fn add(&mut self, rule: ForwardRule) -> Result<u64> {
        if rule.listen.trim().is_empty() || rule.target.trim().is_empty() {
            return Err(DomainError::user("监听地址与目标地址不能为空"));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.rules
            .write()
            .await
            .insert(id, (rule, ForwardState::Listening));
        info!("新增转发规则 #{id}");
        Ok(id)
    }

    pub async fn set_state(&self, id: u64, state: ForwardState) -> Result<()> {
        let mut rules = self.rules.write().await;
        let entry = rules
            .get_mut(&id)
            .ok_or_else(|| DomainError::user("规则不存在"))?;
        entry.1 = state;
        Ok(())
    }

    pub async fn remove(&self, id: u64) -> Result<()> {
        self.rules.write().await.remove(&id);
        Ok(())
    }

    pub async fn list(&self) -> Vec<(u64, ForwardRule, ForwardState)> {
        self.rules
            .read()
            .await
            .iter()
            .map(|(id, (r, s))| (*id, r.clone(), s.clone()))
            .collect()
    }

    pub async fn by_session(&self, sid: SessionId) -> Vec<u64> {
        self.rules
            .read()
            .await
            .iter()
            .filter(|(_, (r, _))| r.session_id == sid)
            .map(|(id, _)| *id)
            .collect()
    }
}

/// 三种转发类型的展示名（供 UI 使用）。
pub fn kind_label(kind: ForwardKind) -> &'static str {
    match kind {
        ForwardKind::Local => "本地转发",
        ForwardKind::Remote => "远程转发",
        ForwardKind::Dynamic => "动态转发 (SOCKS5)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(kind: ForwardKind) -> ForwardRule {
        ForwardRule {
            kind,
            listen: "127.0.0.1:8080".into(),
            target: "10.0.0.5:80".into(),
            session_id: SessionId(1),
            auto_reconnect: true,
        }
    }

    #[tokio::test]
    async fn add_remove_and_query() {
        let mut mgr = ForwardManager::new();
        let id = mgr.add(rule(ForwardKind::Local)).await.unwrap();
        assert_eq!(mgr.list().await.len(), 1);
        mgr.set_state(id, ForwardState::Active(2)).await.unwrap();
        let list = mgr.list().await;
        assert_eq!(list[0].2, ForwardState::Active(2));
        assert_eq!(mgr.by_session(SessionId(1)).await.len(), 1);
        mgr.remove(id).await.unwrap();
        assert!(mgr.list().await.is_empty());
    }

    #[tokio::test]
    async fn reject_empty_rule() {
        let mut mgr = ForwardManager::new();
        let mut r = rule(ForwardKind::Dynamic);
        r.listen = String::new();
        assert!(mgr.add(r).await.is_err());
    }

    #[test]
    fn labels() {
        assert!(kind_label(ForwardKind::Dynamic).contains("SOCKS5"));
    }
}
