use serde::{Deserialize, Serialize};

/// 领域错误分层（见 02 §11）。每类映射到 UI 的可读提示与恢复动作。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum DomainError {
    #[error("{message}")]
    UserError { message: String },

    #[error("网络错误({kind}): {detail}")]
    NetworkError {
        kind: String,
        detail: String,
        retryable: bool,
    },

    #[error("认证失败: {reason}")]
    AuthError { reason: String },

    #[error("协议错误[{backend}]: {detail}")]
    ProtocolError { backend: String, detail: String },

    #[error("存储错误: {detail}")]
    StorageError { detail: String },

    #[error("操作已取消")]
    Cancelled,
}

impl DomainError {
    pub fn user(msg: impl Into<String>) -> Self {
        Self::UserError {
            message: msg.into(),
        }
    }

    pub fn network(kind: impl Into<String>, detail: impl Into<String>, retryable: bool) -> Self {
        Self::NetworkError {
            kind: kind.into(),
            detail: detail.into(),
            retryable,
        }
    }

    pub fn auth(reason: impl Into<String>) -> Self {
        Self::AuthError {
            reason: reason.into(),
        }
    }

    pub fn protocol(backend: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::ProtocolError {
            backend: backend.into(),
            detail: detail.into(),
        }
    }

    pub fn storage(detail: impl Into<String>) -> Self {
        Self::StorageError {
            detail: detail.into(),
        }
    }

    /// 是否可重试，供 UI 决定展示「重试」按钮。
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::NetworkError { retryable, .. } => *retryable,
            Self::Cancelled => false,
            _ => true,
        }
    }
}

pub type Result<T> = std::result::Result<T, DomainError>;
