//! SOCKS5 握手解析（动态转发 D 用）：从客户端首包解析目标地址。

use jsh_core::{DomainError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocksTarget {
    IpV4([u8; 4], u16),
    Domain(String, u16),
    IpV6([u8; 16], u16),
}

impl SocksTarget {
    pub fn address(&self) -> String {
        match self {
            Self::IpV4(ip, port) => format!("{}.{}.{}.{}:{}", ip[0], ip[1], ip[2], ip[3], port),
            Self::Domain(d, port) => format!("{d}:{port}"),
            Self::IpV6(ip, port) => format!("ipv6:{port} ({} bytes)", ip.len()),
        }
    }
}

/// 解析 SOCKS5 连接请求（已通过 greeting 与 auth 阶段）。
/// 格式: VER(1) CMD(1) RSV(1) ATYP(1) ADDR(可变) PORT(2)
pub fn parse_connect_request(pkt: &[u8]) -> Result<SocksTarget> {
    if pkt.len() < 5 {
        return Err(DomainError::protocol("socks5", "请求包过短"));
    }
    if pkt[0] != 0x05 {
        return Err(DomainError::protocol("socks5", "不是 SOCKS5"));
    }
    if pkt[1] != 0x01 {
        return Err(DomainError::protocol("socks5", "仅支持 CONNECT 命令"));
    }
    let atyp = pkt[3];
    let port = u16::from_be_bytes([pkt[pkt.len() - 2], pkt[pkt.len() - 1]]);
    match atyp {
        0x01 => {
            if pkt.len() < 10 {
                return Err(DomainError::protocol("socks5", "IPv4 地址长度不足"));
            }
            let ip = [pkt[4], pkt[5], pkt[6], pkt[7]];
            Ok(SocksTarget::IpV4(ip, port))
        }
        0x03 => {
            let len = pkt[4] as usize;
            if pkt.len() < 5 + len + 2 {
                return Err(DomainError::protocol("socks5", "域名长度不足"));
            }
            let domain = String::from_utf8_lossy(&pkt[5..5 + len]).into_owned();
            Ok(SocksTarget::Domain(domain, port))
        }
        0x04 => {
            // VER(1)+CMD(1)+RSV(1)+ATYP(1)+IPv6(16)+PORT(2) = 22 字节。
            // 之前写成 21 会让 21 字节的畸形包通过，PORT 错取地址末字节。
            if pkt.len() < 22 {
                return Err(DomainError::protocol("socks5", "IPv6 地址长度不足"));
            }
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&pkt[4..20]);
            Ok(SocksTarget::IpV6(ip, port))
        }
        _ => Err(DomainError::protocol("socks5", "未知地址类型")),
    }
}

/// 生成 SOCKS5 greeting 响应（无认证）。
pub fn greeting_response() -> [u8; 2] {
    [0x05, 0x00]
}

/// 生成 CONNECT 成功响应（绑定地址 0.0.0.0:0）。
pub fn connect_success_response() -> [u8; 10] {
    [0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]
}

/// 生成 CONNECT 失败响应。`rep` 为 RFC 1928 §6 定义的错误码，例如：
/// `0x01` 通用失败、`0x05` 连接被拒绝、`0x07` 命令不支持、`0x08` 地址类型不支持。
pub fn connect_error_response(rep: u8) -> [u8; 10] {
    [0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0]
}

/// 生成 greeting 阶段的"无可接受认证方法"响应（RFC 1928：`0xFF`）。
pub fn no_acceptable_methods_response() -> [u8; 2] {
    [0x05, 0xFF]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ipv4() {
        let pkt = [0x05, 0x01, 0x00, 0x01, 192, 168, 1, 10, 0x1f, 0x90];
        assert_eq!(
            parse_connect_request(&pkt).unwrap(),
            SocksTarget::IpV4([192, 168, 1, 10], 8080)
        );
    }

    #[test]
    fn parse_domain() {
        let mut pkt = vec![0x05, 0x01, 0x00, 0x03, 7];
        pkt.extend_from_slice(b"example");
        pkt.extend_from_slice(&[0x00, 0x50]);
        assert_eq!(
            parse_connect_request(&pkt).unwrap(),
            SocksTarget::Domain("example".into(), 80)
        );
    }

    #[test]
    fn reject_non_connect() {
        let pkt = [0x05, 0x02, 0x00, 0x01, 127, 0, 0, 1, 0, 22];
        assert!(parse_connect_request(&pkt).is_err());
    }

    #[test]
    fn greeting_and_response() {
        assert_eq!(greeting_response(), [0x05, 0x00]);
        assert_eq!(connect_success_response()[0], 0x05);
        assert_eq!(connect_success_response()[1], 0x00);
        assert_eq!(no_acceptable_methods_response(), [0x05, 0xFF]);
    }

    #[test]
    fn error_response_carries_rep() {
        assert_eq!(connect_error_response(0x05)[1], 0x05);
        assert_eq!(connect_error_response(0x08)[1], 0x08);
        // 应答其余字段与成功应答一致（RSV=0, ATYP=IPv4, BND=0.0.0.0:0）
        assert_eq!(
            &connect_error_response(0x05)[2..],
            &connect_success_response()[2..]
        );
    }

    #[test]
    fn ipv6_minimum_length_is_22() {
        // 21 字节：4 头 + 16 地址 + 仅 1 字节 PORT，必须拒绝。
        let mut short = vec![0x05, 0x01, 0x00, 0x04];
        short.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8]);
        short.extend_from_slice(&[0u8; 11]);
        short.push(1); // 地址第 16 字节
        short.push(0); // PORT 高字节（缺低字节）
        assert_eq!(short.len(), 21);
        assert!(parse_connect_request(&short).is_err());

        // 22 字节：合法最小 IPv6 CONNECT，PORT=0x0050(80)。
        let mut valid = short;
        valid.push(0x50);
        assert_eq!(
            parse_connect_request(&valid).unwrap(),
            SocksTarget::IpV6(
                [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                80
            )
        );
    }
}
