//! 真 wire I/O 证据：本地假 RDP 服务器 ↔ IronRDP 现代后端完成连接发起协商。

use ironrdp_core::encode_vec;
use ironrdp_pdu::nego::{ConnectionConfirm, ResponseFlags, SecurityProtocol};
use ironrdp_pdu::x224::X224;
use jsh_rdp::{negotiate, NegotiatedSecurity};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn rdp_negotiation_wire_roundtrip() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        // 读取客户端 Connection Request（TPKT/X.224/RDP_NEG_REQ）
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).await.unwrap();
        assert!(n > 0);
        assert_eq!(buf[0], 0x03, "客户端应发送 TPKT version 3");

        // 用 IronRDP 编码一个 SSL Connection Confirm 作为应答
        let confirm = ConnectionConfirm::Response {
            flags: ResponseFlags::empty(),
            protocol: SecurityProtocol::SSL,
        };
        let bytes = encode_vec(&X224(confirm)).unwrap();
        s.write_all(&bytes).await.unwrap();
    });

    let (_stream, result) = negotiate("127.0.0.1", port).await.unwrap();
    assert_eq!(result.security, NegotiatedSecurity::Ssl);
    assert_eq!(result.protocol_bits, SecurityProtocol::SSL.bits());
    server.await.unwrap();
}
