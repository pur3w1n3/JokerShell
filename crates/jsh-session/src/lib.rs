//! L3 应用编排层：会话管理器、标签管理、布局编排。
//! 这里不执行具体 I/O，只负责状态与生命周期。

use dashmap::DashMap;
use parking_lot::RwLock;

use jsh_core::{
    DomainError, LayoutNode, ProfileId, Result, Session, SessionEvent, SessionId, SessionState,
    Tab, TabId, TabKind,
};

#[derive(Debug, Clone)]
pub struct SessionHandleInfo {
    pub session: Session,
    pub profile_id: ProfileId,
}

pub struct SessionManager {
    sessions: DashMap<SessionId, SessionHandleInfo>,
    tabs: DashMap<TabId, Tab>,
    layout: RwLock<LayoutNode>,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            sessions: DashMap::new(),
            tabs: DashMap::new(),
            layout: RwLock::new(LayoutNode::leaf(TabId::next())),
        }
    }

    /// 注册一个标签并返回其 ID。
    pub fn add_tab(&self, tab: Tab) -> TabId {
        let id = tab.id;
        self.tabs.insert(id, tab);
        id
    }

    pub fn tab(&self, id: TabId) -> Option<Tab> {
        self.tabs.get(&id).map(|t| t.clone())
    }

    /// 发起连接（自动确保标签存在）：连接发起方通常只有一个临时 TabId，
    /// 并未经过 add_tab 注册。这里按需补建标签，避免「目标标签不存在」错误。
    pub fn begin_connect_with_tab(
        &self,
        profile_id: ProfileId,
        tab_id: TabId,
        title: impl Into<String>,
        kind: TabKind,
    ) -> Result<SessionId> {
        self.begin_connect_with_tab_and_session(profile_id, tab_id, None, title, kind)
    }

    /// 与 [`begin_connect_with_tab`] 相同，但允许指定会话 id。
    /// 原地重连复用旧 [`SessionId`]，前端的标签、终端缓冲与分屏引用都不会失效；
    /// 调用方必须先关闭同 id 的旧会话（否则 id 冲突直接报错），失败后可再次重试。
    pub fn begin_connect_with_tab_and_session(
        &self,
        profile_id: ProfileId,
        tab_id: TabId,
        session_id: Option<SessionId>,
        title: impl Into<String>,
        kind: TabKind,
    ) -> Result<SessionId> {
        if !self.tabs.contains_key(&tab_id) {
            self.tabs.insert(
                tab_id,
                Tab {
                    id: tab_id,
                    kind,
                    title: title.into(),
                    session_id: None,
                    dirty: false,
                },
            );
        }
        self.begin_connect_with_id(profile_id, tab_id, session_id)
    }

    /// 创建一个处于 Connecting 状态的会话骨架（实际连接由 jsh-ssh 等执行）。
    /// 要求 tab 已通过 add_tab 注册；UI/MCP 入口请使用 begin_connect_with_tab。
    pub fn begin_connect(&self, profile_id: ProfileId, tab_id: TabId) -> Result<SessionId> {
        self.begin_connect_with_id(profile_id, tab_id, None)
    }

    /// 连接骨架的实际实现：`reuse` 为空时分配新 id，否则复用调用方指定的 id。
    fn begin_connect_with_id(
        &self,
        profile_id: ProfileId,
        tab_id: TabId,
        reuse: Option<SessionId>,
    ) -> Result<SessionId> {
        if !self.tabs.contains_key(&tab_id) {
            return Err(DomainError::user("目标标签不存在"));
        }
        let id = match reuse {
            // 复用 id 前必须确认旧会话已彻底移除，避免覆盖仍在运行的会话。
            Some(id) if !self.sessions.contains_key(&id) => id,
            Some(id) => {
                return Err(DomainError::user(format!(
                    "会话 {id} 仍在使用，无法原地重连"
                )))
            }
            None => SessionId::next(),
        };
        let session = Session {
            id,
            profile_id,
            state: SessionState::Connecting,
            tab_id,
            backend: None,
            started_at: chrono::Utc::now(),
            last_error: None,
        };
        self.sessions.insert(
            id,
            SessionHandleInfo {
                session,
                profile_id,
            },
        );
        if let Some(mut tab) = self.tabs.get_mut(&tab_id) {
            tab.session_id = Some(id);
        }
        Ok(id)
    }

    /// 用状态机推进会话状态；返回推进后的状态。
    pub fn drive(&self, id: SessionId, event: SessionEvent) -> Result<SessionState> {
        let mut entry = self
            .sessions
            .get_mut(&id)
            .ok_or_else(|| DomainError::user(format!("会话 {id} 不存在")))?;
        let next = entry.session.state.transition(event)?;
        entry.session.state = next;
        Ok(next)
    }

    pub fn fail(&self, id: SessionId, reason: String) {
        if let Some(mut entry) = self.sessions.get_mut(&id) {
            entry.session.last_error = Some(reason);
            // Lost 现在覆盖 Connecting/Authenticating/Ready/Active，
            // 失败会话进入可重试的 Suspended；重复失败（已 Suspended）或
            // 其它无法迁移的状态落到 Failed，绝不允许停留在 Connecting。
            match entry.session.state {
                SessionState::Disconnected | SessionState::Disconnecting | SessionState::Failed => {
                }
                _ => {
                    entry.session.state = entry
                        .session
                        .state
                        .transition(SessionEvent::Lost)
                        .unwrap_or(SessionState::Failed);
                }
            }
        }
    }

    pub fn close(&self, id: SessionId) -> Result<()> {
        let mut entry = self
            .sessions
            .get_mut(&id)
            .ok_or_else(|| DomainError::user(format!("会话 {id} 不存在")))?;
        entry.session.state = match entry.session.state.transition(SessionEvent::Close) {
            Ok(s) => s,
            Err(_) => SessionState::Disconnecting,
        };
        let _ = entry.session.state.transition(SessionEvent::Closed);
        drop(entry);
        if let Some(info) = self.sessions.remove(&id) {
            // DashMap::remove 返回 (K, V)，故 .1 才是 SessionHandleInfo。
            // 只有标签仍指向被关闭的会话时才清空：原地重连会先建新会话再关旧会话，
            // 标签此时已指向新会话，不能被旧会话的关闭误清。
            if let Some(mut tab) = self.tabs.get_mut(&info.1.session.tab_id) {
                if tab.session_id == Some(id) {
                    tab.session_id = None;
                }
            }
        }
        Ok(())
    }

    pub fn status(&self, id: SessionId) -> Option<SessionState> {
        self.sessions.get(&id).map(|e| e.session.state)
    }

    /// 会话所属的连接 id（关闭/清理路径需要读取 per-profile 选项）。
    pub fn profile_id(&self, id: SessionId) -> Option<ProfileId> {
        self.sessions.get(&id).map(|e| e.profile_id)
    }

    pub fn sessions(&self) -> Vec<Session> {
        self.sessions.iter().map(|e| e.session.clone()).collect()
    }

    pub fn set_layout(&self, root: LayoutNode) {
        *self.layout.write() = root;
    }

    pub fn layout(&self) -> LayoutNode {
        self.layout.read().clone()
    }

    pub fn insert_layout_tab(
        &self,
        anchor: TabId,
        new_tab: TabId,
        dir: jsh_core::Direction,
    ) -> Result<()> {
        let next = self.layout().insert_next_to(anchor, new_tab, dir)?;
        self.set_layout(next);
        Ok(())
    }

    /// 关闭标签并收缩布局；若布局被折叠为空（close_tab 返回 None），
    /// 补建一个已注册进 tabs 的欢迎页叶子，避免布局指向已删除的 TabId。
    pub fn close_layout_tab(&self, tab: TabId) -> Result<()> {
        let collapsed = self.layout().close_tab(tab)?;
        self.tabs.remove(&tab);
        self.remove_sessions_for_tab(tab);
        match collapsed {
            Some(next) => self.set_layout(next),
            None => {
                let welcome = Tab::new(TabKind::Welcome, "欢迎");
                let id = welcome.id;
                self.tabs.insert(id, welcome);
                self.set_layout(LayoutNode::leaf(id));
            }
        }
        Ok(())
    }

    /// 清理关联会话，避免残留 session 指向已被删除的标签。
    fn remove_sessions_for_tab(&self, tab: TabId) {
        let ids: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|e| e.session.tab_id == tab)
            .map(|e| *e.key())
            .collect();
        for id in ids {
            let _ = self.close(id);
        }
    }

    pub fn count(&self) -> usize {
        self.sessions.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsh_core::TabKind;

    #[test]
    fn session_lifecycle() {
        let mgr = SessionManager::new();
        let tab = mgr.add_tab(Tab::new(TabKind::Terminal, "shell"));
        let sid = mgr.begin_connect(ProfileId(1), tab).unwrap();
        assert_eq!(mgr.status(sid), Some(SessionState::Connecting));
        assert_eq!(
            mgr.drive(sid, SessionEvent::AuthOk).unwrap(),
            SessionState::Authenticating
        );
        assert_eq!(
            mgr.drive(sid, SessionEvent::Ready).unwrap(),
            SessionState::Ready
        );
        assert_eq!(
            mgr.drive(sid, SessionEvent::Activate).unwrap(),
            SessionState::Active
        );
        mgr.close(sid).unwrap();
        assert_eq!(mgr.status(sid), None);
        assert_eq!(mgr.count(), 0);
    }

    #[test]
    fn fail_from_connecting_is_recoverable_then_fails_permanently() {
        let mgr = SessionManager::new();
        let tab = mgr.add_tab(Tab::new(TabKind::Terminal, "shell"));
        let sid = mgr.begin_connect(ProfileId(1), tab).unwrap();
        assert_eq!(mgr.status(sid), Some(SessionState::Connecting));

        mgr.fail(sid, "connection refused".into());
        assert_eq!(mgr.status(sid), Some(SessionState::Suspended));
        assert_eq!(
            mgr.drive(sid, SessionEvent::ReconnectOk).unwrap(),
            SessionState::Active
        );

        mgr.fail(sid, "link lost".into());
        assert_eq!(mgr.status(sid), Some(SessionState::Suspended));
        // 已 Suspended 再次失败 → Failed，不再无限停留在可重试状态。
        mgr.fail(sid, "retry exhausted".into());
        assert_eq!(mgr.status(sid), Some(SessionState::Failed));
    }

    #[test]
    fn close_layout_tab_last_tab_registers_replacement() {
        let mgr = SessionManager::new();
        let tab = mgr.add_tab(Tab::new(TabKind::Welcome, "welcome"));
        mgr.set_layout(LayoutNode::leaf(tab));
        let sid = mgr.begin_connect(ProfileId(1), tab).unwrap();

        mgr.close_layout_tab(tab).unwrap();

        assert!(mgr.tab(tab).is_none());
        assert_eq!(mgr.status(sid), None); // 关联 session 被清理
        match mgr.layout() {
            LayoutNode::Leaf { tab_id } => {
                assert_ne!(tab_id, tab);
                assert_eq!(mgr.tab(tab_id).unwrap().kind, TabKind::Welcome);
            }
            _ => panic!("期望叶子布局"),
        }
    }

    #[test]
    fn begin_connect_rejects_unknown_tab() {
        let mgr = SessionManager::new();
        assert!(mgr.begin_connect(ProfileId(1), TabId(999)).is_err());
    }

    /// 原地重连：关闭旧会话后可在同一标签上复用同一 SessionId。
    #[test]
    fn reuse_session_id_after_close() {
        let mgr = SessionManager::new();
        let tab = mgr.add_tab(Tab::new(TabKind::Terminal, "shell"));
        let sid = mgr
            .begin_connect_with_tab(ProfileId(1), tab, "shell", TabKind::Terminal)
            .unwrap();
        mgr.close(sid).unwrap();
        assert_eq!(mgr.status(sid), None);

        let reused = mgr
            .begin_connect_with_tab_and_session(
                ProfileId(1),
                tab,
                Some(sid),
                "shell",
                TabKind::Terminal,
            )
            .unwrap();
        assert_eq!(reused, sid, "重连必须复用同一会话 id");
        assert!(mgr.status(sid).is_some());
        // id 仍在使用时不允许再次复用。
        assert!(mgr
            .begin_connect_with_tab_and_session(
                ProfileId(1),
                tab,
                Some(sid),
                "shell",
                TabKind::Terminal,
            )
            .is_err());
    }

    /// 先建新会话再关旧会话（原地重连的另一种顺序）不能把标签指向清空。
    #[test]
    fn closing_old_session_keeps_tab_pointing_to_new() {
        let mgr = SessionManager::new();
        let tab = mgr.add_tab(Tab::new(TabKind::Terminal, "shell"));
        let old = mgr
            .begin_connect_with_tab(ProfileId(1), tab, "shell", TabKind::Terminal)
            .unwrap();
        let new = mgr
            .begin_connect_with_tab_and_session(ProfileId(1), tab, None, "shell", TabKind::Terminal)
            .unwrap();
        assert_ne!(old, new);
        mgr.close(old).unwrap();
        assert_eq!(
            mgr.tab(tab).unwrap().session_id,
            Some(new),
            "关闭旧会话不应清空已指向新会话的标签"
        );
    }
}
