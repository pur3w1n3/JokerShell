//! MCP 服务端 Backend：把外部 AI 客户端的工具调用转成 EventBus 命令 / runtime 快照 /
//! store 操作。与 GUI 共用同一套 store（SQLite + keyring）和 AppRuntime（会话/网格/SFTP），
//! 但作为独立 stdio 进程运行（外部客户端以子进程方式启动 `app.exe --mcp-server`）。
//!
//! 本文件只是薄适配层：工具执行全部在 `mcp_caps` 中复用 Tauri 命令层的 `*_impl`；
//! 授权与审计在 `jsh_mcp::server`。

use std::sync::Arc;

use async_trait::async_trait;
use jsh_core::{DomainError, Result};
use jsh_mcp::server::{Backend, CallContext};
use serde_json::Value;

use crate::{mcp_caps, state::AppState};

pub struct AppBackend {
    state: Arc<AppState>,
}

impl AppBackend {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

#[async_trait]
impl Backend for AppBackend {
    async fn call_tool(&self, tool: &str, args: &Value, ctx: &CallContext) -> Result<Value> {
        // 把 runtime 的活动会话同步到 AppState：命令层（AI / scope 判定）读的是它。
        let active = self.state.runtime.active_session_id().await;
        *self.state.active_sid.lock().unwrap() = active;
        mcp_caps::call(&self.state, tool, args, ctx)
            .await
            .map_err(DomainError::user)
    }
}
