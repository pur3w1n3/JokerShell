//! FTP/FTPS 客户端：控制连接、被动数据连接与显式 TLS。
//!
//! 典型用法（明文 FTP）：
//! ```no_run
//! use jsh_ftp::{FtpConfig, FtpSession};
//!
//! # async fn demo() -> jsh_core::Result<()> {
//! let mut session = FtpSession::open(FtpConfig::new("ftp.example.com", 21, "user", "pass")).await?;
//! let entries = session.list_dir(Some("/pub")).await?;
//! let bytes = session.read_file("/pub/readme.txt").await?;
//! session.close().await?;
//! # Ok(()) }
//! ```
//!
//! FTPS 使用 `FtpConfig::new(...).with_ftps()`；默认校验证书链与主机名，
//! 只有测试场景才应使用 `with_accept_invalid_certs()`。

pub mod client;
pub mod config;
pub mod parse;
pub mod response;
mod stream;
mod tls;

pub use client::{
    CancelCheck, DownloadFileOutcome, DownloadOutcome, FtpSession, ProgressCb, TreeDeleteReport,
    TreeProgressCb, TreeTransferReport, UploadOutcome, UploadResumeMode,
};
pub use config::{
    FtpConfig, DEFAULT_MAX_INMEMORY_TRANSFER_BYTES, DEFAULT_MAX_LISTING_BYTES,
};
pub use parse::{
    parse_dos_list_line, parse_epsv, parse_mlsd_line, parse_pasv, parse_pwd, parse_unix_list_line,
    FtpEntry, FtpEntryType,
};
pub use response::{parse_ftp_line, FtpResponse};
