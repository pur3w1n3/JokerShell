//! RDP 客户端：IronRDP 全栈（协商/TLS/CredSSP NLA/会话解码/输入）+ 老协议兜底后端。
//! `client` 模块是完整可用路径；`modern`/`backend` 保留协商与后端选择逻辑。

pub mod backend;
pub mod client;
pub(crate) mod clipboard;
pub mod gfx;
pub mod modern;
pub mod options;
pub mod rdpdr;

pub use backend::{make_backend, LegacyRdpBackend, ModernRdpBackend};
pub use client::{run_client, run_client_with_options, RdpEvent, RdpInput, RdpSecret};
pub use clipboard::set_default_drop_dir;
pub use options::{
    RdpCancelToken, RdpClipboardOptions, RdpConnectOptions, RdpTlsCertPolicy, RdpTlsMinVersion,
    ENV_ALLOW_INSECURE_TLS, ENV_ALLOW_REMOTE_CLIPBOARD_FILES, ENV_ALLOW_STANDARD_SECURITY,
    ENV_CLIPBOARD_MAX_BATCHES, ENV_CLIPBOARD_MAX_TOTAL_BYTES, ENV_CLIPBOARD_QUOTA_WINDOW_SECS,
    ENV_TLS_MIN, PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES,
    PROFILE_OPTION_ALLOW_STANDARD_SECURITY, PROFILE_OPTION_CLIPBOARD_MAX_BATCHES,
    PROFILE_OPTION_CLIPBOARD_MAX_TOTAL_BYTES, PROFILE_OPTION_REACTIVATION_TIMEOUT_SECS,
    PROFILE_OPTION_TLS_CERT_POLICY, PROFILE_OPTION_TLS_MIN,
};

pub use modern::{
    build_connection_request, negotiate, parse_connection_confirm, NegotiatedSecurity,
    NegotiationResult,
};

use jsh_core::{DomainError, ProtocolOptions, RdpBackendChoice, Result};

/// RDP 后端标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Modern, // IronRDP 纯 Rust
    Legacy, // FreeRDP 老协议兜底
}

/// 探测到的服务器能力（简化模型，供后端选择）。
#[derive(Debug, Clone, Default)]
pub struct ServerCapabilities {
    /// 是否只支持 standard RDP security（老协议）。
    pub standard_security_only: bool,
    /// 是否仅支持 slow-path。
    pub slow_path_only: bool,
    /// 是否为旧系统（XP/2003）。
    pub legacy_os: bool,
}

impl ServerCapabilities {
    pub fn needs_legacy(&self) -> bool {
        self.standard_security_only || self.slow_path_only || self.legacy_os
    }
}

/// 根据用户配置与服务器能力选择后端。
/// - Auto: 探测到老协议特征 → Legacy，否则 Modern
/// - Modern/Legacy: 尊重显式选择，但若 Modern 无法满足老协议则报错（禁止静默降级）
pub fn choose_backend(option: RdpBackendChoice, caps: &ServerCapabilities) -> Result<BackendKind> {
    match option {
        RdpBackendChoice::Auto => {
            if caps.needs_legacy() {
                Ok(BackendKind::Legacy)
            } else {
                Ok(BackendKind::Modern)
            }
        }
        RdpBackendChoice::Modern => {
            if caps.standard_security_only || caps.slow_path_only {
                Err(DomainError::protocol(
                    "rdp",
                    "所选现代后端不支持老协议安全层/慢速路径，请切换为 legacy 后端或 Auto",
                ))
            } else {
                Ok(BackendKind::Modern)
            }
        }
        RdpBackendChoice::Legacy => Ok(BackendKind::Legacy),
    }
}

/// 从 ProtocolOptions 读取 RDP 后端偏好。
pub fn backend_from_options(options: &ProtocolOptions) -> BackendKindResult {
    backend_from_choice(options.rdp_backend)
}

pub type BackendKindResult = Result<BackendKind>;

fn backend_from_choice(choice: RdpBackendChoice) -> BackendKindResult {
    // 无探测信息时按偏好返回；Auto 默认走 Modern（无老协议证据）。
    match choice {
        RdpBackendChoice::Legacy => Ok(BackendKind::Legacy),
        RdpBackendChoice::Modern | RdpBackendChoice::Auto => Ok(BackendKind::Modern),
    }
}

#[cfg(feature = "legacy-rdp")]
pub mod legacy {
    //! 老协议后端（FreeRDP）占位：实际通过独立 helper 进程集成。
    /// 返回 helper 可执行文件名，供上层 spawn。
    pub fn helper_program() -> &'static str {
        if cfg!(windows) {
            "jokershell-freerdp.exe"
        } else {
            "jokershell-freerdp"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_selects_legacy_for_old_server() {
        let caps = ServerCapabilities {
            standard_security_only: true,
            ..Default::default()
        };
        assert_eq!(
            choose_backend(RdpBackendChoice::Auto, &caps).unwrap(),
            BackendKind::Legacy
        );
    }

    #[test]
    fn auto_selects_modern_for_modern_server() {
        let caps = ServerCapabilities::default();
        assert_eq!(
            choose_backend(RdpBackendChoice::Auto, &caps).unwrap(),
            BackendKind::Modern
        );
    }

    #[test]
    fn modern_rejects_old_security_loudly() {
        let caps = ServerCapabilities {
            slow_path_only: true,
            ..Default::default()
        };
        let err = choose_backend(RdpBackendChoice::Modern, &caps).unwrap_err();
        assert!(err.to_string().contains("legacy"));
    }

    #[test]
    fn explicit_legacy_always_allowed() {
        let caps = ServerCapabilities {
            legacy_os: true,
            ..Default::default()
        };
        assert_eq!(
            choose_backend(RdpBackendChoice::Legacy, &caps).unwrap(),
            BackendKind::Legacy
        );
    }

    #[test]
    fn options_auto_defaults_modern() {
        let opts = ProtocolOptions::default();
        assert_eq!(backend_from_options(&opts).unwrap(), BackendKind::Modern);
    }
}

#[cfg(test)]
#[cfg(feature = "legacy-rdp")]
mod legacy_tests {
    use super::legacy::helper_program;
    #[test]
    fn helper_name() {
        assert!(helper_program().contains("freerdp"));
    }
}
