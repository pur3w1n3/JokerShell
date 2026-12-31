//! 客户端配置（serde 派生便于 Tauri command 从前端直接传入）。

use serde::{Deserialize, Serialize};

/// 目录列表（LIST/MLSD）响应数据默认上限：128 MiB。
/// 足够容纳数十万条目的大型目录，同时保留对恶意/失控服务端的 DoS 保护。
pub const DEFAULT_MAX_LISTING_BYTES: u64 = 128 * 1024 * 1024;
/// 内存型下载（`read_file` / `read_file_stream` / `read_file_resume`）默认上限：512 MiB。
/// 大文件请使用直接落盘的流式接口 `download_file_streaming`（不受此限制）。
pub const DEFAULT_MAX_INMEMORY_TRANSFER_BYTES: u64 = 512 * 1024 * 1024;

fn default_max_listing_bytes() -> u64 {
    DEFAULT_MAX_LISTING_BYTES
}

fn default_max_inmemory_transfer_bytes() -> u64 {
    DEFAULT_MAX_INMEMORY_TRANSFER_BYTES
}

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
    /// 单次目录列表（LIST/MLSD）允许的最大字节数，默认 [`DEFAULT_MAX_LISTING_BYTES`]。
    #[serde(default = "default_max_listing_bytes")]
    pub max_listing_bytes: u64,
    /// 内存型下载（返回 `Vec<u8>` 的 read_file* 接口）允许的最大字节数，
    /// 默认 [`DEFAULT_MAX_INMEMORY_TRANSFER_BYTES`]；流式落盘下载不受此限制。
    #[serde(default = "default_max_inmemory_transfer_bytes")]
    pub max_inmemory_transfer_bytes: u64,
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
            max_listing_bytes: DEFAULT_MAX_LISTING_BYTES,
            max_inmemory_transfer_bytes: DEFAULT_MAX_INMEMORY_TRANSFER_BYTES,
        }
    }

    /// 设置目录列表数据上限（字节）。
    pub fn with_max_listing_bytes(mut self, bytes: u64) -> Self {
        self.max_listing_bytes = bytes;
        self
    }

    /// 设置内存型下载数据上限（字节）。
    pub fn with_max_inmemory_transfer_bytes(mut self, bytes: u64) -> Self {
        self.max_inmemory_transfer_bytes = bytes;
        self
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
            max_listing_bytes: DEFAULT_MAX_LISTING_BYTES,
            max_inmemory_transfer_bytes: DEFAULT_MAX_INMEMORY_TRANSFER_BYTES,
        }
    }
}
