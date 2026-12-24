use async_trait::async_trait;

use crate::error::Result;
use crate::ids::SessionId;
use crate::layout::LayoutNode;
use crate::models::{
    BackendHandle, ConnectionProfile, Credential, CredentialRef, FileEntry, FileMeta, InputEvent,
};
use crate::state_machine::SessionState;

#[async_trait]
pub trait Connectable: Send + Sync {
    async fn connect(&mut self, profile: &ConnectionProfile) -> Result<BackendHandle>;
    async fn disconnect(&mut self, handle: BackendHandle) -> Result<()>;
    fn status(&self, handle: BackendHandle) -> SessionState;
}

#[async_trait]
pub trait FileSystem: Send + Sync {
    async fn readdir(&self, path: &str) -> Result<Vec<FileEntry>>;
    async fn stat(&self, path: &str) -> Result<FileMeta>;
    async fn read(&self, path: &str, offset: u64, len: usize) -> Result<Vec<u8>>;
    async fn write(&self, path: &str, offset: u64, data: &[u8]) -> Result<()>;
    async fn mkdir(&self, path: &str) -> Result<()>;
    async fn rename(&self, from: &str, to: &str) -> Result<()>;
    async fn remove(&self, path: &str) -> Result<()>;
    /// 修改文件/目录权限（POSIX 八进制模式，如 `0o755`）。默认不支持，由 SFTP 等协议覆盖实现。
    async fn chmod(&self, _path: &str, _mode: u32) -> Result<()> {
        Err(crate::DomainError::protocol(
            "fs",
            "当前协议不支持修改文件权限",
        ))
    }
}

#[async_trait]
pub trait RdpBackend: Send + Sync {
    async fn connect(&mut self, profile: &ConnectionProfile) -> Result<BackendHandle>;
    fn send_input(&mut self, handle: BackendHandle, ev: InputEvent) -> Result<()>;
    fn set_clipboard(&mut self, handle: BackendHandle, text: &str) -> Result<()>;
    async fn close(&mut self, handle: BackendHandle) -> Result<()>;
}

pub trait CredentialStore: Send + Sync {
    fn get(&self, key: &CredentialRef) -> Result<Credential>;
    fn put(&self, key: &CredentialRef, value: &Credential) -> Result<()>;
    fn delete(&self, key: &CredentialRef) -> Result<()>;
    fn list(&self) -> Result<Vec<CredentialRef>>;
}

pub trait LayoutOps {
    fn split(node: LayoutNode, tab: crate::ids::TabId, dir: crate::layout::Direction)
        -> LayoutNode;
    fn close(node: LayoutNode, tab: crate::ids::TabId) -> Option<LayoutNode>;
    fn serialize(&self) -> String;
    fn deserialize(s: &str) -> Result<LayoutNode>;
}

/// 主题 token 集合（见 06 §5）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ThemeTokens {
    pub background: String,
    pub panel: String,
    pub border: String,
    pub text: String,
    pub text_muted: String,
    pub primary: String,
    pub accent: String,
    pub success: String,
    pub warning: String,
    pub error: String,
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self {
            background: "#1A2230".into(),
            panel: "#232E3F".into(),
            border: "#334159".into(),
            text: "#E6EDF5".into(),
            text_muted: "#9AAAC0".into(),
            primary: "#2F4A6D".into(),
            accent: "#E39A3D".into(),
            success: "#3E9D6E".into(),
            warning: "#D98E34".into(),
            error: "#D4544C".into(),
        }
    }
}

/// 终端配色模型（见 05 §1.3）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TerminalPalette {
    pub background: String,
    pub foreground: String,
    pub normal: [String; 8],
    pub bright: [String; 8],
    pub cursor: String,
    pub selection: String,
    pub osc4_query_support: bool,
}

impl Default for TerminalPalette {
    fn default() -> Self {
        Self {
            background: "#1E2734".into(),
            foreground: "#D7E0EC".into(),
            normal: [
                "#1E2734".into(),
                "#D4544C".into(),
                "#3E9D6E".into(),
                "#D98E34".into(),
                "#4A7FB5".into(),
                "#A06FB5".into(),
                "#4FA8A8".into(),
                "#D7E0EC".into(),
            ],
            bright: [
                "#6B7A90".into(),
                "#F07A70".into(),
                "#6FC79B".into(),
                "#F2B865".into(),
                "#7FB0E0".into(),
                "#C79ADB".into(),
                "#7FD0D0".into(),
                "#FFFFFF".into(),
            ],
            cursor: "#E39A3D".into(),
            selection: "#2F4A6D".into(),
            osc4_query_support: true,
        }
    }
}

/// 窗口显示配置（见 05 §1）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DisplayConfig {
    pub color_depth: crate::models::ColorDepth,
    pub scaling: ScalingMode,
    pub fixed_scale_percent: u16,
    pub theme: ThemeTokens,
    pub terminal_palette: TerminalPalette,
    pub font_family: String,
    pub font_size: u16,
    pub line_height: f32,
    pub low_resource_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ScalingMode {
    Automatic,
    Fixed,
    PerWindow,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            color_depth: crate::models::ColorDepth::Bit24,
            scaling: ScalingMode::Automatic,
            fixed_scale_percent: 100,
            theme: ThemeTokens::default(),
            terminal_palette: TerminalPalette::default(),
            font_family: "Cascadia Mono, Consolas, monospace".into(),
            font_size: 13,
            line_height: 1.2,
            low_resource_mode: false,
        }
    }
}

/// 便于外部在无需完整 session 的情况下查询状态。
pub trait StatusProvider: Send + Sync {
    fn session_status(&self, id: SessionId) -> Option<SessionState>;
}

/// 主机密钥校验端口（见 02 §7：首次信任 + 变更告警防中间人）。
/// 实现负责持久化已知主机指纹：首次记录并信任，重复一致放行，不一致拒绝。
/// 领域层只定义端口，不会接触任何 I/O 或具体加密库。
pub trait HostKeyVerifier: Send + Sync {
    /// 校验 `host:port` 的密钥指纹（通常为 `SHA256:...`）。
    /// - 首次见该主机：记录并返回 `Ok(true)`；
    /// - 已记录且指纹一致：`Ok(true)`；
    /// - 已记录但指纹变化（疑似中间人）：`Ok(false)`。
    fn verify(&self, host: &str, port: u16, fingerprint: &str) -> Result<bool>;
}

/// 进程内 TOFU 校验器：首次信任、同进程内检测变更，不做持久化。
/// 供测试与未提供持久化校验器的降级场景使用（生产应由 keyring/store 层注入持久化实现）。
#[derive(Default)]
pub struct InMemoryHostKeyVerifier {
    known: std::sync::RwLock<std::collections::HashMap<String, String>>,
}

impl HostKeyVerifier for InMemoryHostKeyVerifier {
    fn verify(&self, host: &str, port: u16, fingerprint: &str) -> Result<bool> {
        let key = format!("{host}:{port}");
        let mut known = self
            .known
            .write()
            .map_err(|_| crate::DomainError::storage("主机密钥缓存锁被污染"))?;
        match known.get(&key) {
            None => {
                known.insert(key, fingerprint.to_string());
                Ok(true)
            }
            Some(existing) => Ok(existing == fingerprint),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_key_verifier_tofu_and_change() {
        let v = InMemoryHostKeyVerifier::default();
        assert!(v.verify("host", 22, "SHA256:aaa").unwrap());
        assert!(v.verify("host", 22, "SHA256:aaa").unwrap());
        assert!(!v.verify("host", 22, "SHA256:bbb").unwrap());
        // 不同端口视为不同主机
        assert!(v.verify("host", 2222, "SHA256:bbb").unwrap());
    }
}
