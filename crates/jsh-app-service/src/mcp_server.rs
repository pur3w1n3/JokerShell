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
        // MCP 使用 runtime 内的独立 MCP 默认会话；不要改写 AppState.active_sid
        // （那是操作员 GUI 的活动会话，修改会影响操作员当前标签/范围判定）。
        mcp_caps::call(&self.state, tool, args, ctx)
            .await
            .map_err(DomainError::user)
    }
}
