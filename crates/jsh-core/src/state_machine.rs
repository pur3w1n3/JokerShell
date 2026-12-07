use serde::{Deserialize, Serialize};

use crate::error::DomainError;
use crate::Result;

/// 会话状态（见 02 §2.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionState {
    Disconnected,
    Connecting,
    Authenticating,
    Ready,
    Active,
    Suspended,
    Failed,
    Disconnecting,
}

/// 会话事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    Open,
    AuthOk,
    Ready,
    Activate,
    Lost,
    ReconnectOk,
    RetryExhausted,
    Close,
    Closed,
}

impl SessionState {
    /// 纯函数状态迁移；非法迁移返回 Err（release 下由调用方记录并拒绝）。
    pub fn transition(self, event: SessionEvent) -> Result<Self> {
        use SessionEvent as E;
        use SessionState as S;

        let next = match (self, event) {
            (S::Disconnected, E::Open) => S::Connecting,
            (S::Connecting, E::AuthOk) => S::Authenticating,
            (S::Authenticating, E::Ready) => S::Ready,
            (S::Ready, E::Activate) => S::Active,
            // 连接/认证阶段失败也必须进入可重试的 Suspended，
            // 否则会话会永久卡在 Connecting/Authenticating/Ready。
            (S::Connecting | S::Authenticating | S::Ready | S::Active, E::Lost) => S::Suspended,
            (S::Suspended, E::ReconnectOk) => S::Active,
            (S::Suspended | S::Connecting | S::Authenticating | S::Ready, E::RetryExhausted) => {
                S::Failed
            }
            // 任何非终态都应能被关闭，而不是被强制跳过状态机。
            (
                S::Connecting | S::Authenticating | S::Ready | S::Active | S::Suspended | S::Failed,
                E::Close,
            ) => S::Disconnecting,
            (S::Disconnecting, E::Closed) => S::Disconnected,
            _ => {
                return Err(DomainError::user(format!(
                    "非法会话迁移: {self:?} --{event:?}--> ?"
                )))
            }
        };
        Ok(next)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Failed | Self::Disconnected)
    }

    pub fn is_connected(self) -> bool {
        matches!(self, Self::Ready | Self::Active | Self::Suspended)
    }
}

/// 传输状态（见 02 §2.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferState {
    Queued,
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferEvent {
    Schedule,
    Start,
    Pause,
    Resume,
    Complete,
    Fail,
    Cancel,
    Retry,
}

impl TransferState {
    pub fn transition(self, event: TransferEvent) -> Result<Self> {
        use TransferEvent as E;
        use TransferState as S;

        let next = match (self, event) {
            (S::Queued, E::Start) => S::Running,
            (S::Running, E::Pause) => S::Paused,
            (S::Paused, E::Resume) => S::Running,
            (S::Running, E::Complete) => S::Completed,
            (S::Running, E::Fail) => S::Failed,
            (S::Paused, E::Cancel) | (S::Running, E::Cancel) | (S::Queued, E::Cancel) => {
                S::Cancelled
            }
            (S::Failed, E::Retry) => S::Queued,
            _ => {
                return Err(DomainError::user(format!(
                    "非法传输迁移: {self:?} --{event:?}--> ?"
                )))
            }
        };
        Ok(next)
    }

    pub fn is_done(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// SUDO 状态（见 02 §2.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SudoState {
    Disabled,
    PreAuthenticating,
    Enabled,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SudoEvent {
    Enable,
    ProbeOk,
    ProbeFailed,
    Expire,
    Disable,
}

impl SudoState {
    pub fn transition(self, event: SudoEvent) -> Result<Self> {
        use SudoEvent as E;
        use SudoState as S;

        let next = match (self, event) {
            (S::Disabled, E::Enable) => S::PreAuthenticating,
            (S::PreAuthenticating, E::ProbeOk) => S::Enabled,
            (S::PreAuthenticating, E::ProbeFailed) => S::Disabled,
            (S::Enabled, E::Expire) => S::Expired,
            (S::Expired, E::Disable) | (S::Enabled, E::Disable) => S::Disabled,
            _ => {
                return Err(DomainError::user(format!(
                    "非法 SUDO 迁移: {self:?} --{event:?}--> ?"
                )))
            }
        };
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_happy_path() {
        let mut s = SessionState::Disconnected;
        for (ev, expected) in [
            (SessionEvent::Open, SessionState::Connecting),
            (SessionEvent::AuthOk, SessionState::Authenticating),
            (SessionEvent::Ready, SessionState::Ready),
            (SessionEvent::Activate, SessionState::Active),
            (SessionEvent::Lost, SessionState::Suspended),
            (SessionEvent::ReconnectOk, SessionState::Active),
            (SessionEvent::Close, SessionState::Disconnecting),
            (SessionEvent::Closed, SessionState::Disconnected),
        ] {
            s = s.transition(ev).unwrap();
            assert_eq!(s, expected);
        }
    }

    #[test]
    fn session_illegal_transition_is_rejected() {
        let err = SessionState::Disconnected
            .transition(SessionEvent::Ready)
            .unwrap_err();
        assert!(err.to_string().contains("非法会话迁移"));
    }

    #[test]
    fn session_failure_during_connect_can_be_suspended_or_failed() {
        let s = SessionState::Connecting
            .transition(SessionEvent::Lost)
            .unwrap();
        assert_eq!(s, SessionState::Suspended);
        assert_eq!(
            s.transition(SessionEvent::ReconnectOk).unwrap(),
            SessionState::Active
        );
        assert_eq!(
            SessionState::Authenticating
                .transition(SessionEvent::RetryExhausted)
                .unwrap(),
            SessionState::Failed
        );
    }

    #[test]
    fn session_can_close_from_every_non_terminal_state() {
        for s in [
            SessionState::Connecting,
            SessionState::Authenticating,
            SessionState::Ready,
            SessionState::Active,
            SessionState::Suspended,
            SessionState::Failed,
        ] {
            assert_eq!(
                s.transition(SessionEvent::Close).unwrap(),
                SessionState::Disconnecting
            );
        }
    }

    #[test]
    fn transfer_retry_returns_to_queue() {
        let s = TransferState::Running
            .transition(TransferEvent::Fail)
            .unwrap()
            .transition(TransferEvent::Retry)
            .unwrap();
        assert_eq!(s, TransferState::Queued);
    }

    #[test]
    fn sudo_probe_failure_falls_back_without_silent_degrade() {
        let s = SudoState::Disabled
            .transition(SudoEvent::Enable)
            .unwrap()
            .transition(SudoEvent::ProbeFailed)
            .unwrap();
        assert_eq!(s, SudoState::Disabled);
    }
}
