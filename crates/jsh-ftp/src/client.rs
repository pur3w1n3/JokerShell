//! FTP/FTPS 会话：控制连接 + 被动数据连接。

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsh_core::{DomainError, Result};
use rustls_pki_types::ServerName;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;

use crate::config::FtpConfig;
use crate::parse::{
    parse_dos_list_line, parse_epsv, parse_mlsd_line, parse_pasv, parse_pwd, parse_unix_list_line,
    FtpEntry, FtpEntryType,
};
use crate::response::{parse_ftp_line, FtpResponse};
use crate::stream::FtpStream;
use crate::tls::tls_connector;

const BACKEND: &str = "ftp";

/// 数据连接读写块大小（64 KiB）：按块回调进度，避免单文件传输卡住 UI。
const TRANSFER_CHUNK: usize = 64 * 1024;

/// 传输进度回调：`(已完成字节, 总字节)`；总数未知（如 RETR/LIST）时为 0。
/// 带 `Send` 约束，使调用方（Tauri 命令）的 future 满足 Send 要求。
pub type ProgressCb<'a> = &'a mut (dyn FnMut(u64, u64) + Send);

/// 取消检查：返回 true 时尽快中止传输并返回 [`DomainError::Cancelled`]。
/// 与进度回调分开，旧 API 无需改动（内部传永不取消的闭包）。
pub type CancelCheck<'a> = &'a (dyn Fn() -> bool + Send + Sync);

/// 分块边界上的取消检查；返回 Cancelled 由上层统一映射为暂停/取消终态。
/// 上传命令收到「2xx 但没有 150/125」时的判定：只有确实没有剩余字节才算成功。
/// 否则服务器从未打开数据连接，把未发送的数据当作成功会留下残缺远端文件。
fn ensure_empty_upload(cmd: &str, remaining: u64) -> Result<()> {
    if remaining == 0 {
        Ok(())
    } else {
        Err(proto_error(format!(
            "{cmd}: 服务器未打开数据连接却返回成功，{remaining} 字节未发送"
        )))
    }
}

fn check_cancel(cancel: CancelCheck<'_>) -> Result<()> {
    if cancel() {
        Err(DomainError::Cancelled)
    } else {
        Ok(())
    }
}

/// 目录递归传输进度：`(当前条目路径, 已完成字节, 总字节)`。
pub type TreeProgressCb<'a> = &'a mut (dyn FnMut(&str, u64, u64) + Send);

/// 单文件下载结果（含续传语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOutcome {
    pub data: Vec<u8>,
    /// 实际续传起点（0 = 全量下载）。
    pub resumed_from: u64,
    /// 本地已有数据但服务器拒绝 REST，已回退全量下载。
    pub rest_fallback: bool,
}

/// 流式下载结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadFileOutcome {
    /// 实际续传起点（0 = 全量/覆盖下载）。
    pub resumed_from: u64,
    /// 服务器拒绝 REST，已回退全量下载。
    pub rest_fallback: bool,
    /// 本次实际写入的字节数。
    pub bytes: u64,
}

/// 单文件上传续传方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadResumeMode {
    /// 无可续传状态（远端不存在/更短但续传不可用/更长）：从头覆盖。
    Full,
    /// APPE 追加剩余部分。
    Append,
    /// REST + STOR 从偏移重传。
    Rest,
    /// 远端文件与本地等长，无需传输。
    AlreadyComplete,
}

/// 单文件上传结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadOutcome {
    pub mode: UploadResumeMode,
    pub uploaded_from: u64,
    /// 本次实际发送的字节数。
    pub bytes: u64,
}

/// 目录递归传输汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeTransferReport {
    pub files: u64,
    pub directories: u64,
    /// 成功传输文件的总字节数。
    pub bytes: u64,
    /// 跳过的符号链接（不跟随，避免循环/越出根目录）。
    pub skipped_links: u64,
    /// 跳过的其它条目（特殊文件、非法名字等）。
    pub skipped_other: u64,
    /// 续传时服务器不支持 REST、回退全量的文件数。
    pub rest_fallbacks: u64,
}

/// 目录递归删除汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeDeleteReport {
    /// 已删除的文件数（含符号链接等非目录条目，链接只删自身）。
    pub files: u64,
    /// 已删除的目录数（含传入的根目录）。
    pub directories: u64,
}

/// 递归删除的深度上限：服务器把符号链接伪装成目录时防止无限下钻。
const REMOVE_TREE_MAX_DEPTH: usize = 64;

/// 远端路径拼接：统一使用 `/`，空父目录时直接返回子名。
fn join_remote(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// 服务器返回的目录项名字必须能安全地作为本地文件名：拒绝分隔符、
/// 上级目录与 CRLF/NUL，防止恶意服务器借 LIST 逃出下载根目录。
fn safe_child_name(name: &str) -> Option<&str> {
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    if name.contains(['/', '\\', '\r', '\n', '\0']) {
        return None;
    }
    // Windows 上 "C:name" 是带盘符前缀的相对路径：Path::join 会整体替换
    // 下载根目录，恶意服务器可借此把文件写到根目录之外。
    if cfg!(windows) && name.contains(':') {
        return None;
    }
    Some(name)
}

fn net_error(e: std::io::Error) -> DomainError {
    DomainError::network(BACKEND, e.to_string(), true)
}

fn timeout_error() -> DomainError {
    DomainError::network(BACKEND, "操作超时", true)
}

fn proto_error(detail: impl Into<String>) -> DomainError {
    DomainError::protocol(BACKEND, detail)
}

/// 防止路径/文件名注入额外的 FTP 命令。
fn command_arg(s: &str) -> Result<&str> {
    if s.contains('\r') || s.contains('\n') {
        return Err(DomainError::user("FTP 路径或文件名不能包含换行符"));
    }
    Ok(s)
}

/// 所有命令在写往控制连接前的统一出口校验：任何 CRLF 都会把参数变成新的
/// FTP 命令，因此凭据（USER/PASS）等所有用户可控字段都必须在此被拦截。
fn validate_command(cmd: &str) -> Result<()> {
    if cmd.contains('\r') || cmd.contains('\n') {
        return Err(DomainError::user("FTP 命令参数不能包含换行符"));
    }
    Ok(())
}

/// 单行回复的解析上限：防止恶意服务端用超长/无限多行回复耗尽内存。
const MAX_RESPONSE_LINES: usize = 1000;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// 比较本地与远端 mtime 时允许的误差：FTP MDTM 通常只有秒级精度，
/// 本地文件系统带亚秒精度，1 秒窗口覆盖秒级截断。
const MTIME_TOLERANCE: Duration = Duration::from_secs(1);

/// 解析 `MDTM` 回复中的 `YYYYMMDDHHMMSS[.sss]`（UTC）为 `SystemTime`。
fn parse_mdtm_time(text: &str) -> Option<SystemTime> {
    let token = text.split_whitespace().next()?;
    let digits: Vec<u8> = token
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .collect();
    if digits.len() < 14 {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        std::str::from_utf8(&digits[range]).ok()?.parse().ok()
    };
    let year = num(0..4)?;
    let month = num(4..6)?;
    let day = num(6..8)?;
    let hour = num(8..10)?;
    let minute = num(10..12)?;
    let second = num(12..14)?;
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    // Howard Hinnant 的 civil-from-days 逆运算：公历日期 → UNIX 天数。
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days
        .checked_mul(86400)?
        .checked_add(hour * 3600 + minute * 60 + second)?;
    if secs < 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
}

/// `actual` 是否不早于 `reference`（允许最多 [`MTIME_TOLERANCE`] 的秒级截断误差）。
/// 上传用 remote 对比 local，下载用 local 对比 remote。
fn mtime_not_older(actual: SystemTime, reference: SystemTime) -> bool {
    match reference.duration_since(actual) {
        Ok(older_by) => older_by <= MTIME_TOLERANCE,
        Err(_) => true, // actual >= reference
    }
}

fn limit_error(command: &str, limit: u64) -> DomainError {
    DomainError::user(format!(
        "{command} 接收数据超过配置上限 {limit} 字节（{} MiB）；如需更大列表或内存下载请调整 FtpConfig::max_listing_bytes / max_inmemory_transfer_bytes，大文件请使用 download_file_streaming",
        limit / 1024 / 1024
    ))
}

/// 按行读取控制回复，严格限制单行最大字节数：超限立即返回 `InvalidData`，
/// 不会像无界 `read_line` 那样先把整行读进内存再检查。
async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut read = 0usize;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(read);
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (buf.len(), false),
        };
        if read.saturating_add(take) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("FTP 回复单行超过 {max_bytes} 字节上限"),
            ));
        }
        out.extend_from_slice(&buf[..take]);
        reader.consume(take);
        read += take;
        if done {
            return Ok(read);
        }
    }
}

fn ensure_success(cmd: &str, resp: &FtpResponse, allowed: &[u16]) -> Result<()> {
    if allowed.contains(&resp.code) {
        Ok(())
    } else {
        Err(proto_error(format!(
            "{cmd} 失败[{}]: {}",
            resp.code, resp.text
        )))
    }
}

/// 数据命令的起始结果：区分「数据连接已就绪」「服务器未开数据连接就成功」
/// 与「命令被拒绝（可回退到其它方案）」。
enum DataCommandStart {
    Ready(FtpStream),
    NoData,
    Rejected(FtpResponse),
}

/// 一个 FTP 会话。所有方法均需在同一个 tokio runtime 上调用。
pub struct FtpSession {
    config: FtpConfig,
    control: BufReader<FtpStream>,
    tls_connector: Option<Arc<tokio_rustls::TlsConnector>>,
    /// PROT P 成功后，数据连接也需 TLS 封装。
    data_protected: bool,
    /// FEAT 声明支持 MLSD 时，列目录优先使用机器可读格式。
    supports_mlsd: bool,
    /// FEAT 声明 `REST STREAM`：支持带偏移的重传（续传）。
    /// 未声明时仍会在续传前实际发 REST 探测（很多服务器不广告却支持）。
    supports_rest: bool,
    /// 服务器不支持 EPSV 时缓存结果，后续直接发 PASV 避免每次列目录多一次往返。
    epsv_unsupported: bool,
    timeout: Duration,
    closed: bool,
}

impl FtpSession {
    /// 仅建立 TCP（必要时升级到 TLS）并读取欢迎语；随后调用 [`Self::login`]。
    pub async fn connect(config: FtpConfig) -> Result<Self> {
        if config.host.is_empty() {
            return Err(DomainError::user("FTP 主机名不能为空"));
        }
        let timeout = Duration::from_secs(config.timeout_secs.max(1));
        let tcp = tokio::time::timeout(
            timeout,
            TcpStream::connect((config.host.as_str(), config.port)),
        )
        .await
        .map_err(|_| timeout_error())?
        .map_err(net_error)?;
        let _ = tcp.set_nodelay(true);

        let mut session = Self {
            config,
            control: BufReader::new(FtpStream::Plain(tcp)),
            tls_connector: None,
            data_protected: false,
            supports_mlsd: false,
            supports_rest: false,
            epsv_unsupported: false,
            timeout,
            closed: false,
        };

        let greeting = session.read_response().await?;
        if !greeting.is_success() {
            return Err(proto_error(format!(
                "服务器拒绝连接[{}]: {}",
                greeting.code, greeting.text
            )));
        }

        if session.config.ftps {
            session.upgrade_to_tls().await?;
        }
        // FEAT / OPTS UTF8 必须在登录之后协商：不少服务器在认证前拒绝或返回空表，
        // 提前协商会让 MLSD / REST STREAM / UTF-8 静默降级。
        Ok(session)
    }

    /// 便捷方法：[`Self::connect`] + [`Self::login`]。
    pub async fn open(config: FtpConfig) -> Result<Self> {
        let mut session = Self::connect(config).await?;
        session.login().await?;
        Ok(session)
    }

    pub fn config(&self) -> &FtpConfig {
        &self.config
    }

    /// USER/PASS、TYPE I，以及可选的初始 CWD。
    pub async fn login(&mut self) -> Result<()> {
        // 用户名/密码与路径一样可能含 CRLF，必须过滤，否则会注入额外 FTP 命令。
        // 克隆为 owned，避免 &self.config 的借用与 &mut self.command 冲突。
        let username = command_arg(&self.config.username)?.to_string();
        let password = command_arg(&self.config.password)?.to_string();
        let resp = self.command(&format!("USER {username}")).await?;
        match resp.code {
            230 => {}
            331 => {
                let resp = self.command(&format!("PASS {password}")).await?;
                if resp.code != 230 && resp.code != 202 {
                    return Err(DomainError::auth(format!(
                        "登录失败[{}]: {}",
                        resp.code, resp.text
                    )));
                }
            }
            _ => {
                return Err(DomainError::auth(format!(
                    "USER 被拒绝[{}]: {}",
                    resp.code, resp.text
                )))
            }
        }

        let resp = self.command("TYPE I").await?;
        ensure_success("TYPE I", &resp, &[200])?;

        if let Some(dir) = self.config.initial_dir.clone() {
            self.cwd(&dir).await?;
        }
        // 已认证：此时协商特性才可靠（见 connect 的说明）。
        self.negotiate_features().await;
        Ok(())
    }

    /// PWD，返回引号内的绝对路径。
    pub async fn pwd(&mut self) -> Result<String> {
        let resp = self.command("PWD").await?;
        ensure_success("PWD", &resp, &[257])?;
        parse_pwd(&resp.text)
    }

    pub async fn cwd(&mut self, path: &str) -> Result<()> {
        let cmd = format!("CWD {}", command_arg(path)?);
        let resp = self.command(&cmd).await?;
        ensure_success("CWD", &resp, &[250])
    }

    /// 目录列表。path 为 `None` 时列出当前目录。
    ///
    /// FEAT 声明支持 MLSD 时优先使用机器可读的 `MLSD`（RFC 3659）；
    /// 否则回退 `LIST`，并依次尝试 Unix、DOS/Windows 两种行格式。
    /// 无论走哪条路径都统一返回 `FtpEntry`，上层无感。
    pub async fn list_dir(&mut self, path: Option<&str>) -> Result<Vec<FtpEntry>> {
        let arg = path.filter(|p| !p.is_empty());
        let max_listing = self.config.max_listing_bytes;

        if self.supports_mlsd {
            let cmd = match arg {
                Some(p) => format!("MLSD {}", command_arg(p)?),
                None => "MLSD".to_string(),
            };
            match self.start_data_command(&cmd).await? {
                // 只有服务器明确拒绝 MLSD（例如 FEAT 广告与实际能力不一致）才回退 LIST，
                // 并关闭后续 MLSD 尝试，避免每次列目录白费一次数据连接。
                // 本地限长/超时/网络错误必须如实上抛，避免误导性地再试一次 LIST。
                DataCommandStart::Rejected(_) => {
                    self.supports_mlsd = false;
                }
                DataCommandStart::NoData => return Ok(Vec::new()),
                DataCommandStart::Ready(data) => {
                    let bytes = self
                        .complete_data_command(data, &cmd, None, None, max_listing)
                        .await?;
                    let text = String::from_utf8_lossy(&bytes);
                    return Ok(text.lines().filter_map(parse_mlsd_line).collect());
                }
            }
        }

        let cmd = match arg {
            Some(p) => format!("LIST {}", command_arg(p)?),
            None => "LIST".to_string(),
        };
        match self.start_data_command(&cmd).await? {
            DataCommandStart::NoData => Ok(Vec::new()),
            DataCommandStart::Rejected(resp) => Err(proto_error(format!(
                "{cmd} 失败[{}]: {}",
                resp.code, resp.text
            ))),
            DataCommandStart::Ready(data) => {
                let bytes = self
                    .complete_data_command(data, &cmd, None, None, max_listing)
                    .await?;
                let text = String::from_utf8_lossy(&bytes);
                Ok(text
                    .lines()
                    .filter_map(|line| {
                        parse_unix_list_line(line).or_else(|| parse_dos_list_line(line))
                    })
                    .collect())
            }
        }
    }

    /// 下载文件（RETR）。数据上限由 `FtpConfig::max_inmemory_transfer_bytes` 控制；
    /// 大文件请使用直接落盘的 [`Self::download_file_streaming`]。
    pub async fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let cmd = format!("RETR {}", command_arg(path)?);
        let max_bytes = self.config.max_inmemory_transfer_bytes;
        self.run_data_command_progress(&cmd, None, None, max_bytes)
            .await
    }

    /// 下载文件（RETR），按 `max_bytes` 流式限长；超过上限立即中止数据连接并同步控制回复。
    ///
    /// 旧调用方先全量读入内存再校验大小，超大/被替换成超大的文件会先耗尽内存；
    /// 这里在接收循环中累计检查，超限时读取掉服务器最终回复，避免控制连接错位。
    pub async fn read_file_capped(&mut self, path: &str, max_bytes: u64) -> Result<Vec<u8>> {
        let cmd = format!("RETR {}", command_arg(path)?);
        self.run_data_command_capped(&cmd, max_bytes).await
    }

    /// 下载文件并按块上报进度。总数通过 best-effort 的 `SIZE` 获取，不支持时为 0。
    /// 与 [`Self::read_file`] 共用同一数据连接实现，保持旧 API 完全兼容。
    /// 该接口返回 `Vec<u8>`，受 `FtpConfig::max_inmemory_transfer_bytes` 限制；
    /// 大文件请使用 [`Self::download_file_streaming`] 边下边落盘。
    pub async fn read_file_stream(
        &mut self,
        path: &str,
        on_progress: ProgressCb<'_>,
    ) -> Result<Vec<u8>> {
        let size = self.file_size(path).await.unwrap_or(0);
        let cmd = format!("RETR {}", command_arg(path)?);
        let max_bytes = self.config.max_inmemory_transfer_bytes;
        let mut progress = |done: u64, _total: u64| on_progress(done, size);
        self.run_data_command_progress(&cmd, None, Some(&mut progress), max_bytes)
            .await
    }

    /// 上传文件（STOR）。
    pub async fn write_file(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let cmd = format!("STOR {}", command_arg(path)?);
        let max_bytes = self.config.max_inmemory_transfer_bytes;
        self.run_data_command_progress(&cmd, Some(data), None, max_bytes)
            .await?;
        Ok(())
    }

    /// 上传文件并按块上报进度（总数即待上传字节数）。
    pub async fn write_file_stream(
        &mut self,
        path: &str,
        data: &[u8],
        on_progress: ProgressCb<'_>,
    ) -> Result<()> {
        let cmd = format!("STOR {}", command_arg(path)?);
        let max_bytes = self.config.max_inmemory_transfer_bytes;
        self.run_data_command_progress(&cmd, Some(data), Some(on_progress), max_bytes)
            .await?;
        Ok(())
    }

    /// 尽力查询文件大小（SIZE 命令，二进制模式）。不支持或失败返回 None，绝不影响主流程。
    pub async fn file_size(&mut self, path: &str) -> Option<u64> {
        let arg = command_arg(path).ok()?;
        let resp = self.command(&format!("SIZE {arg}")).await.ok()?;
        if resp.code == 213 {
            resp.text.trim().parse::<u64>().ok()
        } else {
            None
        }
    }

    /// 尽力查询远端文件修改时间（MDTM 命令，UTC）。不支持或无法解析返回 None。
    /// 用于续传时确认「同长度就真的相同」，避免服务器不支持时误判已完成。
    pub async fn file_mtime(&mut self, path: &str) -> Option<SystemTime> {
        let arg = command_arg(path).ok()?;
        let resp = self.command(&format!("MDTM {arg}")).await.ok()?;
        if resp.code == 213 {
            parse_mdtm_time(&resp.text)
        } else {
            None
        }
    }

    /// FEAT 是否声明 `REST STREAM`。未声明不代表不支持：续传前仍会实际探测。
    pub fn supports_rest_stream(&self) -> bool {
        self.supports_rest
    }

    // ─── 续传与目录递归传输 ───────────────────────────────────────────────

    /// 下载文件并支持从 `offset` 续传（REST + RETR）。
    ///
    /// 服务器拒绝 REST 时自动回退全量下载，返回值的
    /// [`DownloadOutcome::rest_fallback`] 为 true，调用方据此提示用户。
    pub async fn read_file_resume(
        &mut self,
        path: &str,
        offset: u64,
        on_progress: ProgressCb<'_>,
    ) -> Result<DownloadOutcome> {
        let size = self.file_size(path).await.unwrap_or(0);
        let cmd = format!("RETR {}", command_arg(path)?);
        let max_bytes = self.config.max_inmemory_transfer_bytes;
        if offset > 0 {
            let resp = self.command(&format!("REST {offset}")).await?;
            if resp.code == 350 {
                let mut progress =
                    |done: u64, _total: u64| on_progress(offset + done, size.max(offset + done));
                let data = self
                    .run_data_command_progress(&cmd, None, Some(&mut progress), max_bytes)
                    .await?;
                return Ok(DownloadOutcome {
                    data,
                    resumed_from: offset,
                    rest_fallback: false,
                });
            }
            let mut progress = |done: u64, _total: u64| on_progress(done, size);
            let data = self
                .run_data_command_progress(&cmd, None, Some(&mut progress), max_bytes)
                .await?;
            return Ok(DownloadOutcome {
                data,
                resumed_from: 0,
                rest_fallback: true,
            });
        }
        let mut progress = |done: u64, _total: u64| on_progress(done, size);
        let data = self
            .run_data_command_progress(&cmd, None, Some(&mut progress), max_bytes)
            .await?;
        Ok(DownloadOutcome {
            data,
            resumed_from: 0,
            rest_fallback: false,
        })
    }

    /// 上传文件并尽力续传：远端已存在且更短时优先 APPE，其次 REST + STOR，
    /// 都不可用则从头覆盖。
    ///
    /// 内存数据没有可比较的本地 mtime/hash，因此远端长度等于数据长度时
    /// **不会**直接判为 `AlreadyComplete`（同长度内容可能已被修改），而是全量覆盖。
    /// 需要按 mtime 跳过未变化文件请使用 [`Self::upload_file_streaming`]。
    pub async fn write_file_resume(
        &mut self,
        path: &str,
        data: &[u8],
        on_progress: ProgressCb<'_>,
    ) -> Result<UploadOutcome> {
        let total = data.len() as u64;
        let remote = self.file_size(path).await;
        let offset = remote.filter(|&r| r < total).unwrap_or(0);
        let max_bytes = self.config.max_inmemory_transfer_bytes;
        if offset > 0 {
            let remaining = &data[offset as usize..];
            if self
                .append_payload(path, remaining, offset, total, &mut *on_progress)
                .await?
            {
                return Ok(UploadOutcome {
                    mode: UploadResumeMode::Append,
                    uploaded_from: offset,
                    bytes: total - offset,
                });
            }
            if self
                .rest_store_payload(path, offset, remaining, total, &mut *on_progress)
                .await?
            {
                return Ok(UploadOutcome {
                    mode: UploadResumeMode::Rest,
                    uploaded_from: offset,
                    bytes: total - offset,
                });
            }
        }
        let cmd = format!("STOR {}", command_arg(path)?);
        self.run_data_command_progress(&cmd, Some(data), Some(on_progress), max_bytes)
            .await?;
        Ok(UploadOutcome {
            mode: UploadResumeMode::Full,
            uploaded_from: 0,
            bytes: total,
        })
    }

    /// 流式上传本地文件（不把整个文件读进内存）；`resume` 时按远端 SIZE 续传。
    pub async fn upload_file_streaming(
        &mut self,
        local: &std::path::Path,
        remote: &str,
        resume: bool,
        on_progress: ProgressCb<'_>,
    ) -> Result<UploadOutcome> {
        self.upload_file_streaming_inner(local, remote, resume, on_progress, &|| false)
            .await
    }

    /// 同 [`Self::upload_file_streaming`]，但每个分块边界检查 `cancel`；
    /// 取消时返回 [`DomainError::Cancelled`]（已写入的远端数据保留，供续传）。
    pub async fn upload_file_streaming_cancellable(
        &mut self,
        local: &std::path::Path,
        remote: &str,
        resume: bool,
        on_progress: ProgressCb<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<UploadOutcome> {
        self.upload_file_streaming_inner(local, remote, resume, on_progress, cancel)
            .await
    }

    async fn upload_file_streaming_inner(
        &mut self,
        local: &std::path::Path,
        remote: &str,
        resume: bool,
        on_progress: ProgressCb<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<UploadOutcome> {
        let meta = tokio::fs::metadata(local)
            .await
            .map_err(|e| DomainError::user(format!("读取本地文件信息失败: {e}")))?;
        if !meta.is_file() {
            return Err(DomainError::user(format!(
                "上传源不是普通文件: {}",
                local.display()
            )));
        }
        let total = meta.len();
        let remote_size = if resume {
            self.file_size(remote).await
        } else {
            None
        };
        if let Some(remote_len) = remote_size {
            if remote_len == total {
                // 长度相同不代表内容相同：必须用 mtime 确认是同一版本；
                // 服务器不支持 MDTM 或本地取不到 mtime 时无法验证，按未完成全量重传。
                let local_mtime = meta.modified().ok();
                let remote_mtime = self.file_mtime(remote).await;
                let verified = match (local_mtime, remote_mtime) {
                    (Some(local), Some(remote)) => mtime_not_older(remote, local),
                    _ => false,
                };
                if verified {
                    on_progress(total, total);
                    return Ok(UploadOutcome {
                        mode: UploadResumeMode::AlreadyComplete,
                        uploaded_from: remote_len,
                        bytes: 0,
                    });
                }
            } else if remote_len < total {
                // 优先 APPE（不依赖 REST），失败再走 REST + SIZE 方案。
                if self
                    .append_file(local, remote, remote_len, total, &mut *on_progress, cancel)
                    .await?
                {
                    return Ok(UploadOutcome {
                        mode: UploadResumeMode::Append,
                        uploaded_from: remote_len,
                        bytes: total - remote_len,
                    });
                }
                if self
                    .rest_store_file(local, remote, remote_len, total, &mut *on_progress, cancel)
                    .await?
                {
                    return Ok(UploadOutcome {
                        mode: UploadResumeMode::Rest,
                        uploaded_from: remote_len,
                        bytes: total - remote_len,
                    });
                }
            }
        }
        self.store_file(local, remote, total, &mut *on_progress, cancel)
            .await?;
        Ok(UploadOutcome {
            mode: UploadResumeMode::Full,
            uploaded_from: 0,
            bytes: total,
        })
    }

    /// 流式下载到本地文件；`resume` 时若本地已有较短的同名文件则用 REST 续传。
    /// 服务器拒绝 REST 时清空本地文件并回退全量下载。
    pub async fn download_file_streaming(
        &mut self,
        remote: &str,
        local: &std::path::Path,
        resume: bool,
        on_progress: ProgressCb<'_>,
    ) -> Result<DownloadFileOutcome> {
        self.download_file_streaming_inner(remote, local, resume, on_progress, &|| false)
            .await
    }

    /// 同 [`Self::download_file_streaming`]，但每个分块边界检查 `cancel`。
    /// 取消时返回 [`DomainError::Cancelled`]，本地半成品文件保留（可续传）。
    pub async fn download_file_streaming_cancellable(
        &mut self,
        remote: &str,
        local: &std::path::Path,
        resume: bool,
        on_progress: ProgressCb<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<DownloadFileOutcome> {
        self.download_file_streaming_inner(remote, local, resume, on_progress, cancel)
            .await
    }

    async fn download_file_streaming_inner(
        &mut self,
        remote: &str,
        local: &std::path::Path,
        resume: bool,
        on_progress: ProgressCb<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<DownloadFileOutcome> {
        let remote_size = self.file_size(remote).await;
        let size = remote_size.unwrap_or(0);
        let local_meta = tokio::fs::metadata(local)
            .await
            .ok()
            .filter(|m| m.is_file());
        let local_len = local_meta.as_ref().map(|m| m.len()).unwrap_or(0);
        if resume && size > 0 && local_len == size {
            // 同长度未必同内容：仅在 mtime 可比较且一致时跳过下载；
            // 无法验证（服务器无 MDTM / 本地无 mtime）或 mtime 不同都全量重下覆盖。
            let local_mtime = local_meta.as_ref().and_then(|m| m.modified().ok());
            let remote_mtime = self.file_mtime(remote).await;
            let verified = match (local_mtime, remote_mtime) {
                (Some(local), Some(remote)) => mtime_not_older(local, remote),
                _ => false,
            };
            if verified {
                on_progress(size, size);
                return Ok(DownloadFileOutcome {
                    resumed_from: local_len,
                    rest_fallback: false,
                    bytes: 0,
                });
            }
        }
        // 只有「远端长度未知」时才盲信本地半成品长度尝试 REST 续传；
        // 远端 SIZE 已知且不大于本地（包括空文件）时必须全量覆盖，避免残留旧内容。
        let offset = if resume && local_len > 0 {
            match remote_size {
                Some(sz) if sz > 0 && local_len < sz => local_len,
                Some(_) => 0,
                // 服务器不返回 SIZE 时仍按本地长度尝试 REST 续传，
                // 不能静默把已有半成品截断后全量重下（那会丢掉可续传的数据）。
                None => local_len,
            }
        } else {
            0
        };

        let mut rest_fallback = false;
        let mut start = offset;
        if offset > 0 {
            let resp = self.command(&format!("REST {offset}")).await?;
            if resp.code != 350 {
                start = 0;
                rest_fallback = true;
            }
        }

        let cmd = format!("RETR {}", command_arg(remote)?);
        let data = match self.start_data_command(&cmd).await? {
            DataCommandStart::Ready(data) => data,
            DataCommandStart::NoData => {
                // 服务器未打开数据连接却回复 2xx（如空文件/零长度传输）：
                // 仍须按续传语义落盘，不能保留旧的同名本地文件造成“成功但内容陈旧”。
                let opened = if start > 0 {
                    tokio::fs::OpenOptions::new()
                        .append(true)
                        .create(true)
                        .open(local)
                        .await
                } else {
                    tokio::fs::File::create(local).await
                };
                if let Err(e) = opened {
                    return Err(DomainError::user(format!("创建本地文件失败: {e}")));
                }
                return Ok(DownloadFileOutcome {
                    resumed_from: start,
                    rest_fallback,
                    bytes: 0,
                });
            }
            DataCommandStart::Rejected(resp) => {
                return Err(proto_error(format!(
                    "{cmd} 失败[{}]: {}",
                    resp.code, resp.text
                )))
            }
        };
        let mut file = if start > 0 {
            match tokio::fs::OpenOptions::new().append(true).open(local).await {
                Ok(file) => file,
                Err(e) => {
                    self.abort_data_transfer(data).await;
                    return Err(DomainError::user(format!("打开本地文件失败: {e}")));
                }
            }
        } else {
            match tokio::fs::File::create(local).await {
                Ok(file) => file,
                Err(e) => {
                    self.abort_data_transfer(data).await;
                    return Err(DomainError::user(format!("创建本地文件失败: {e}")));
                }
            }
        };
        let bytes = self
            .download_to_file(
                data,
                &mut file,
                start,
                size,
                &cmd,
                &mut *on_progress,
                cancel,
            )
            .await?;
        Ok(DownloadFileOutcome {
            resumed_from: start,
            rest_fallback,
            bytes,
        })
    }

    /// 目录递归上传：逐项创建远端目录并流式上传文件。
    /// 符号链接不跟随（计入 `skipped_links`），避免循环或越出源目录。
    pub async fn upload_tree(
        &mut self,
        local_root: &std::path::Path,
        remote_root: &str,
        on_progress: TreeProgressCb<'_>,
    ) -> Result<TreeTransferReport> {
        self.upload_tree_inner(local_root, remote_root, on_progress, &|| false)
            .await
    }

    /// 同 [`Self::upload_tree`]，但每个条目/分块边界检查 `cancel`。
    pub async fn upload_tree_cancellable(
        &mut self,
        local_root: &std::path::Path,
        remote_root: &str,
        on_progress: TreeProgressCb<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<TreeTransferReport> {
        self.upload_tree_inner(local_root, remote_root, on_progress, cancel)
            .await
    }

    async fn upload_tree_inner(
        &mut self,
        local_root: &std::path::Path,
        remote_root: &str,
        on_progress: TreeProgressCb<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<TreeTransferReport> {
        let mut report = TreeTransferReport::default();
        let mut stack: Vec<(std::path::PathBuf, String)> =
            vec![(local_root.to_path_buf(), remote_root.to_string())];
        while let Some((local_dir, remote_dir)) = stack.pop() {
            check_cancel(cancel)?;
            self.ensure_remote_dir(&remote_dir).await?;
            let mut entries = tokio::fs::read_dir(&local_dir).await.map_err(|e| {
                DomainError::user(format!("读取本地目录失败 {}: {e}", local_dir.display()))
            })?;
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| DomainError::user(format!("读取本地目录项失败: {e}")))?
            {
                let name = entry.file_name().to_string_lossy().to_string();
                let ft = entry
                    .file_type()
                    .await
                    .map_err(|e| DomainError::user(format!("读取本地条目类型失败: {e}")))?;
                if ft.is_symlink() {
                    report.skipped_links += 1;
                    continue;
                }
                if name.is_empty() || name.contains(['\r', '\n']) {
                    report.skipped_other += 1;
                    continue;
                }
                let remote = join_remote(&remote_dir, &name);
                if ft.is_dir() {
                    report.directories += 1;
                    stack.push((entry.path(), remote));
                } else if ft.is_file() {
                    let path = entry.path();
                    let mut progress = |done: u64, total: u64| on_progress(&remote, done, total);
                    let outcome = self
                        .upload_file_streaming_inner(&path, &remote, true, &mut progress, cancel)
                        .await?;
                    report.files += 1;
                    report.bytes += outcome.bytes;
                } else {
                    report.skipped_other += 1;
                }
            }
        }
        Ok(report)
    }

    /// 目录递归下载：逐项目录建本地目录、文件流式写盘（同名同长度跳过）。
    /// 符号链接与非法名字不跟随/不落地（分别计入 skipped_links / skipped_other）。
    pub async fn download_tree(
        &mut self,
        remote_root: &str,
        local_root: &std::path::Path,
        on_progress: TreeProgressCb<'_>,
    ) -> Result<TreeTransferReport> {
        self.download_tree_inner(remote_root, local_root, on_progress, &|| false)
            .await
    }

    /// 同 [`Self::download_tree`]，但每个条目/分块边界检查 `cancel`。
    pub async fn download_tree_cancellable(
        &mut self,
        remote_root: &str,
        local_root: &std::path::Path,
        on_progress: TreeProgressCb<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<TreeTransferReport> {
        self.download_tree_inner(remote_root, local_root, on_progress, cancel)
            .await
    }

    async fn download_tree_inner(
        &mut self,
        remote_root: &str,
        local_root: &std::path::Path,
        on_progress: TreeProgressCb<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<TreeTransferReport> {
        tokio::fs::create_dir_all(local_root)
            .await
            .map_err(|e| DomainError::user(format!("创建本地目录失败: {e}")))?;
        let mut report = TreeTransferReport::default();
        let mut stack: Vec<(String, std::path::PathBuf)> =
            vec![(remote_root.to_string(), local_root.to_path_buf())];
        while let Some((remote_dir, local_dir)) = stack.pop() {
            check_cancel(cancel)?;
            for entry in self.list_dir(Some(&remote_dir)).await? {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                let Some(name) = safe_child_name(&entry.name) else {
                    report.skipped_other += 1;
                    continue;
                };
                let remote = join_remote(&remote_dir, name);
                let local = local_dir.join(name);
                match entry.kind {
                    FtpEntryType::Dir => {
                        report.directories += 1;
                        tokio::fs::create_dir_all(&local).await.map_err(|e| {
                            DomainError::user(format!("创建本地目录失败 {}: {e}", local.display()))
                        })?;
                        stack.push((remote, local));
                    }
                    FtpEntryType::File => {
                        let mut progress =
                            |done: u64, total: u64| on_progress(&remote, done, total);
                        let outcome = self
                            .download_file_streaming_inner(
                                &remote,
                                &local,
                                true,
                                &mut progress,
                                cancel,
                            )
                            .await?;
                        report.files += 1;
                        report.bytes += outcome.bytes;
                        if outcome.rest_fallback {
                            report.rest_fallbacks += 1;
                        }
                    }
                    FtpEntryType::Symlink => report.skipped_links += 1,
                    FtpEntryType::Other => report.skipped_other += 1,
                }
            }
        }
        Ok(report)
    }

    /// 目录递归删除：逐项列目录，文件 DELE、子目录继续下钻，最后 RMD。
    ///
    /// - 符号链接（LIST/MLSD 报告的 link）只删链接自身，绝不跟随；
    /// - 服务器把链接伪装成目录时用深度上限止损（返回明确错误）；
    /// - 任一条目删除失败即中止并返回错误（不静默跳过，避免“看似成功”）。
    pub async fn remove_tree(&mut self, path: &str) -> Result<TreeDeleteReport> {
        let mut report = TreeDeleteReport::default();
        // 后序 DFS：`expanded=false` 表示待展开，`true` 表示子项已删完、可以 RMD。
        let mut stack: Vec<(String, usize, bool)> = vec![(path.to_string(), 0, false)];
        while let Some((dir, depth, expanded)) = stack.pop() {
            if expanded {
                self.rmdir(&dir).await?;
                report.directories += 1;
                continue;
            }
            if depth > REMOVE_TREE_MAX_DEPTH {
                return Err(DomainError::user(format!(
                    "目录层级超过 {REMOVE_TREE_MAX_DEPTH} 层，已中止删除（可能是指向自身的符号链接被服务器报告成了目录）: {dir}"
                )));
            }
            stack.push((dir.clone(), depth, true));
            for entry in self.list_dir(Some(&dir)).await? {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                let child = join_remote(&dir, &entry.name);
                match entry.kind {
                    FtpEntryType::Dir => stack.push((child, depth + 1, false)),
                    // 文件 / 符号链接 / 其它：一律 DELE，链接只删自身。
                    _ => {
                        self.remove(&child).await?;
                        report.files += 1;
                    }
                }
            }
        }
        Ok(report)
    }

    /// 删除文件（DELE）。
    pub async fn remove(&mut self, path: &str) -> Result<()> {
        let cmd = format!("DELE {}", command_arg(path)?);
        let resp = self.command(&cmd).await?;
        ensure_success("DELE", &resp, &[250])
    }

    /// 删除目录（RMD）。
    pub async fn rmdir(&mut self, path: &str) -> Result<()> {
        let cmd = format!("RMD {}", command_arg(path)?);
        let resp = self.command(&cmd).await?;
        ensure_success("RMD", &resp, &[250])
    }

    /// 删除任意条目：FTP 没有统一的 stat，先按文件 DELE，失败再按目录 RMD。
    /// 两次都失败时返回首个（DELE）错误，避免用 RMD 的 550 掩盖真实原因。
    pub async fn remove_any(&mut self, path: &str) -> Result<()> {
        match self.remove(path).await {
            Ok(()) => Ok(()),
            Err(file_err) => self.rmdir(path).await.map_err(|_| file_err),
        }
    }

    /// 创建目录（MKD）。
    pub async fn mkdir(&mut self, path: &str) -> Result<()> {
        let cmd = format!("MKD {}", command_arg(path)?);
        let resp = self.command(&cmd).await?;
        ensure_success("MKD", &resp, &[257])
    }

    /// 重命名（RNFR / RNTO）。
    pub async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let cmd = format!("RNFR {}", command_arg(from)?);
        let resp = self.command(&cmd).await?;
        ensure_success("RNFR", &resp, &[350])?;
        let cmd = format!("RNTO {}", command_arg(to)?);
        let resp = self.command(&cmd).await?;
        ensure_success("RNTO", &resp, &[250])
    }

    /// 发送 QUIT 并关闭控制连接。幂等。
    pub async fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        let resp = self.command("QUIT").await?;
        self.closed = true;
        let _ = self.control.shutdown().await;
        ensure_success("QUIT", &resp, &[221])
    }

    // ─── 内部实现 ────────────────────────────────────────────────────────

    /// 读取一条（可能多行的）控制连接回复。
    ///
    /// 任何读取/解析错误（超时、超长行、字节/行数上限、非法格式、EOF）都意味着
    /// 控制流里可能残留未消费字节；必须立即关闭控制连接，避免下一条命令
    /// 把旧回复残留当作自己的响应而错位。
    async fn read_response(&mut self) -> Result<FtpResponse> {
        let result = self.read_response_inner().await;
        if result.is_err() {
            self.invalidate_control().await;
        }
        result
    }

    async fn read_response_inner(&mut self) -> Result<FtpResponse> {
        // 整体截止时间 + 行数/字节上限：恶意服务端持续发送无终止行的多行回复时，
        // 旧实现每行都刷新超时，循环永不结束且 lines 无界增长。
        let deadline = tokio::time::Instant::now() + self.timeout;
        let mut lines: Vec<String> = Vec::new();
        let mut code = 0u16;
        let mut first = true;
        let mut total_bytes = 0usize;
        loop {
            if lines.len() >= MAX_RESPONSE_LINES {
                return Err(proto_error("FTP 回复行数超过上限"));
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(timeout_error());
            }
            let remaining_budget = MAX_RESPONSE_BYTES.saturating_sub(total_bytes);
            if remaining_budget == 0 {
                return Err(proto_error("FTP 回复字节数超过上限"));
            }
            let mut raw_line = Vec::new();
            let n = tokio::time::timeout(
                left.min(self.timeout),
                read_line_bounded(&mut self.control, &mut raw_line, remaining_budget),
            )
            .await
            .map_err(|_| timeout_error())?
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::InvalidData {
                    proto_error(e.to_string())
                } else {
                    net_error(e)
                }
            })?;
            if n == 0 {
                return Err(proto_error("控制连接在回复中途关闭"));
            }
            total_bytes = total_bytes.saturating_add(n);
            let line = String::from_utf8_lossy(&raw_line);
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if first {
                let (this_code, sep, this_text) = parse_ftp_line(trimmed)
                    .ok_or_else(|| proto_error(format!("非法 FTP 回复: {trimmed}")))?;
                code = this_code;
                lines.push(this_text.to_string());
                if sep == ' ' {
                    break;
                }
                first = false;
                continue;
            }

            // 多行回复的中间行可以是任意文本；只有「相同状态码 + 空格」才结束。
            if let Some((this_code, sep, this_text)) = parse_ftp_line(trimmed) {
                if this_code == code && sep == ' ' {
                    lines.push(this_text.to_string());
                    break;
                }
            }
            lines.push(trimmed.trim().to_string());
        }
        let text = lines.first().cloned().unwrap_or_default();
        Ok(FtpResponse { code, text, lines })
    }

    /// 发送命令（不记录 PASS 明文）并读取回复。
    async fn command(&mut self, cmd: &str) -> Result<FtpResponse> {
        // 控制流此前已失效（读取错误/超时/超限后主动关闭）：明确失败，绝不在
        // 可能已错位的连接上继续发送/解析。
        if self.closed {
            return Err(proto_error("FTP 控制连接已失效，请重新连接"));
        }
        // 统一出口校验：即使调用方忘记过滤参数，也不能把 CRLF 写进控制流。
        validate_command(cmd)?;
        if !cmd.to_ascii_lowercase().starts_with("pass ") {
            tracing::debug!("FTP > {cmd}");
        }
        let write_res = tokio::time::timeout(self.timeout, async {
            self.control.write_all(cmd.as_bytes()).await?;
            self.control.write_all(b"\r\n").await?;
            self.control.flush().await
        })
        .await;
        let write_res = match write_res {
            Ok(res) => res.map_err(net_error),
            Err(_) => Err(timeout_error()),
        };
        if let Err(e) = write_res {
            self.invalidate_control().await;
            return Err(e);
        }

        let resp = self.read_response().await?;
        tracing::debug!("FTP < {} {}", resp.code, resp.text);
        Ok(resp)
    }

    /// TLS 升级：AUTH TLS → 握手 → PBSZ 0 → PROT P。
    async fn upgrade_to_tls(&mut self) -> Result<()> {
        let resp = self.command("AUTH TLS").await?;
        ensure_success("AUTH TLS", &resp, &[234])?;

        let connector = Arc::new(tls_connector(&self.config)?);
        self.tls_connector = Some(connector.clone());
        let host = self.config.host.clone();
        let server_name = ServerName::try_from(host.clone())
            .map_err(|e| proto_error(format!("无效主机名 {}: {e}", host)))?;
        let plain = match self.take_control()? {
            FtpStream::Plain(tcp) => tcp,
            _ => return Err(proto_error("TLS 升级时控制连接不是明文 TCP")),
        };
        let tls = tokio::time::timeout(self.timeout, connector.connect(server_name, plain))
            .await
            .map_err(|_| timeout_error())?
            .map_err(|e| proto_error(format!("FTPS 握手失败: {e}")))?;
        self.control = BufReader::new(FtpStream::Tls(Box::new(tls)));

        let resp = self.command("PBSZ 0").await?;
        ensure_success("PBSZ 0", &resp, &[200])?;
        let resp = self.command("PROT P").await?;
        ensure_success("PROT P", &resp, &[200])?;
        self.data_protected = true;
        Ok(())
    }

    fn take_control(&mut self) -> Result<FtpStream> {
        if !self.control.buffer().is_empty() {
            return Err(proto_error("TLS 升级时控制连接仍有未消费的缓冲数据"));
        }
        let old = std::mem::replace(&mut self.control, BufReader::new(FtpStream::Taken));
        Ok(old.into_inner())
    }

    /// FEAT / OPTS UTF8 为可选协商，失败不影响主流程。
    /// 同时探测 MLSD（RFC 3659），供 [`Self::list_dir`] 优先使用机器可读列表。
    async fn negotiate_features(&mut self) {
        if let Ok(resp) = self.command("FEAT").await {
            if resp.is_success() {
                if resp
                    .lines
                    .iter()
                    .any(|l| l.trim().eq_ignore_ascii_case("UTF8"))
                {
                    let _ = self.command("OPTS UTF8 ON").await;
                }
                if resp.lines.iter().any(|l| {
                    let line = l.trim();
                    line.eq_ignore_ascii_case("MLSD")
                        || line.to_ascii_uppercase().starts_with("MLSD ")
                }) {
                    self.supports_mlsd = true;
                }
                if resp
                    .lines
                    .iter()
                    .any(|l| l.trim().eq_ignore_ascii_case("REST STREAM"))
                {
                    self.supports_rest = true;
                }
            }
        }
    }

    /// EPSV 优先，失败回退 PASV；首次 5xx 后缓存跳过 EPSV，减少每次列目录的 RTT。
    async fn passive(&mut self) -> Result<(String, u16)> {
        let mut epsv_code = 0u16;
        if !self.epsv_unsupported {
            let resp = self.command("EPSV").await?;
            epsv_code = resp.code;
            if epsv_code == 229 {
                let port = parse_epsv(&resp.text)?;
                return Ok((self.config.host.clone(), port));
            }
            if epsv_code >= 500 {
                self.epsv_unsupported = true;
            }
        }

        let resp = self.command("PASV").await?;
        if resp.code == 227 {
            // 只取 PASV 的端口，数据连接仍连控制连接的主机：服务器返回的
            // IP 可能是 0.0.0.0 / 私网地址，直接采信会被恶意服务端引到本机
            // 其它服务（SSRF）；NAT 后的服务器也需要用控制连接地址才连得上。
            let (_, port) = parse_pasv(&resp.text)?;
            return Ok((self.config.host.clone(), port));
        }
        Err(proto_error(format!(
            "无法进入被动模式: EPSV={epsv_code}, PASV={}",
            resp.code
        )))
    }

    async fn open_data(&mut self) -> Result<FtpStream> {
        let (host, port) = self.passive().await?;
        let tcp = tokio::time::timeout(self.timeout, TcpStream::connect((host.as_str(), port)))
            .await
            .map_err(|_| timeout_error())?
            .map_err(net_error)?;
        let _ = tcp.set_nodelay(true);
        if !self.data_protected {
            return Ok(FtpStream::Plain(tcp));
        }
        let connector = self
            .tls_connector
            .clone()
            .ok_or_else(|| proto_error("FTPS 数据连接缺少 TLS connector"))?;
        // 数据连接复用控制连接的证书主机名（RFC 4217）。
        let host = self.config.host.clone();
        let server_name = ServerName::try_from(host.clone())
            .map_err(|e| proto_error(format!("无效主机名 {}: {e}", host)))?;
        let tls = tokio::time::timeout(self.timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| timeout_error())?
            .map_err(|e| proto_error(format!("数据连接 TLS 握手失败: {e}")))?;
        Ok(FtpStream::Tls(Box::new(tls)))
    }

    /// 开始数据命令：打开被动数据连接并发送命令，区分三种结果。
    async fn start_data_command(&mut self, command: &str) -> Result<DataCommandStart> {
        let data = self.open_data().await?;
        let resp = self.command(command).await?;
        if resp.code == 150 || resp.code == 125 {
            Ok(DataCommandStart::Ready(data))
        } else if resp.is_success() {
            // 少数服务器对空列表直接回复 226，不打开数据连接。
            drop(data);
            Ok(DataCommandStart::NoData)
        } else {
            drop(data);
            Ok(DataCommandStart::Rejected(resp))
        }
    }

    /// 上传内存数据到已就绪的数据连接并读取最终回复。
    async fn upload_payload(
        &mut self,
        mut data: FtpStream,
        payload: &[u8],
        base: u64,
        total: u64,
        command: &str,
        on_progress: &mut (dyn FnMut(u64, u64) + Send),
    ) -> Result<()> {
        let mut sent = 0u64;
        for chunk in payload.chunks(TRANSFER_CHUNK) {
            let write_res = tokio::time::timeout(self.timeout, data.write_all(chunk)).await;
            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    self.abort_data_transfer(data).await;
                    return Err(net_error(e));
                }
                Err(_) => {
                    self.abort_data_transfer(data).await;
                    return Err(timeout_error());
                }
            }
            sent += chunk.len() as u64;
            on_progress(base + sent, total);
        }
        self.finish_upload(data, command).await
    }

    /// 结束上传（关闭数据写端）并读取最终回复。
    async fn finish_upload(&mut self, mut data: FtpStream, command: &str) -> Result<()> {
        let shutdown_res = tokio::time::timeout(self.timeout, data.shutdown()).await;
        match shutdown_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                self.abort_data_transfer(data).await;
                return Err(net_error(e));
            }
            Err(_) => {
                self.abort_data_transfer(data).await;
                return Err(timeout_error());
            }
        }
        drop(data);
        self.finish_data_response(command).await
    }

    /// 控制连接回复不可信时关闭会话：宁可后续命令报错，也不能让回复错位。
    async fn invalidate_control(&mut self) {
        self.closed = true;
        let _ = self.control.shutdown().await;
    }

    /// 读取数据命令最终回复；连接错误/超时时关闭控制连接，避免后续命令错位。
    async fn finish_data_response(&mut self, command: &str) -> Result<()> {
        let resp = match self.read_response().await {
            Ok(resp) => resp,
            Err(e) => {
                self.invalidate_control().await;
                return Err(e);
            }
        };
        if !resp.is_success() {
            return Err(proto_error(format!(
                "{command} 传输失败[{}]: {}",
                resp.code, resp.text
            )));
        }
        Ok(())
    }

    /// 数据连接中途出错/取消的统一出口：丢弃数据连接并同步控制连接最终回复。
    async fn abort_data_transfer(&mut self, data: FtpStream) {
        drop(data);
        self.sync_after_data_abort().await;
    }

    /// 数据命令中途取消/出错后同步控制连接：关闭数据连接后读掉服务器的最终回复。
    ///
    /// 不读会让下一条命令把 226/426 当成自己的响应（SIZE 读到 226、DELE 读到 226…）。
    /// 读不到最终回复时关闭控制连接：宁可让会话不可用，也不能让后续命令错位。
    async fn sync_after_data_abort(&mut self) {
        match tokio::time::timeout(
            self.timeout.min(std::time::Duration::from_secs(5)),
            self.read_response(),
        )
        .await
        {
            Ok(Ok(_)) => {}
            _ => self.invalidate_control().await,
        }
    }

    /// 流式上传本地文件到已就绪的数据连接。
    #[allow(clippy::too_many_arguments)]
    async fn upload_file_chunks(
        &mut self,
        mut data: FtpStream,
        file: &mut tokio::fs::File,
        base: u64,
        total: u64,
        command: &str,
        on_progress: &mut (dyn FnMut(u64, u64) + Send),
        cancel: CancelCheck<'_>,
    ) -> Result<()> {
        let mut chunk = vec![0u8; TRANSFER_CHUNK];
        let mut sent = 0u64;
        loop {
            if cancel() {
                // 已发出的数据保留在远端（APPE/REST 可续传）；先同步控制连接。
                self.abort_data_transfer(data).await;
                return Err(DomainError::Cancelled);
            }
            let read_res = tokio::time::timeout(self.timeout, file.read(&mut chunk)).await;
            let n = match read_res {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    self.abort_data_transfer(data).await;
                    return Err(DomainError::user(format!("读取本地文件失败: {e}")));
                }
                Err(_) => {
                    self.abort_data_transfer(data).await;
                    return Err(timeout_error());
                }
            };
            if n == 0 {
                break;
            }
            let write_res = tokio::time::timeout(self.timeout, data.write_all(&chunk[..n])).await;
            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    self.abort_data_transfer(data).await;
                    return Err(net_error(e));
                }
                Err(_) => {
                    self.abort_data_transfer(data).await;
                    return Err(timeout_error());
                }
            }
            sent += n as u64;
            on_progress(base + sent, total);
        }
        self.finish_upload(data, command).await
    }

    /// 下载数据连接到本地文件并读取最终回复，返回写入字节数。
    #[allow(clippy::too_many_arguments)]
    async fn download_to_file(
        &mut self,
        mut data: FtpStream,
        file: &mut tokio::fs::File,
        base: u64,
        total: u64,
        command: &str,
        on_progress: &mut (dyn FnMut(u64, u64) + Send),
        cancel: CancelCheck<'_>,
    ) -> Result<u64> {
        let mut chunk = vec![0u8; TRANSFER_CHUNK];
        let mut received = 0u64;
        loop {
            if cancel() {
                // 本地已写入的字节即续传偏移；保留数据，但先同步控制连接。
                self.abort_data_transfer(data).await;
                return Err(DomainError::Cancelled);
            }
            let read_res = tokio::time::timeout(self.timeout, data.read(&mut chunk)).await;
            let n = match read_res {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    self.abort_data_transfer(data).await;
                    return Err(net_error(e));
                }
                Err(_) => {
                    self.abort_data_transfer(data).await;
                    return Err(timeout_error());
                }
            };
            if n == 0 {
                break;
            }
            if let Err(e) = file.write_all(&chunk[..n]).await {
                self.abort_data_transfer(data).await;
                return Err(DomainError::user(format!("写入本地文件失败: {e}")));
            }
            received += n as u64;
            on_progress(base + received, total.max(base + received));
        }
        drop(data);
        self.finish_data_response(command).await?;
        Ok(received)
    }

    /// APPE 追加内存数据：服务器拒绝 APPE 时返回 false 供调用方回退。
    async fn append_payload(
        &mut self,
        path: &str,
        remaining: &[u8],
        base: u64,
        total: u64,
        on_progress: &mut (dyn FnMut(u64, u64) + Send),
    ) -> Result<bool> {
        let cmd = format!("APPE {}", command_arg(path)?);
        match self.start_data_command(&cmd).await? {
            DataCommandStart::Rejected(_) => Ok(false),
            // 没有 150 却回 2xx：服务器没打开数据连接，任何非空数据都未发送。
            DataCommandStart::NoData => {
                ensure_empty_upload(&cmd, remaining.len() as u64)?;
                Ok(true)
            }
            DataCommandStart::Ready(data) => {
                self.upload_payload(data, remaining, base, total, &cmd, on_progress)
                    .await?;
                Ok(true)
            }
        }
    }

    /// REST + STOR 从偏移重传内存数据：REST 被拒绝时返回 false。
    async fn rest_store_payload(
        &mut self,
        path: &str,
        base: u64,
        remaining: &[u8],
        total: u64,
        on_progress: &mut (dyn FnMut(u64, u64) + Send),
    ) -> Result<bool> {
        let resp = self.command(&format!("REST {base}")).await?;
        if resp.code != 350 {
            return Ok(false);
        }
        let cmd = format!("STOR {}", command_arg(path)?);
        match self.start_data_command(&cmd).await? {
            DataCommandStart::Rejected(_) => Ok(false),
            DataCommandStart::NoData => {
                ensure_empty_upload(&cmd, remaining.len() as u64)?;
                Ok(true)
            }
            DataCommandStart::Ready(data) => {
                self.upload_payload(data, remaining, base, total, &cmd, on_progress)
                    .await?;
                Ok(true)
            }
        }
    }

    /// 从本地文件偏移处打开文件。
    async fn open_local_at(local: &std::path::Path, offset: u64) -> Result<tokio::fs::File> {
        let mut file = tokio::fs::File::open(local)
            .await
            .map_err(|e| DomainError::user(format!("打开本地文件失败: {e}")))?;
        if offset > 0 {
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| DomainError::user(format!("定位本地文件失败: {e}")))?;
        }
        Ok(file)
    }

    /// APPE 追加本地文件剩余部分（拒绝时返回 false）。
    async fn append_file(
        &mut self,
        local: &std::path::Path,
        remote: &str,
        base: u64,
        total: u64,
        on_progress: &mut (dyn FnMut(u64, u64) + Send),
        cancel: CancelCheck<'_>,
    ) -> Result<bool> {
        let cmd = format!("APPE {}", command_arg(remote)?);
        match self.start_data_command(&cmd).await? {
            DataCommandStart::Rejected(_) => Ok(false),
            DataCommandStart::NoData => {
                let len = tokio::fs::metadata(local)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                ensure_empty_upload(&cmd, len.saturating_sub(base))?;
                Ok(true)
            }
            DataCommandStart::Ready(data) => {
                let mut file = match Self::open_local_at(local, base).await {
                    Ok(file) => file,
                    Err(e) => {
                        self.abort_data_transfer(data).await;
                        return Err(e);
                    }
                };
                self.upload_file_chunks(data, &mut file, base, total, &cmd, on_progress, cancel)
                    .await?;
                Ok(true)
            }
        }
    }

    /// REST + STOR 重传本地文件剩余部分（REST 被拒绝时返回 false）。
    async fn rest_store_file(
        &mut self,
        local: &std::path::Path,
        remote: &str,
        base: u64,
        total: u64,
        on_progress: &mut (dyn FnMut(u64, u64) + Send),
        cancel: CancelCheck<'_>,
    ) -> Result<bool> {
        let resp = self.command(&format!("REST {base}")).await?;
        if resp.code != 350 {
            return Ok(false);
        }
        let cmd = format!("STOR {}", command_arg(remote)?);
        match self.start_data_command(&cmd).await? {
            DataCommandStart::Rejected(_) => Ok(false),
            DataCommandStart::NoData => {
                let len = tokio::fs::metadata(local)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                ensure_empty_upload(&cmd, len.saturating_sub(base))?;
                Ok(true)
            }
            DataCommandStart::Ready(data) => {
                let mut file = match Self::open_local_at(local, base).await {
                    Ok(file) => file,
                    Err(e) => {
                        self.abort_data_transfer(data).await;
                        return Err(e);
                    }
                };
                self.upload_file_chunks(data, &mut file, base, total, &cmd, on_progress, cancel)
                    .await?;
                Ok(true)
            }
        }
    }

    /// 全量 STOR 本地文件。
    async fn store_file(
        &mut self,
        local: &std::path::Path,
        remote: &str,
        total: u64,
        on_progress: &mut (dyn FnMut(u64, u64) + Send),
        cancel: CancelCheck<'_>,
    ) -> Result<()> {
        let cmd = format!("STOR {}", command_arg(remote)?);
        match self.start_data_command(&cmd).await? {
            DataCommandStart::Rejected(resp) => Err(proto_error(format!(
                "{cmd} 失败[{}]: {}",
                resp.code, resp.text
            ))),
            DataCommandStart::NoData => {
                ensure_empty_upload(&cmd, total)?;
                Ok(())
            }
            DataCommandStart::Ready(data) => {
                let mut file = match Self::open_local_at(local, 0).await {
                    Ok(file) => file,
                    Err(e) => {
                        self.abort_data_transfer(data).await;
                        return Err(e);
                    }
                };
                self.upload_file_chunks(data, &mut file, 0, total, &cmd, on_progress, cancel)
                    .await
            }
        }
    }

    /// 确保远端目录存在：先 MKD，失败再用 CWD 验证（存在则恢复原目录）。
    async fn ensure_remote_dir(&mut self, dir: &str) -> Result<()> {
        if dir.is_empty() {
            return Ok(());
        }
        let cmd = format!("MKD {}", command_arg(dir)?);
        let resp = self.command(&cmd).await?;
        if resp.code == 257 {
            return Ok(());
        }
        let saved = self.pwd().await.ok();
        if self.cwd(dir).await.is_ok() {
            if let Some(saved) = saved {
                let _ = self.cwd(&saved).await;
            }
            return Ok(());
        }
        Err(proto_error(format!(
            "创建远端目录失败[{}]: {}",
            resp.code, resp.text
        )))
    }

    /// 在已就绪的数据连接上完成可选的负载上传、接收数据并读取最终回复。
    /// 接收方向严格限制在 `max_bytes` 内，超限立即中止数据连接并同步最终回复。
    async fn complete_data_command(
        &mut self,
        mut data: FtpStream,
        command: &str,
        payload: Option<&[u8]>,
        mut on_progress: Option<ProgressCb<'_>>,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        if let Some(bytes) = payload {
            let total = bytes.len() as u64;
            let mut sent = 0u64;
            for chunk in bytes.chunks(TRANSFER_CHUNK) {
                let write_res = tokio::time::timeout(self.timeout, data.write_all(chunk)).await;
                match write_res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        self.abort_data_transfer(data).await;
                        return Err(net_error(e));
                    }
                    Err(_) => {
                        self.abort_data_transfer(data).await;
                        return Err(timeout_error());
                    }
                }
                sent += chunk.len() as u64;
                if let Some(cb) = on_progress.as_mut() {
                    cb(sent, total);
                }
            }
            let shutdown_res = tokio::time::timeout(self.timeout, data.shutdown()).await;
            match shutdown_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    self.abort_data_transfer(data).await;
                    return Err(net_error(e));
                }
                Err(_) => {
                    self.abort_data_transfer(data).await;
                    return Err(timeout_error());
                }
            }
        }

        let mut buf = Vec::new();
        let mut chunk = [0u8; TRANSFER_CHUNK];
        let read_result: Result<()> = loop {
            match tokio::time::timeout(self.timeout, data.read(&mut chunk)).await {
                Ok(Ok(0)) => break Ok(()),
                Ok(Ok(n)) => {
                    if (buf.len() as u64).saturating_add(n as u64) > max_bytes {
                        self.abort_data_transfer(data).await;
                        return Err(limit_error(command, max_bytes));
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    // RETR/LIST 的数据总长在传输前未知，total 传 0。
                    if let Some(cb) = on_progress.as_mut() {
                        cb(buf.len() as u64, 0);
                    }
                }
                Ok(Err(e)) => break Err(net_error(e)),
                Err(_) => break Err(timeout_error()),
            }
        };
        drop(data);
        if let Err(e) = read_result {
            // 数据连接读失败/超时也要读掉最终回复或关闭控制连接，否则后续命令永久错位。
            self.sync_after_data_abort().await;
            return Err(e);
        }

        self.finish_data_response(command).await?;
        Ok(buf)
    }

    /// 打开被动数据连接、执行命令、传输数据并读取最终回复。
    /// 接收方向严格限制在 `max_bytes` 内，超限立即中止数据连接并同步最终回复。
    async fn run_data_command_progress(
        &mut self,
        command: &str,
        payload: Option<&[u8]>,
        on_progress: Option<ProgressCb<'_>>,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        match self.start_data_command(command).await? {
            DataCommandStart::Ready(data) => {
                self.complete_data_command(data, command, payload, on_progress, max_bytes)
                    .await
            }
            DataCommandStart::NoData => Ok(Vec::new()),
            DataCommandStart::Rejected(resp) => Err(proto_error(format!(
                "{command} 失败[{}]: {}",
                resp.code, resp.text
            ))),
        }
    }

    /// 流式下载并按 `max_bytes` 限制：超限立即中止数据连接并同步最终回复。
    async fn run_data_command_capped(&mut self, command: &str, max_bytes: u64) -> Result<Vec<u8>> {
        let mut data = match self.start_data_command(command).await? {
            DataCommandStart::Ready(data) => data,
            DataCommandStart::NoData => return Ok(Vec::new()),
            DataCommandStart::Rejected(resp) => {
                return Err(proto_error(format!(
                    "{command} 失败[{}]: {}",
                    resp.code, resp.text
                )))
            }
        };
        let mut buf = Vec::new();
        let mut chunk = [0u8; TRANSFER_CHUNK];
        loop {
            let read_res = tokio::time::timeout(self.timeout, data.read(&mut chunk)).await;
            let n = match read_res {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    self.abort_data_transfer(data).await;
                    return Err(net_error(e));
                }
                Err(_) => {
                    self.abort_data_transfer(data).await;
                    return Err(timeout_error());
                }
            };
            if (buf.len() as u64).saturating_add(n as u64) > max_bytes {
                self.abort_data_transfer(data).await;
                return Err(DomainError::user(format!(
                    "文件过大（超过 {} MB 上限），已中止下载",
                    max_bytes / 1048576
                )));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        drop(data);
        self.finish_data_response(command).await?;
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_child_name_rejects_traversal_and_windows_drive_relative() {
        assert_eq!(safe_child_name("ok.txt"), Some("ok.txt"));
        for bad in ["", ".", "..", "../x", "a/b", "a\\b", "a\rb", "a\0b"] {
            assert!(safe_child_name(bad).is_none(), "{bad:?} 必须拒绝");
        }
        // 盘符相对名只在 Windows 上会逃逸；Linux 上 ":" 是合法文件名字符。
        assert_eq!(
            safe_child_name("C:evil.txt").is_some(),
            !cfg!(windows),
            "Windows 必须拒绝盘符相对名"
        );
    }

    #[tokio::test]
    async fn bounded_line_reader_rejects_oversized_line_early() {
        let data = vec![b'A'; 128];
        let mut reader = BufReader::new(&data[..]);
        let mut out = Vec::new();
        let err = read_line_bounded(&mut reader, &mut out, 32)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let data = b"220 hello\r\n";
        let mut reader = BufReader::new(&data[..]);
        let mut out = Vec::new();
        assert_eq!(
            read_line_bounded(&mut reader, &mut out, 32).await.unwrap(),
            11
        );
        assert_eq!(&out, b"220 hello\r\n");
    }

    #[test]
    fn mdtm_parser_parses_utc_and_rejects_invalid() {
        let parsed = parse_mdtm_time("20231020131500").unwrap();
        assert_eq!(
            parsed.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            1_697_807_700
        );
        let with_fraction = parse_mdtm_time("20231020131500.123").unwrap();
        assert_eq!(
            with_fraction.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            1_697_807_700
        );
        assert!(parse_mdtm_time("not-a-date").is_none());
        assert!(parse_mdtm_time("20231301000000").is_none());
        assert!(parse_mdtm_time("20230101240000").is_none());
        assert!(parse_mdtm_time("19691231235959").is_none());
    }

    #[test]
    fn crlf_in_command_is_rejected_at_exit() {
        // 回归：USER/PASS 曾绕过 command_arg，凭据中的 CRLF 会注入额外命令。
        assert!(validate_command("USER alice").is_ok());
        assert!(validate_command("PASS secret").is_ok());
        assert!(validate_command("PASS secret\r\nDELE /important.txt").is_err());
        assert!(validate_command("USER u\nUSER root").is_err());
        assert!(command_arg("secret\r\nDELE /x").is_err());
        assert!(command_arg("/a/b.txt").is_ok());
    }
}
