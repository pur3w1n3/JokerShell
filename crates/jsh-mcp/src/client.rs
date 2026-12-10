//! MCP 客户端连接：基于官方 Rust SDK（rmcp）的 stdio 传输。
//! 启动子进程 → 初始化握手 → 列工具 / 调工具（调用经 ToolPolicy 授权 + 审计）。

use std::collections::HashMap;

use jsh_core::{DomainError, Result};
use rmcp::model::{CallToolRequestParam, GetPromptRequestParam, ReadResourceRequestParam};
use rmcp::service::{RunningService, ServiceExt};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use rmcp::RoleClient;
use tokio::process::Command;
use tracing::info;

/// 工具信息（给 UI 列表 / AI 工具声明用；风险级别由调用方按 ToolPolicy 评估）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    /// 参数的 JSON Schema（MCP `inputSchema`）；缺失时为空对象。
    #[serde(default)]
    pub input_schema: serde_json::Value,
}

/// 一个已连接的 MCP server（stdio 子进程）。
pub struct McpConnection {
    service: RunningService<RoleClient, ()>,
    pub server_info: String,
}

impl McpConnection {
    /// 启动子进程并完成 MCP 初始化握手。
    pub async fn connect(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
    ) -> Result<Self> {
        let cmd = Command::new(command).configure(|c| {
            c.args(args);
            for (k, v) in env {
                c.env(k, v);
            }
            #[cfg(windows)]
            {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                c.creation_flags(CREATE_NO_WINDOW);
            }
        });
        let transport = TokioChildProcess::new(cmd)
            .map_err(|e| DomainError::protocol("mcp", format!("启动 MCP 进程失败: {e}")))?;
        let service = ()
            .serve(transport)
            .await
            .map_err(|e| DomainError::protocol("mcp", format!("MCP 初始化握手失败: {e}")))?;
        let info = service
            .peer_info()
            .ok_or_else(|| DomainError::protocol("mcp", "初始化完成但缺少服务器信息"))?;
        let server_info = format!("{} {}", info.server_info.name, info.server_info.version);
        info!("MCP 已连接: {command} ({server_info})");
        Ok(Self {
            service,
            server_info,
        })
    }

    /// 列出服务器提供的工具。
    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>> {
        let result = self
            .service
            .list_tools(Default::default())
            .await
            .map_err(|e| DomainError::protocol("mcp", format!("列工具失败: {e}")))?;
        Ok(result
            .tools
            .into_iter()
            .map(|t| ToolInfo {
                name: t.name.to_string(),
                description: t
                    .description
                    .as_ref()
                    .map(|d| d.to_string())
                    .unwrap_or_default(),
                input_schema: serde_json::Value::Object((*t.input_schema).clone()),
            })
            .collect())
    }

    /// 将工具返回的文本与 `isError` 标志转换为调用结果。
    /// `isError=true` 必须无条件上报：旧实现仅在有文本 content 时返回 Err，
    /// 无文本或仅含非文本内容（如图片）的工具错误会被静默吞成 `Ok("")`。
    fn finish_tool_call(name: &str, is_error: bool, text: &str) -> Result<String> {
        if is_error {
            let detail = if text.trim().is_empty() {
                format!("工具 {name} 执行失败（未返回错误详情）")
            } else {
                text.trim_end().to_string()
            };
            return Err(DomainError::protocol("mcp", detail));
        }
        Ok(text.trim_end().to_string())
    }

    /// 调用工具（授权与审计由调用方在 ToolPolicy 层完成），返回文本结果。
    pub async fn call_tool(&self, name: &str, arguments: serde_json::Value) -> Result<String> {
        let result = self
            .service
            .call_tool(CallToolRequestParam {
                name: name.to_string().into(),
                arguments: arguments.as_object().cloned(),
            })
            .await
            .map_err(|e| DomainError::protocol("mcp", format!("调用工具 {name} 失败: {e}")))?;
        let mut out = String::new();
        for content in &result.content {
            if let rmcp::model::RawContent::Text(t) = &content.raw {
                out.push_str(t.text.trim());
                out.push('\n');
            }
        }
        Self::finish_tool_call(name, result.is_error.unwrap_or(false), &out)
    }

    /// 读取资源（可选能力）。
    pub async fn read_resource(&self, uri: &str) -> Result<String> {
        let res = self
            .service
            .read_resource(ReadResourceRequestParam { uri: uri.into() })
            .await
            .map_err(|e| DomainError::protocol("mcp", format!("读取资源失败: {e}")))?;
        let mut out = String::new();
        for content in &res.contents {
            if let rmcp::model::ResourceContents::TextResourceContents { text, .. } = content {
                out.push_str(text);
            }
        }
        Ok(out)
    }

    /// 读取提示词模板（可选能力）。
    #[allow(dead_code)]
    pub async fn get_prompt(&self, name: &str) -> Result<String> {
        let res = self
            .service
            .get_prompt(GetPromptRequestParam {
                name: name.into(),
                arguments: None,
            })
            .await
            .map_err(|e| DomainError::protocol("mcp", format!("读取提示词失败: {e}")))?;
        let mut out = String::new();
        for msg in &res.messages {
            if let rmcp::model::PromptMessageContent::Text { text } = &msg.content {
                out.push_str(&format!("[{:?}] {text}\n", msg.role));
            }
        }
        Ok(out)
    }

    /// 关闭连接（终止子进程）。
    pub async fn shutdown(self) -> Result<()> {
        self.service
            .cancel()
            .await
            .map(|_| ())
            .map_err(|e| DomainError::protocol("mcp", format!("关闭 MCP 失败: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_error_without_text_is_not_swallowed() {
        let err = McpConnection::finish_tool_call("foo", true, "").unwrap_err();
        assert!(err.to_string().contains("foo"), "错误信息应含工具名: {err}");
    }

    #[test]
    fn tool_error_with_text_keeps_detail() {
        let err = McpConnection::finish_tool_call("foo", true, "boom\n").unwrap_err();
        assert!(
            err.to_string().contains("boom"),
            "应保留原始错误详情: {err}"
        );
    }

    #[test]
    fn tool_success_returns_trimmed_text() {
        // 与生产逻辑一致：仅去除尾部空白（单个 content 的 trim 已在调用处完成）。
        let out = McpConnection::finish_tool_call("foo", false, "hello \n").unwrap();
        assert_eq!(out, "hello");
    }
}
