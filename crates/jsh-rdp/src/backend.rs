//! RdpBackend 的具体实现（docs 02 §6.4）：ModernRdpBackend（IronRDP 纯 Rust）与
//! LegacyRdpBackend（老协议兜底，feature `legacy-rdp`）。
//!
//! 说明：现代后端目前完成连接发起 + 安全协商（X.224 / RDP_NEG）真实 wire I/O；
//! 其后的 TLS/CredSSP 认证与图形管道需真实服务器联调，本实现以明确的
//! `ProtocolError` 报错（不静默降级），并在 FrameSink 中给出可扩展接口。

use async_trait::async_trait;
use jsh_core::{
    BackendHandle, ConnectionProfile, DomainError, InputEvent, Protocol, RdpBackend, Result,
};
use tokio::net::TcpStream;

use crate::modern::{negotiate, NegotiationResult};
use crate::{choose_backend, BackendKind, ServerCapabilities};

/// 现代 RDP 后端（IronRDP）。
pub struct ModernRdpBackend {
    stream: Option<TcpStream>,
    negotiation: Option<NegotiationResult>,
    backend: BackendHandle,
}

impl Default for ModernRdpBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ModernRdpBackend {
    pub fn new() -> Self {
        Self {
            stream: None,
            negotiation: None,
            backend: BackendHandle(next_handle()),
        }
    }

    /// 已完成协商的 TCP 流与协商结果（供后续 TLS/CredSSP 阶段使用）。
    pub fn negotiated_stream(&self) -> Option<&TcpStream> {
        self.stream.as_ref()
    }

    pub fn negotiation(&self) -> Option<&NegotiationResult> {
        self.negotiation.as_ref()
    }
}

#[async_trait]
impl RdpBackend for ModernRdpBackend {
    async fn connect(&mut self, profile: &ConnectionProfile) -> Result<BackendHandle> {
        if profile.protocol != Protocol::Rdp {
            return Err(DomainError::protocol("rdp", "连接配置协议不是 RDP"));
        }
        let (stream, negotiation) = negotiate(&profile.host, profile.port).await?;
        self.stream = Some(stream);
        self.negotiation = Some(negotiation);
        Ok(self.backend)
    }

    fn send_input(&mut self, _handle: BackendHandle, _ev: InputEvent) -> Result<()> {
        Err(DomainError::protocol(
            "rdp",
            "图形输入管道需在完成 TLS/CredSSP 认证后启用，当前仅支持连接协商阶段",
        ))
    }

    fn set_clipboard(&mut self, _handle: BackendHandle, _text: &str) -> Result<()> {
        Err(DomainError::protocol("rdp", "剪贴板通道尚未联调"))
    }

    async fn close(&mut self, _handle: BackendHandle) -> Result<()> {
        self.stream.take();
        self.negotiation.take();
        Ok(())
    }
}

/// 老协议兜底后端（FreeRDP helper 进程）。
/// 通过 `legacy-rdp` feature 启用；helper 程序名由 crate 提供，实际进程集成需按目标平台打包。
pub struct LegacyRdpBackend {
    backend: BackendHandle,
}

impl Default for LegacyRdpBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LegacyRdpBackend {
    pub fn new() -> Self {
        Self {
            backend: BackendHandle(next_handle()),
        }
    }

    pub fn handle(&self) -> BackendHandle {
        self.backend
    }

    /// helper 可执行文件名（若无 legacy-rdp feature 则返回占位名）。
    pub fn helper_program(&self) -> &'static str {
        #[cfg(feature = "legacy-rdp")]
        {
            crate::legacy::helper_program()
        }
        #[cfg(not(feature = "legacy-rdp"))]
        {
            if cfg!(windows) {
                "jokershell-freerdp.exe"
            } else {
                "jokershell-freerdp"
            }
        }
    }
}

#[async_trait]
impl RdpBackend for LegacyRdpBackend {
    async fn connect(&mut self, _profile: &ConnectionProfile) -> Result<BackendHandle> {
        // helper 进程的 spawn/stdio 管道需按目标平台打包；此处明确报错，不静默降级。
        Err(DomainError::protocol(
            "rdp-legacy",
            "FreeRDP helper 进程尚未打包，请启用并部署 legacy-rdp helper",
        ))
    }

    fn send_input(&mut self, _handle: BackendHandle, _ev: InputEvent) -> Result<()> {
        Err(DomainError::protocol("rdp-legacy", "helper 未启动"))
    }

    fn set_clipboard(&mut self, _handle: BackendHandle, _text: &str) -> Result<()> {
        Err(DomainError::protocol("rdp-legacy", "helper 未启动"))
    }

    async fn close(&mut self, _handle: BackendHandle) -> Result<()> {
        Ok(())
    }
}

/// 依据后端选择与服务器能力，构造对应的 RdpBackend（盒装 trait 对象）。
pub fn make_backend(
    choice: jsh_core::RdpBackendChoice,
    caps: &ServerCapabilities,
) -> Result<Box<dyn RdpBackend>> {
    match choose_backend(choice, caps)? {
        BackendKind::Modern => Ok(Box::new(ModernRdpBackend::new())),
        BackendKind::Legacy => Ok(Box::new(LegacyRdpBackend::new())),
    }
}

fn next_handle() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_backend_modern_and_legacy() {
        assert!(make_backend(
            jsh_core::RdpBackendChoice::Modern,
            &ServerCapabilities::default()
        )
        .is_ok());
        assert!(make_backend(
            jsh_core::RdpBackendChoice::Legacy,
            &ServerCapabilities::default()
        )
        .is_ok());
    }

    #[test]
    fn modern_rejects_non_rdp_profile_without_network() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let p = ConnectionProfile::new("x", Protocol::Vnc, "127.0.0.1", 5900);
        let mut backend = ModernRdpBackend::new();
        let err = rt.block_on(backend.connect(&p)).unwrap_err();
        assert!(err.to_string().contains("RDP"));
    }
}
