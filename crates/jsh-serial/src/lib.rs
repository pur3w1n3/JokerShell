//! 串口终端支持：对标 electerm / WindTerm / Tabby 的 Serial 会话。
//!
//! 本 crate 提供两层能力：
//! - 纯数据层 [`SerialConfig`]：串口参数模型、校验与 serde 序列化，可独立单测；
//! - I/O 层 [`SerialSession`]：基于 `tokio-serial` 5.x 的异步串口读写与端口枚举。
//!
//! 所有对外错误统一映射为 [`jsh_core::DomainError`]，与项目其余 crate 保持一致。

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_serial::{
    available_ports, new as new_serial, DataBits, FlowControl, Parity, SerialPortBuilderExt,
    SerialStream, StopBits,
};

use jsh_core::{DomainError, Result};

/// 一次读操作使用的缓冲区大小（字节）。串口数据通常是小包，4 KiB 足够。
const READ_CHUNK_SIZE: usize = 4096;

/// 串口连接参数。字符串枚举值使用小写，便于直接存入 JSON 配置。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SerialConfig {
    /// 端口名，例如 `COM3` 或 `/dev/ttyUSB0`。
    pub port: String,
    /// 波特率，例如 9600 / 115200。
    pub baud_rate: u32,
    /// 数据位（5-8）。
    pub data_bits: u8,
    /// 停止位（1 或 2）。
    pub stop_bits: u8,
    /// 校验位：`none` / `even` / `odd`。
    pub parity: String,
    /// 流控：`none` / `software` / `hardware`。
    pub flow_control: String,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            port: String::new(),
            baud_rate: 115_200,
            data_bits: 8,
            stop_bits: 1,
            parity: "none".to_string(),
            flow_control: "none".to_string(),
        }
    }
}

impl SerialConfig {
    /// 校验参数是否合法；非法参数返回 [`DomainError::UserError`]。
    pub fn validate(&self) -> Result<()> {
        if self.port.trim().is_empty() {
            return Err(DomainError::user("串口端口名不能为空"));
        }
        if self.baud_rate == 0 {
            return Err(DomainError::user("串口波特率必须大于 0"));
        }
        if !(5..=8).contains(&self.data_bits) {
            return Err(DomainError::user(format!(
                "串口数据位必须为 5-8，当前为 {}",
                self.data_bits
            )));
        }
        if self.stop_bits != 1 && self.stop_bits != 2 {
            return Err(DomainError::user(format!(
                "串口停止位必须为 1 或 2，当前为 {}",
                self.stop_bits
            )));
        }
        if !matches!(self.parity.as_str(), "none" | "even" | "odd") {
            return Err(DomainError::user(format!(
                "串口校验位必须为 none/even/odd，当前为 {}",
                self.parity
            )));
        }
        if !matches!(self.flow_control.as_str(), "none" | "software" | "hardware") {
            return Err(DomainError::user(format!(
                "串口流控必须为 none/software/hardware，当前为 {}",
                self.flow_control
            )));
        }
        Ok(())
    }
}

/// 独立串口写句柄：与读半边解耦，避免读循环超时取消或阻塞按键写入。
#[derive(Clone)]
pub struct SerialWriter {
    writer: std::sync::Arc<tokio::sync::Mutex<tokio::io::WriteHalf<SerialStream>>>,
}

/// 循环写入直到全部字节写完（处理底层部分写/背压），再 flush。
/// 返回实际写入总字节数（成功时恒等于 `data.len()`）。
async fn write_all_counted<W: AsyncWrite + Unpin>(
    w: &mut W,
    data: &[u8],
) -> std::io::Result<usize> {
    let mut written = 0usize;
    while written < data.len() {
        let n = w.write(&data[written..]).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "串口写入返回 0 字节（连接可能已断开）",
            ));
        }
        written += n;
    }
    w.flush().await?;
    Ok(written)
}

impl SerialWriter {
    /// 写入全部数据（循环处理部分写，类似 `write_all`），返回写入字节数。
    /// 调用方只写一次即会发送全部字节；flush 或写入错误会向上返回。
    pub async fn write(&self, data: &[u8]) -> Result<usize> {
        let mut w = self.writer.lock().await;
        write_all_counted(&mut *w, data).await.map_err(map_io_error)
    }

    pub async fn close(&self) {
        let mut w = self.writer.lock().await;
        let _ = w.flush().await;
        let _ = w.shutdown().await;
    }
}

/// 一个已打开的异步串口会话（读写分离，避免读阻塞写或超时取消丢字节）。
pub struct SerialSession {
    reader: tokio::io::ReadHalf<SerialStream>,
    writer: std::sync::Arc<tokio::sync::Mutex<tokio::io::WriteHalf<SerialStream>>>,
}

impl std::fmt::Debug for SerialSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerialSession").finish_non_exhaustive()
    }
}

impl SerialSession {
    /// 按配置打开串口。tokio-serial 5.x 的 `open_native_async` 本身是同步构造，
    /// 这里保留 async 签名以便上层会话统一调用。
    pub async fn connect(config: &SerialConfig) -> Result<Self> {
        config.validate()?;

        let builder = new_serial(config.port.as_str(), config.baud_rate)
            .data_bits(parse_data_bits(config.data_bits)?)
            .stop_bits(parse_stop_bits(config.stop_bits)?)
            .parity(parse_parity(&config.parity)?)
            .flow_control(parse_flow_control(&config.flow_control)?);

        let stream = builder.open_native_async().map_err(map_serial_error)?;
        let (reader, write_half) = tokio::io::split(stream);
        tracing::debug!(
            port = %config.port,
            baud_rate = config.baud_rate,
            "串口已连接"
        );
        Ok(Self {
            reader,
            writer: std::sync::Arc::new(tokio::sync::Mutex::new(write_half)),
        })
    }

    /// 获取独立写句柄（不与 `read_chunk` 竞争互斥锁）。
    pub fn writer(&self) -> SerialWriter {
        SerialWriter {
            writer: self.writer.clone(),
        }
    }

    /// 写入数据，返回实际写入的字节数。
    pub async fn write(&mut self, data: &[u8]) -> Result<usize> {
        self.writer().write(data).await
    }

    /// 读取一次可用数据到缓冲区，返回实际读到的字节（EOF 时为空 Vec）。
    pub async fn read_chunk(&mut self) -> Result<Vec<u8>> {
        let mut buf = [0u8; READ_CHUNK_SIZE];
        let n = self.reader.read(&mut buf).await.map_err(map_io_error)?;
        Ok(buf[..n].to_vec())
    }

    /// 冲刷并关闭底层串口连接。
    pub async fn close(&mut self) {
        self.writer().close().await;
    }
}

/// 枚举系统当前可用的串口名列表。
pub fn list_ports() -> Result<Vec<String>> {
    let ports = available_ports().map_err(map_serial_error)?;
    Ok(ports.into_iter().map(|p| p.port_name).collect())
}

// ---- tokio-serial 枚举映射（仅在配置已通过 validate 后调用）----

fn parse_data_bits(bits: u8) -> Result<DataBits> {
    match bits {
        5 => Ok(DataBits::Five),
        6 => Ok(DataBits::Six),
        7 => Ok(DataBits::Seven),
        8 => Ok(DataBits::Eight),
        _ => Err(DomainError::user(format!("不支持的数据位: {bits}"))),
    }
}

fn parse_stop_bits(bits: u8) -> Result<StopBits> {
    match bits {
        1 => Ok(StopBits::One),
        2 => Ok(StopBits::Two),
        _ => Err(DomainError::user(format!("不支持的停止位: {bits}"))),
    }
}

fn parse_parity(value: &str) -> Result<Parity> {
    match value {
        "none" => Ok(Parity::None),
        "even" => Ok(Parity::Even),
        "odd" => Ok(Parity::Odd),
        _ => Err(DomainError::user(format!("不支持的校验位: {value}"))),
    }
}

fn parse_flow_control(value: &str) -> Result<FlowControl> {
    match value {
        "none" => Ok(FlowControl::None),
        "software" => Ok(FlowControl::Software),
        "hardware" => Ok(FlowControl::Hardware),
        _ => Err(DomainError::user(format!("不支持的流控: {value}"))),
    }
}

// ---- 错误映射：统一落到 jsh_core::DomainError ----

fn map_serial_error(err: tokio_serial::Error) -> DomainError {
    let detail = err.description;
    match err.kind {
        tokio_serial::ErrorKind::InvalidInput => {
            DomainError::user(format!("串口参数无效: {detail}"))
        }
        tokio_serial::ErrorKind::NoDevice => {
            DomainError::network("serial", format!("串口设备不可用: {detail}"), true)
        }
        tokio_serial::ErrorKind::Io(io_kind) => {
            if io_kind == std::io::ErrorKind::PermissionDenied {
                DomainError::user(format!("串口访问权限不足: {detail}"))
            } else {
                DomainError::network("serial", format!("串口 I/O 错误: {detail}"), true)
            }
        }
        tokio_serial::ErrorKind::Unknown => {
            DomainError::network("serial", format!("串口未知错误: {detail}"), false)
        }
    }
}

fn map_io_error(err: std::io::Error) -> DomainError {
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => {
            DomainError::user(format!("串口访问权限不足: {err}"))
        }
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotConnected => {
            DomainError::network("serial", format!("串口连接已断开: {err}"), true)
        }
        _ => DomainError::network("serial", format!("串口 I/O 错误: {err}"), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_config() -> SerialConfig {
        SerialConfig {
            port: "COM3".to_string(),
            ..SerialConfig::default()
        }
    }

    #[test]
    fn default_config_is_valid_except_port() {
        let cfg = SerialConfig::default();
        assert_eq!(cfg.baud_rate, 115_200);
        assert_eq!(cfg.data_bits, 8);
        assert_eq!(cfg.stop_bits, 1);
        assert_eq!(cfg.parity, "none");
        assert_eq!(cfg.flow_control, "none");
        // 默认端口为空，需显式指定。
        assert!(cfg.validate().is_err());
        assert!(valid_config().validate().is_ok());
    }

    #[test]
    fn validate_accepts_various_legal_baud_rates() {
        for baud in [1200, 9600, 57_600, 115_200, 921_600] {
            let cfg = SerialConfig {
                baud_rate: baud,
                ..valid_config()
            };
            assert!(cfg.validate().is_ok(), "baud {baud} 应合法");
        }
    }

    #[test]
    fn validate_rejects_zero_baud_rate() {
        let cfg = SerialConfig {
            baud_rate: 0,
            ..valid_config()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_bad_data_bits() {
        for bits in [0, 4, 9, 16] {
            let cfg = SerialConfig {
                data_bits: bits,
                ..valid_config()
            };
            assert!(cfg.validate().is_err(), "data_bits {bits} 应非法");
        }
        for bits in 5..=8 {
            let cfg = SerialConfig {
                data_bits: bits,
                ..valid_config()
            };
            assert!(cfg.validate().is_ok(), "data_bits {bits} 应合法");
        }
    }

    #[test]
    fn validate_rejects_bad_stop_bits() {
        for bits in [0, 3, 5] {
            let cfg = SerialConfig {
                stop_bits: bits,
                ..valid_config()
            };
            assert!(cfg.validate().is_err(), "stop_bits {bits} 应非法");
        }
        for bits in [1, 2] {
            let cfg = SerialConfig {
                stop_bits: bits,
                ..valid_config()
            };
            assert!(cfg.validate().is_ok(), "stop_bits {bits} 应合法");
        }
    }

    #[test]
    fn validate_rejects_bad_parity() {
        for parity in ["evenn", "NONE", "", "mark"] {
            let cfg = SerialConfig {
                parity: parity.to_string(),
                ..valid_config()
            };
            assert!(cfg.validate().is_err(), "parity {parity} 应非法");
        }
        for parity in ["none", "even", "odd"] {
            let cfg = SerialConfig {
                parity: parity.to_string(),
                ..valid_config()
            };
            assert!(cfg.validate().is_ok(), "parity {parity} 应合法");
        }
    }

    #[test]
    fn validate_rejects_bad_flow_control() {
        for flow in ["", "auto", "rtscts"] {
            let cfg = SerialConfig {
                flow_control: flow.to_string(),
                ..valid_config()
            };
            assert!(cfg.validate().is_err(), "flow_control {flow} 应非法");
        }
        for flow in ["none", "software", "hardware"] {
            let cfg = SerialConfig {
                flow_control: flow.to_string(),
                ..valid_config()
            };
            assert!(cfg.validate().is_ok(), "flow_control {flow} 应合法");
        }
    }

    #[test]
    fn validate_rejects_empty_port() {
        let cfg = SerialConfig {
            port: "   ".to_string(),
            ..valid_config()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn serde_roundtrip() {
        let cfg = SerialConfig {
            port: "/dev/ttyUSB0".to_string(),
            baud_rate: 57_600,
            data_bits: 7,
            stop_bits: 2,
            parity: "even".to_string(),
            flow_control: "software".to_string(),
        };
        let json = serde_json::to_string(&cfg).expect("serialize");
        let back: SerialConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(cfg, back);
        assert!(back.validate().is_ok());
    }

    #[test]
    fn enum_mapping_helpers() {
        assert_eq!(parse_data_bits(5).unwrap(), DataBits::Five);
        assert_eq!(parse_data_bits(8).unwrap(), DataBits::Eight);
        assert!(parse_data_bits(9).is_err());
        assert_eq!(parse_stop_bits(2).unwrap(), StopBits::Two);
        assert_eq!(parse_parity("odd").unwrap(), Parity::Odd);
        assert_eq!(
            parse_flow_control("hardware").unwrap(),
            FlowControl::Hardware
        );
    }

    struct MockWriter {
        buf: Vec<u8>,
        max_chunk: usize,
        fail_after: Option<usize>,
        flushed: bool,
    }

    impl tokio::io::AsyncWrite for MockWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            input: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            if let Some(limit) = this.fail_after {
                if this.buf.len() >= limit {
                    return std::task::Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "mock broken pipe",
                    )));
                }
            }
            if input.is_empty() {
                return std::task::Poll::Ready(Ok(0));
            }
            let take = input.len().min(this.max_chunk);
            this.buf.extend_from_slice(&input[..take]);
            std::task::Poll::Ready(Ok(take))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.get_mut().flushed = true;
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn write_all_counted_sends_everything_across_partial_writes() {
        let mut w = MockWriter {
            buf: Vec::new(),
            max_chunk: 2,
            fail_after: None,
            flushed: false,
        };
        let data = b"large paste payload";
        let n = write_all_counted(&mut w, data).await.unwrap();
        assert_eq!(n, data.len());
        assert_eq!(w.buf, data);
        assert!(w.flushed);

        // 底层出错（连接断开）必须向上返回，不能假装写入成功。
        let mut breaking = MockWriter {
            buf: Vec::new(),
            max_chunk: 2,
            fail_after: Some(4),
            flushed: false,
        };
        let err = write_all_counted(&mut breaking, b"abcdefgh")
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(breaking.buf, b"abcd");
    }
}
