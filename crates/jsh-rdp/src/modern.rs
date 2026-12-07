//! 现代 RDP 后端（IronRDP 纯 Rust）的连接发起阶段真实 wire I/O。
//!
//! 使用 ironrdp-pdu 编码 X.224 Connection Request（含 RDP_NEG_REQ），
//! 经 TCP 发送并读取/解码服务器的 Connection Confirm（RDP_NEG_RSP / RDP_NEG_FAILURE）。
//! 这是 RDP 连接序列的 Connection Initiation + Negotiation 阶段；
//! 其后的 TLS/CredSSP 与图形管道属于会话阶段，需真实服务器联调。

use ironrdp_core::{decode_owned, encode_vec};
use ironrdp_pdu::nego::{ConnectionConfirm, ConnectionRequest, RequestFlags, SecurityProtocol};
use ironrdp_pdu::x224::X224;
use jsh_core::{DomainError, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::info;

/// 协商结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegotiatedSecurity {
    Standard,
    Ssl,
    Hybrid,
}

/// 已完成的连接发起阶段结果。
pub struct NegotiationResult {
    pub security: NegotiatedSecurity,
    pub protocol_bits: u32,
}

impl NegotiatedSecurity {
    fn from_protocol(p: SecurityProtocol) -> Result<Self> {
        if p.contains(SecurityProtocol::HYBRID) || p.contains(SecurityProtocol::HYBRID_EX) {
            Ok(Self::Hybrid)
        } else if p.contains(SecurityProtocol::SSL) || p.contains(SecurityProtocol::RDSTLS) {
            Ok(Self::Ssl)
        } else if p.is_standard_rdp_security() {
            Ok(Self::Standard)
        } else {
            Err(DomainError::protocol(
                "rdp",
                format!("不支持的协商协议: {p}"),
            ))
        }
    }
}

/// 构造 X.224 连接请求 PDU 的字节（纯函数，可单测）。
pub fn build_connection_request(protocol: SecurityProtocol) -> Result<Vec<u8>> {
    let request = ConnectionRequest {
        nego_data: None,
        flags: RequestFlags::empty(),
        protocol,
        correlation_info: None,
    };
    encode_vec(&X224(request))
        .map_err(|e| DomainError::protocol("rdp", format!("编码连接请求失败: {e}")))
}

/// TPKT 头最小长度：4 字节头 + 至少 3 字节 X.224 TPDU。
const TPKT_MIN_LENGTH: usize = 7;

/// 解析 4 字节 TPKT 头，返回整包长度（含头本身）。
fn parse_tpkt_header(header: &[u8]) -> Result<usize> {
    if header.len() < 4 {
        return Err(DomainError::protocol("rdp", "TPKT 头不足 4 字节"));
    }
    if header[0] != 3 {
        return Err(DomainError::protocol(
            "rdp",
            format!("TPKT 版本错误: {}", header[0]),
        ));
    }
    let length = u16::from_be_bytes([header[2], header[3]]) as usize;
    if length < TPKT_MIN_LENGTH {
        return Err(DomainError::protocol(
            "rdp",
            format!("TPKT 长度无效: {length}"),
        ));
    }
    Ok(length)
}

/// 从任意 `AsyncRead` 读取一个完整的 TPKT/X.224 Connection Confirm。
///
/// `read_exact` 不依赖单次 `read` 返回的字节数，可正确处理 TCP 分片；
/// 只消费这一个 PDU（按 TPKT 长度截断），后续 PDU 留在 reader 中。
async fn read_connection_confirm<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<NegotiationResult> {
    let mut header = [0u8; 4];
    reader
        .read_exact(&mut header)
        .await
        .map_err(|e| DomainError::network("rdp", format!("读取 TPKT 头失败: {e}"), true))?;
    let length = parse_tpkt_header(&header)?;
    let mut pdu = vec![0u8; length];
    pdu[..4].copy_from_slice(&header);
    reader
        .read_exact(&mut pdu[4..])
        .await
        .map_err(|e| DomainError::network("rdp", format!("读取连接确认负载失败: {e}"), true))?;
    parse_connection_confirm(&pdu)
}

/// 解码服务器 Connection Confirm 字节（纯函数，可单测）。
pub fn parse_connection_confirm(bytes: &[u8]) -> Result<NegotiationResult> {
    let confirm: ConnectionConfirm = decode_owned(bytes)
        .map_err(|e| DomainError::protocol("rdp", format!("解码连接确认失败: {e}")))?;
    match confirm {
        ConnectionConfirm::Response { protocol, .. } => Ok(NegotiationResult {
            security: NegotiatedSecurity::from_protocol(protocol)?,
            protocol_bits: protocol.bits(),
        }),
        ConnectionConfirm::Failure { code } => Err(DomainError::protocol(
            "rdp",
            format!("服务器拒绝安全协商，失败码: {code:?}"),
        )),
    }
}

/// 连接并发起协商（真实 wire I/O）。
pub async fn negotiate(host: &str, port: u16) -> Result<(TcpStream, NegotiationResult)> {
    let mut stream = TcpStream::connect((host, port))
        .await
        .map_err(|e| DomainError::network("rdp", format!("TCP 连接失败: {e}"), true))?;

    // 请求 SSL + HYBRID（现代后端）；标准 RDP security 由 legacy 后端兜底。
    let protocol = SecurityProtocol::SSL | SecurityProtocol::HYBRID;
    let request = build_connection_request(protocol)?;
    stream
        .write_all(&request)
        .await
        .map_err(|e| DomainError::network("rdp", format!("发送连接请求失败: {e}"), true))?;

    // 按 TPKT 长度读满一个完整 PDU，兼容 TCP 分片与后续 PDU 合并到达。
    let result = read_connection_confirm(&mut stream).await?;
    info!(
        "RDP 协商完成: security={:?} bits=0x{:08X}",
        result.security, result.protocol_bits
    );
    Ok((stream, result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    /// 模拟 TCP 分片：每次 poll_read 最多返回 `chunk` 字节。
    struct ChunkedReader<'a> {
        data: &'a [u8],
        pos: usize,
        chunk: usize,
    }

    impl AsyncRead for ChunkedReader<'_> {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let remaining = &this.data[this.pos..];
            let n = remaining.len().min(this.chunk).min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            this.pos += n;
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn parse_tpkt_header_validates_version_and_length() {
        assert_eq!(parse_tpkt_header(&[3, 0, 0, 11]).unwrap(), 11);
        assert!(parse_tpkt_header(&[3, 0]).is_err(), "头不足 4 字节");
        assert!(parse_tpkt_header(&[2, 0, 0, 11]).is_err(), "版本必须为 3");
        assert!(parse_tpkt_header(&[3, 0, 0, 6]).is_err(), "长度不得小于 7");
    }

    #[tokio::test]
    async fn read_confirm_handles_fragmentation_and_leaves_trailing_pdu() {
        let confirm = ConnectionConfirm::Response {
            flags: ironrdp_pdu::nego::ResponseFlags::empty(),
            protocol: SecurityProtocol::SSL,
        };
        let pdu = encode_vec(&X224(confirm)).unwrap();
        let total = pdu.len();
        let mut stream_bytes = pdu.clone();
        stream_bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

        // 1 字节一片：强制 TPKT 头和负载都被拆多次 read。
        let mut reader = ChunkedReader {
            data: &stream_bytes,
            pos: 0,
            chunk: 1,
        };
        let result = read_connection_confirm(&mut reader).await.unwrap();
        assert_eq!(result.security, NegotiatedSecurity::Ssl);
        assert_eq!(reader.pos, total, "只应消费一个 TPKT PDU");
        assert_eq!(&stream_bytes[reader.pos..], &[0xDE, 0xAD, 0xBE, 0xEF]);

        // 一次全部到达（与后续 PDU 合并）时同样只消费一个 PDU。
        let mut reader = ChunkedReader {
            data: &stream_bytes,
            pos: 0,
            chunk: stream_bytes.len(),
        };
        let result = read_connection_confirm(&mut reader).await.unwrap();
        assert_eq!(result.security, NegotiatedSecurity::Ssl);
        assert_eq!(reader.pos, total);
    }

    #[test]
    fn build_request_has_x224_tpkt_header() {
        let bytes =
            build_connection_request(SecurityProtocol::SSL | SecurityProtocol::HYBRID).unwrap();
        // TPKT: version 0x03, reserved 0x00, length 大端。
        assert_eq!(bytes[0], 0x03, "TPKT 版本应为 3");
        assert_eq!(bytes[1], 0x00, "TPKT 保留字节");
        let len = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
        assert_eq!(len, bytes.len(), "TPKT 长度应与 PDU 一致");
        assert!(len >= 11, "应包含 X.224 + RDP_NEG_REQ");
    }

    #[test]
    fn parse_confirm_ssl() {
        // 用 IronRDP 自己编码一个 Response 作为测试输入（往返验证）。
        let confirm = ConnectionConfirm::Response {
            flags: ironrdp_pdu::nego::ResponseFlags::empty(),
            protocol: SecurityProtocol::SSL,
        };
        let bytes = encode_vec(&X224(confirm)).unwrap();
        let result = parse_connection_confirm(&bytes).unwrap();
        assert_eq!(result.security, NegotiatedSecurity::Ssl);
        assert_eq!(result.protocol_bits, SecurityProtocol::SSL.bits());
    }

    #[test]
    fn parse_confirm_hybrid() {
        let confirm = ConnectionConfirm::Response {
            flags: ironrdp_pdu::nego::ResponseFlags::empty(),
            protocol: SecurityProtocol::HYBRID,
        };
        let bytes = encode_vec(&X224(confirm)).unwrap();
        assert_eq!(
            parse_connection_confirm(&bytes).unwrap().security,
            NegotiatedSecurity::Hybrid
        );
    }

    #[test]
    fn parse_confirm_failure_is_error() {
        let confirm = ConnectionConfirm::Failure {
            code: ironrdp_pdu::nego::FailureCode::SSL_REQUIRED_BY_SERVER,
        };
        let bytes = encode_vec(&X224(confirm)).unwrap();
        assert!(parse_connection_confirm(&bytes).is_err());
    }
}
