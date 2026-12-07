//! 客户端配置（serde 派生便于 Tauri command 从前端直接传入）。

use serde::{Deserialize, Serialize};

/// FTP / FTPS 连接配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FtpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    /// 显式 TLS（AUTH TLS + PBSZ 0 + PROT P），默认 false。
    pub ftps: bool,
    /// 仅用于测试：信任自签/任意服务器证书。默认 false，生产请勿开启。
    pub tls_accept_invalid_certs: bool,
    /// 登录后进入的初始目录（可选）。
    pub initial_dir: Option<String>,
    /// 单次网络等待的超时秒数，默认 30。
    pub timeout_secs: u64,
}

impl FtpConfig {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            username: username.into(),
            password: password.into(),
            ftps: false,
            tls_accept_invalid_certs: false,
            initial_dir: None,
            timeout_secs: 30,
        }
    }

    /// 启用显式 FTPS。
    pub fn with_ftps(mut self) -> Self {
        self.ftps = true;
        self
    }

    /// 测试用：接受任意服务器证书。
    pub fn with_accept_invalid_certs(mut self) -> Self {
        self.tls_accept_invalid_certs = true;
        self
    }
}

impl Default for FtpConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 21,
            username: String::new(),
            password: String::new(),
            ftps: false,
            tls_accept_invalid_certs: false,
            initial_dir: None,
            timeout_secs: 30,
        }
    }
}
