use serde::{Deserialize, Serialize};

use jsh_core::{InputEvent, LayoutNode, ProfileId, SessionId, TabId, TransferId, TransferTask};

/// UI → Core 指令，每条带 request_id 关联响应（见 02 §4）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request<T> {
    pub request_id: u64,
    pub payload: T,
}

impl<T> Request<T> {
    pub fn new(request_id: u64, payload: T) -> Self {
        Self {
            request_id,
            payload,
        }
    }
}

/// AI 多模态图片附件（协议层轻量 DTO，与 `jsh_ai::ImageAttachment` 对应）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiImageAttachment {
    #[serde(alias = "mime_type")]
    pub mime_type: String,
    pub base64: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)] // StartTransfer/FrameUpdated 携带任务与帧数据
pub enum Command {
    OpenSession {
        profile_id: ProfileId,
        tab_id: TabId,
    },
    CloseSession {
        session_id: SessionId,
    },
    WritePty {
        session_id: SessionId,
        data: Vec<u8>,
    },
    ResizePty {
        session_id: SessionId,
        cols: u16,
        rows: u16,
    },
    ListDir {
        session_id: SessionId,
        path: String,
    },
    StartTransfer {
        task: TransferTask,
    },
    CancelTransfer {
        id: TransferId,
    },
    SetLayout {
        root: LayoutNode,
    },
    SendRdpInput {
        session_id: SessionId,
        event: InputEvent,
    },
    /// VNC 输入事件（鼠标/键盘，映射为 RFB PointerEvent/KeyEvent）。
    SendVncInput {
        session_id: SessionId,
        event: InputEvent,
    },
    /// 启动端口转发（L/R/D；见 docs 02 §4）。
    AddForward {
        session_id: SessionId,
        rule: jsh_core::ForwardRule,
    },
    /// 停止端口转发（按规则内嵌 id）。
    RemoveForward {
        session_id: SessionId,
        forward_id: u64,
    },
    /// 远程文件操作（文件面板右键菜单）。
    FileMkdir {
        session_id: SessionId,
        path: String,
    },
    FileRename {
        session_id: SessionId,
        from: String,
        to: String,
    },
    FileRemove {
        session_id: SessionId,
        path: String,
    },
    /// SFTP 提权：以 sudo 重新拉起 sftp-server（WinSCP 式），继承 root 权限。
    /// password 为 None 时使用会话凭证密码。
    EnableSudo {
        session_id: SessionId,
        password: Option<String>,
    },
    AiPrompt {
        text: String,
        context: Option<SessionId>,
        #[serde(default)]
        images: Vec<AiImageAttachment>,
    },
    /// 创建新连接配置（本地优先，凭证仍走 keyring）。
    CreateProfile {
        profile: jsh_core::ConnectionProfile,
    },
    /// 重新连接（从 Suspended/Failed 恢复）。
    Reconnect {
        session_id: SessionId,
    },
    /// 请求当前所有会话状态快照。
    Snapshot,
    /// 探测远端 SUDO / sftp-server 可用性（docs 02 §2.3）。
    ProbeSudo {
        session_id: SessionId,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    SessionStateChanged {
        session_id: SessionId,
        state: jsh_core::SessionState,
    },
    SessionReady {
        session_id: SessionId,
        tab_id: TabId,
    },
    TerminalOutput {
        session_id: SessionId,
        chunk: Vec<u8>,
    },
    ShellCwdChanged {
        session_id: SessionId,
        path: String,
    },
    CommandBlock {
        session_id: SessionId,
        marker: String,
    },
    TransferProgress {
        id: TransferId,
        bytes_done: u64,
        bytes_total: u64,
        state: String,
    },
    DirListing {
        request_id: u64,
        entries: Vec<jsh_core::FileEntry>,
        /// 发起该目录请求的会话（可关联时）。前端优先按它归属，
        /// 避免「事件先于命令返回」时把 FTP/SMB 目录写到活动会话。
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    /// 图形会话（RDP/VNC）帧更新：rgba 按 stride 行距存储（行间含间隙），
    /// 前端按 (left, top, width, height) 合成到画布。
    FrameUpdated {
        session_id: SessionId,
        left: u16,
        top: u16,
        width: u16,
        height: u16,
        stride: u16,
        /// 完整帧缓冲尺寸（变化矩形只是其中一块，前端据此保持画布大小）。
        fb_width: u16,
        fb_height: u16,
        rgba: Vec<u8>,
        /// 帧产生时的 Unix 毫秒时间戳（0 = 未启用诊断），前端据此计算端到端延迟。
        at_ms: u64,
    },
    /// RDP 剪贴板：远端复制的文本需写入本地剪贴板（按 sid 过滤多会话串扰）。
    RdpClipboard {
        session_id: SessionId,
        text: String,
    },
    /// RDP 剪贴板收到文件：文件已落到受限临时目录 `dir`。
    /// `files` = 顶层落地条目（文件或目录，已写回本机剪贴板）；
    /// `copied` = 成功写回本机剪贴板的条目数；`error` 非空表示写回失败。
    RdpFilesReceived {
        session_id: SessionId,
        dir: String,
        #[serde(default)]
        files: Vec<String>,
        copied: u32,
        error: Option<String>,
    },
    /// SSH 认证结果报告（方式 + 身份描述；不含任何敏感信息）。
    AuthReport {
        session_id: SessionId,
        method: String,
        detail: String,
    },
    /// AI 思考/推理过程流式增量。
    AiThinking {
        request_id: u64,
        session_id: Option<SessionId>,
        text: String,
    },
    AiToken {
        request_id: u64,
        /// 发起该请求的会话：前端据此把流式输出归属到正确标签，
        /// 而不是写进当前活动会话（无上下文的请求为 None）。
        session_id: Option<SessionId>,
        token: String,
    },
    /// AI 自动工具调用卡片更新：同一 `call_id` 会随状态变化多次到达
    /// （pending-confirm → running → success/failed/denied/cancelled）。
    AiToolCall {
        request_id: u64,
        session_id: Option<SessionId>,
        call_id: String,
        /// 来源 MCP 服务器 id。
        server: String,
        /// 原始工具名（非命名空间化）。
        tool: String,
        /// 参数摘要（敏感键已脱敏、已截断）。
        args_summary: String,
        /// 风险级别：ReadOnly / Write / Dangerous / Unknown。
        risk: String,
        /// pending-confirm / running / success / failed / denied / cancelled。
        status: String,
        /// 结果摘要（已脱敏截断；展开查看用）。
        result_summary: String,
    },
    /// AI 请求结束（completed / max-rounds / max-calls / cancelled / provider-error）。
    AiDone {
        request_id: u64,
        session_id: Option<SessionId>,
        reason: String,
    },
    ProfileList {
        profiles: Vec<jsh_core::ConnectionProfile>,
    },
    /// 设置已由服务端修改并持久化（例如 MCP `update_settings`）；前端应重新读取并应用主题/终端等设置。
    SettingsChanged,
    Error {
        request_id: u64,
        error: jsh_core::DomainError,
    },
    Info {
        message: String,
    },
    /// SUDO 探测结果（docs 02 §2.3）。
    SudoStateChanged {
        session_id: SessionId,
        state: jsh_core::SudoState,
        detail: String,
    },
    /// 传输进度（结构化，供 UI 消费）。
    ///
    /// `task_id/done/total/state` 为旧字段，保持原样以兼容旧消费者；
    /// 其余字段是统一传输中心新增的元信息（旧前端会忽略未知字段）。
    TransferEvent {
        task_id: jsh_core::TransferId,
        done: u64,
        total: u64,
        state: String,
        #[serde(default)]
        protocol: String,
        #[serde(default)]
        direction: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        speed: u64,
        #[serde(default)]
        eta: Option<u64>,
        #[serde(default)]
        resumable: bool,
        #[serde(default)]
        offset: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_event_serde_roundtrip() {
        let cmd = Request::new(42, Command::Snapshot);
        let json = serde_json::to_string(&cmd).unwrap();
        let back: Request<Command> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cmd);

        let ev = Event::Info {
            message: "连上啦！".into(),
        };
        let json = serde_json::to_string(&ev).unwrap();
        let back: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ev);
    }
}
