//! JokerShell 领域层：纯逻辑模型、状态机与端口 trait。
//! 本 crate 不依赖任何 UI 框架或具体 I/O 库，可独立单测。

pub mod error;
pub mod ids;
pub mod layout;
pub mod models;
pub mod state_machine;
pub mod traits;

pub use error::{DomainError, Result};
pub use ids::{GroupId, ProfileId, SessionId, TabId, TransferId};
pub use layout::{Direction, LayoutNode};
pub use models::*;
pub use state_machine::{
    SessionEvent, SessionState, SudoEvent, SudoState, TransferEvent, TransferState,
};
pub use traits::{
    Connectable, CredentialStore, DisplayConfig, FileSystem, HostKeyVerifier,
    InMemoryHostKeyVerifier, LayoutOps, RdpBackend, ScalingMode, StatusProvider, ThemeTokens,
};
