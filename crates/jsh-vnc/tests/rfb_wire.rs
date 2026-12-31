//! 真 wire I/O 证据：本地假 RFB 服务器 ↔ VncClient
//! 覆盖 None / VNC-Auth(DES 挑战) / VeNCrypt(Plain 用户名+密码) 三条认证路径。

use std::time::Duration;

use std::sync::Arc;

use flate2::{Compress, Compression, FlushCompress};
use jsh_vnc::{VncClient, VncCredentials, VncTlsPolicy};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

/// 通用：完成 ServerInit + 像素格式/编码协商段（ClientInit 之后的部分）。
/// 泛型以同时支持明文 TCP 与 VeNCrypt TLS 升级后的流。
async fn server_init_block<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S) {
    server_init_block_wh(s, 2, 1).await
}

/// 可指定帧缓冲尺寸的 ServerInit；同时校验客户端声明了新增的 ZRLE/Tight 与伪编码。
async fn server_init_block_wh<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, w: u16, h: u16) {
    server_init_block_with_name(s, w, h, &[]).await
}

async fn server_init_block_with_name<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    w: u16,
    h: u16,
    name: &[u8],
) {
    let mut init = [0u8; 1];
    s.read_exact(&mut init).await.unwrap();
    let mut si = Vec::new();
    si.extend_from_slice(&w.to_be_bytes()); // width
    si.extend_from_slice(&h.to_be_bytes()); // height
    si.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0]);
    si.extend_from_slice(&(name.len() as u32).to_be_bytes()); // name length
    si.extend_from_slice(name);
    s.write_all(&si).await.unwrap();
    let mut pf = [0u8; 20];
    s.read_exact(&mut pf).await.unwrap();
    assert_eq!(pf[0], 0, "应为 SetPixelFormat");
    let mut enc_hdr = [0u8; 4];
    s.read_exact(&mut enc_hdr).await.unwrap();
    assert_eq!(enc_hdr[0], 2, "应为 SetEncodings");
    let n = u16::from_be_bytes([enc_hdr[2], enc_hdr[3]]) as usize;
    let mut encs = vec![0u8; n * 4];
    s.read_exact(&mut encs).await.unwrap();
    let declared: Vec<i32> = encs
        .chunks_exact(4)
        .map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    for id in [0, 1, 2, 5, 7, 16, -223, -308, -312, -313, -256, -512] {
        assert!(
            declared.contains(&id),
            "SetEncodings 应声明编码 {id}: {declared:?}"
        );
    }
    // Cursor(-239) 故意不声明：本地光标 + 真机兼容性；解析能力仍保留。
    assert!(
        !declared.contains(&-239),
        "SetEncodings 不应声明 Cursor(-239): {declared:?}"
    );
}

/// 用 zlib（Z_SYNC_FLUSH）压缩一段 RFB 压缩数据，模拟持续 zlib 流。
fn zlib_chunk(data: &[u8]) -> Vec<u8> {
    let mut comp = Compress::new(Compression::default(), true);
    let mut out = Vec::with_capacity(data.len() + 64);
    comp.compress_vec(data, &mut out, FlushCompress::Sync)
        .unwrap();
    out
}

/// 测试内嵌 JPEG fixture 用的极简 base64 解码器。
fn b64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1u32 << bits) - 1;
        }
    }
    out
}

/// Pillow 生成的 1x1 纯红 JPEG（quality=95, subsampling=0），632 字节。
const RED_1X1_JPEG: &str = "\
/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAIBAQEBAQIBAQECAgICAgQDAgICAgUEBAMEBgUGBgYFBgYGBwkIBgcJBwYGCAsICQoKCgoKBggLDAsKDAkKCgr/2wBDAQICAgICAgUDAwUKBwYHCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgr/wAARCAABAAEDAREAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD4vr+Uz/fw/9k=";

/// Tight 的 1~3 字节紧凑长度编码（JPEG 数据长度用）。
fn compact_len(mut n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            return out;
        }
    }
}

#[tokio::test]
async fn vnc_handshake_and_raw_frame_decode() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();

        // 1. 服务器版本
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();

        // 2. 安全类型列表：[1] = None
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        assert_eq!(sel[0], 1, "客户端应选择 None 安全类型");

        // 3. 安全结果 = 0 (OK)
        s.write_all(&[0, 0, 0, 0]).await.unwrap();

        server_init_block(&mut s).await;

        // 读 FramebufferUpdateRequest
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();
        assert_eq!(req[0], 3, "应为 FramebufferUpdateRequest");

        // 发送一帧 Raw 更新：2 个像素，BGRX 小端
        let mut update = Vec::new();
        update.push(0); // FramebufferUpdate
        update.push(0); // padding
        update.extend_from_slice(&1u16.to_be_bytes()); // 1 个矩形
        update.extend_from_slice(&0u16.to_be_bytes()); // x
        update.extend_from_slice(&0u16.to_be_bytes()); // y
        update.extend_from_slice(&2u16.to_be_bytes()); // w
        update.extend_from_slice(&1u16.to_be_bytes()); // h
        update.extend_from_slice(&0i32.to_be_bytes()); // Raw 编码
        update.extend_from_slice(&[0, 0, 255, 0]); // 红
        update.extend_from_slice(&[0, 255, 0, 0]); // 绿
        s.write_all(&update).await.unwrap();

        tokio::time::sleep(Duration::from_millis(300)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    assert_eq!(client.framebuffer.width, 2);
    assert_eq!(client.framebuffer.height, 1);

    client.request_full_update().await.unwrap();
    let rects = client.read_update().await.unwrap();
    assert_eq!(rects, 1, "应处理 1 个矩形");

    let rgba = client.framebuffer.rgba();
    assert_eq!(rgba.len(), 8);
    assert_eq!(&rgba[0..4], &[255, 0, 0, 255], "第一像素应为红色");
    assert_eq!(&rgba[4..8], &[0, 255, 0, 255], "第二像素应为绿色");

    server.await.unwrap();
}

#[tokio::test]
async fn vnc_handshake_drains_long_desktop_name_without_desync() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();

        // 桌面名远大于 4096：客户端必须排空剩余字节，否则会把名称尾部当成
        // SetPixelFormat/SetEncodings 或后续帧数据导致协议错位。
        let long_name: Vec<u8> = (0..5000).map(|i| b'a' + (i % 26) as u8).collect();
        server_init_block_with_name(&mut s, 1, 1, &long_name).await;

        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();
        assert_eq!(req[0], 3, "应为 FramebufferUpdateRequest");
        let mut update = Vec::new();
        update.push(0);
        update.push(0);
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&0i32.to_be_bytes());
        update.extend_from_slice(&[0, 0, 255, 0]);
        s.write_all(&update).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    assert_eq!(client.framebuffer.width, 1);
    assert_eq!(client.framebuffer.height, 1);
    client.request_full_update().await.unwrap();
    let rects = client.read_update().await.unwrap();
    assert_eq!(rects, 1);
    assert_eq!(&client.framebuffer.rgba()[0..4], &[255, 0, 0, 255]);
    server.await.unwrap();
}

/// VNC-Auth（类型 2，DES 挑战-应答）wire 测试：
/// 假服务器发 16 字节挑战，校验客户端应答与独立 DES 实现一致。
#[tokio::test]
async fn vnc_auth_des_challenge_wire() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();

        // 安全类型：[2] = VNC Auth
        s.write_all(&[1, 2]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        assert_eq!(sel[0], 2, "客户端应选择 VNC Auth");

        // 挑战 16 字节
        let challenge: Vec<u8> = (0..16).collect();
        s.write_all(&challenge).await.unwrap();
        let mut response = [0u8; 16];
        s.read_exact(&mut response).await.unwrap();
        // 独立参考值（pyDes + RFB 位反转密钥）：
        assert_eq!(
            response,
            [
                0xb8, 0x66, 0x92, 0x41, 0x25, 0xc8, 0xee, 0xbb, 0x9d, 0xeb, 0xc1, 0xdb, 0x61, 0xc5,
                0x38, 0xe2,
            ],
            "DES 挑战应答应与参考实现一致"
        );

        // 认证结果 OK
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block(&mut s).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let creds = VncCredentials {
        username: None,
        password: Some("password".into()),
    };
    VncClient::connect("127.0.0.1", port, &creds).await.unwrap();
    server.await.unwrap();
}

/// VeNCrypt Plain（用户名+密码）wire 测试。
#[tokio::test]
async fn vencrypt_plain_wire() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();

        // 安全类型：[19] = VeNCrypt
        s.write_all(&[1, 19]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        assert_eq!(sel[0], 19, "客户端应选择 VeNCrypt");

        // VeNCrypt 版本：无版本字节（0），客户端应回 0x0002
        s.write_all(&[0x00]).await.unwrap();
        let mut cver = [0u8; 2];
        s.read_exact(&mut cver).await.unwrap();
        assert_eq!(cver, [0x00, 0x02], "客户端 VeNCrypt 版本应为 0x0002");

        // 子类型列表：仅 Plain(256)
        s.write_all(&1u16.to_be_bytes()).await.unwrap();
        s.write_all(&256u32.to_be_bytes()).await.unwrap();

        // 客户端选择子类型
        let mut chosen = [0u8; 4];
        s.read_exact(&mut chosen).await.unwrap();
        assert_eq!(chosen, 256u32.to_be_bytes(), "应选择 Plain(256)");

        // 用户名 (u32 len + bytes) + 密码
        let mut ulen = [0u8; 4];
        s.read_exact(&mut ulen).await.unwrap();
        let ulen = u32::from_be_bytes(ulen) as usize;
        let mut uname = vec![0u8; ulen];
        s.read_exact(&mut uname).await.unwrap();
        assert_eq!(String::from_utf8(uname).unwrap(), "vncadmin");

        let mut plen = [0u8; 4];
        s.read_exact(&mut plen).await.unwrap();
        let plen = u32::from_be_bytes(plen) as usize;
        let mut pass = vec![0u8; plen];
        s.read_exact(&mut pass).await.unwrap();
        assert_eq!(String::from_utf8(pass).unwrap(), "s3cret");

        // 认证结果 OK
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block(&mut s).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let creds = VncCredentials {
        username: Some("vncadmin".into()),
        password: Some("s3cret".into()),
    };
    VncClient::connect("127.0.0.1", port, &creds).await.unwrap();
    server.await.unwrap();
}

/// 指针/键盘事件 wire 测试（None 安全类型直连）。
#[tokio::test]
async fn vnc_input_events_wire() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block(&mut s).await;

        // PointerEvent (6B)
        let mut pe = [0u8; 6];
        s.read_exact(&mut pe).await.unwrap();
        assert_eq!(pe[0], 5, "应为 PointerEvent");
        assert_eq!(pe[1], 1, "左键按下");
        assert_eq!(&pe[2..4], &10u16.to_be_bytes(), "x=10");
        assert_eq!(&pe[4..6], &20u16.to_be_bytes(), "y=20");

        // KeyEvent (8B)
        let mut ke = [0u8; 8];
        s.read_exact(&mut ke).await.unwrap();
        assert_eq!(ke[0], 4, "应为 KeyEvent");
        assert_eq!(ke[1], 1, "按下");
        assert_eq!(&ke[4..8], &0xff61u32.to_be_bytes(), "keysym F1");
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.send_pointer_event(10, 20, 1).await.unwrap();
    client.send_key_event(0xff61, true).await.unwrap();
    server.await.unwrap();
}

// ─── VeNCrypt TLS 子类型 + 证书策略 wire 证据 ────────────────────────────
// 本地自签证书（SAN: 127.0.0.1 / localhost），仅用于测试。
// 默认 AcceptAny 会接受它；Pinned 用同一份 DER 也会接受；SystemRoots 应拒绝。

const TEST_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIC1DCCAbygAwIBAgIUQ8W8ZvFXmfjkaoAYI1E4SAUcUjAwDQYJKoZIhvcNAQEL
BQAwFDESMBAGA1UEAwwJMTI3LjAuMC4xMB4XDTI2MTExOTA1MTAzNloXDTM2MTEx
NzA1MTAzNlowFDESMBAGA1UEAwwJMTI3LjAuMC4xMIIBIjANBgkqhkiG9w0BAQEF
AAOCAQ8AMIIBCgKCAQEA33mmPIInFSQsTvxNSPrf+E8cO2fOGDwWzYRypEwt3yY6
hh5Bk57APOpsIVHRtEcueKCPLsWk7rzjigBOz+mfSae9dufjZmDZ9Kj5ujV2ykhL
tswXH9Ndqwxcak+PsyBxsFuZDSvfcVZpBS6WO4gzpVXEa3EC4F5iTqYOPI0Yw611
fhDurf/fp2gOzQQ1Jee0hm7spqKc7XybPwf3thoLuum9+RODN30O9pAmbPqLlcho
2QGkAU4EkaxTvKGTvKADsp+Fv4OxB1dwGkOz7UGUDUHkGJFdDapCPLy+ccUSMC/G
PCbAKLRAwv9yv1voz8xJQzHRsYIX1L7OsE7vPb16mwIDAQABox4wHDAaBgNVHREE
EzARhwR/AAABgglsb2NhbGhvc3QwDQYJKoZIhvcNAQELBQADggEBABDQ+WT7a+66
JPnidj1bUz91LyeR2s1GKIFXJLG/XNGa76TS8E+IZZ/wLE1mog/TgOMq70FQ1lrg
NGW9jwlHZ/e3bhukTicYCrAqkZQSJQswb+Q6xfOCuSOn6Lu6d1quoTONXI69lhd7
8LImjd6Yu3kiU3JmUANW8xzl/i+iBZqb3UP1hQzsz+/GlFpAqQVTURDQILdke2of
nIXz8pEjPVsr+HTEOJ+xSS1wN3YQRQu7+jqI9L6xgW8tbHt4yeSsZpuVztfL52ya
/0b4PzvbX3+B6EYWCe3n0E3nKR+sw32mVwl7ofESwtRzCXlHJGBrQ3ssnI4XED+H
J2pPKmkb4g4=
-----END CERTIFICATE-----";

const TEST_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDfeaY8gicVJCxO
/E1I+t/4Txw7Z84YPBbNhHKkTC3fJjqGHkGTnsA86mwhUdG0Ry54oI8uxaTuvOOK
AE7P6Z9Jp7125+NmYNn0qPm6NXbKSEu2zBcf012rDFxqT4+zIHGwW5kNK99xVmkF
LpY7iDOlVcRrcQLgXmJOpg48jRjDrXV+EO6t/9+naA7NBDUl57SGbuymopztfJs/
B/e2Ggu66b35E4M3fQ72kCZs+ouVyGjZAaQBTgSRrFO8oZO8oAOyn4W/g7EHV3Aa
Q7PtQZQNQeQYkV0NqkI8vL5xxRIwL8Y8JsAotEDC/3K/W+jPzElDMdGxghfUvs6w
Tu89vXqbAgMBAAECggEAA7TpRu6nuaGtzP+W7pSGKE1zng+ywGR85Hilob9pl8TZ
ZEGjN9DG19eNTSBQh5HfFTjtWTEn+683x6FwAozES7RcZAw1vDbi1ppGxZat5fa0
a5gT4sevsYy3POZyvCqTw+eW6DOFhqIH2deWE3fX+Zbobkz9VkH7labXhjWn/EPw
5sNQtjh5zooUwubQGG0jJM7OVCPgkILHESJ3HjOyf9/DXZElxLQlYlyAc7EFlCpi
wGQZrZOWxq1hTXRbTLzb+k4s7fPtikN5br5Akz6NHVWk6/nn3P/voQo430T3Buzh
kTkFXs/05bC+lhmvukdlLHSr1rOW/2T2V7DC1Of9zQKBgQD7+zYIo98gabA0YxOf
1WkHBu6GFd8PWxfSxbxCmCiv64Cv/XxJkAFJGr1IjfKFa3GrqDLGpzm3DnZ6DGuY
E9ye2YRUyDq6vpYFpXaLSPVgPOMgDOgAtt+Lg8r3cbYYeDqW9zhUO2NI43yhvSef
yMP9pkxoqd47pBSqal/arb5sXwKBgQDjCg255dT4pzn9/p5+zolQVocoqhI9z0bv
Mg5kwVbcOKJb5VkpaHuiaef6+SGdVoUO+oUq0HuC8sdTVVb43azAJTVW8is+QYu0
zvKjgzYJFtGlkw/JmnvILcwH+kOkiA3wEzAc6mfHRxVaI7cFtIm9OzLiZCGYdopA
8e/WKWvbRQKBgQDOgRDGQe4hNRxHwo6ZpZ7+OEsQLipw/jlm7dAcT3DAw2LiV/4c
l1zGWZiYNmRzvRsaD60VKoTdJYgo+7bNmjFrKV4O0U14L6rpE7Iz8eXOKfgFEy6r
LzPCtY6H/XO7WATEJfTO6yCx4mUIc+leRH2CiWADQnszK4QYKTdHEq6FRwKBgEtE
xv4tWujAj/JL2oHRuSZAOXjawUdqk2qzXqA6lLBXukPbCi83K13R3I2Q0HsX9u7b
URC7o2brU/eloDrLSv08mK1lhb6S/l0ICtr4og5rWT+aPK6qn4Ti4fR3HLvMO0qv
IdFESPmA8Gw80O18R/nLSXhSl+yyx+z2CHwoqVA9AoGBAJAVIv5ZOcA2OA2BN5CL
EIxNaLSI4qvvzl9UYzJpnhpsY8jWav85F89cn0U1YZZ6fYIl2dNn0np3gkvaIHsi
+8KitR+dvBEemzKIFQEaYvdDmkE6D8jEt3k7qiWPuGdSnb4Fe9cXV5WF+Hj9ohGE
QkmgTA1Nzye2GqK6q2yTTJyi
-----END PRIVATE KEY-----";

/// 极简 PEM → DER（避免为测试引入额外依赖）。
fn pem_der(pem: &str) -> Vec<u8> {
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for ch in body.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1u32 << bits) - 1;
        }
    }
    out
}

fn test_tls_acceptor() -> tokio_rustls::TlsAcceptor {
    let cert = rustls_pki_types::CertificateDer::from(pem_der(TEST_CERT_PEM));
    let key = rustls_pki_types::PrivatePkcs8KeyDer::from(pem_der(TEST_KEY_PEM));
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(rustls::ALL_VERSIONS)
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key.into())
    .unwrap();
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

/// 假服务器：完成版本/安全类型/VeNCrypt 子类型协商并升级到 TLS，
/// 重发子类型得到确认后返回加密流给各测试执行具体认证交换。
async fn vencrypt_tls_negotiate(
    mut s: tokio::net::TcpStream,
    subtype: u32,
) -> tokio_rustls::server::TlsStream<tokio::net::TcpStream> {
    s.write_all(b"RFB 003.008\n").await.unwrap();
    let mut ver = [0u8; 12];
    s.read_exact(&mut ver).await.unwrap();
    s.write_all(&[1, 19]).await.unwrap();
    let mut sel = [0u8; 1];
    s.read_exact(&mut sel).await.unwrap();
    assert_eq!(sel[0], 19, "客户端应选择 VeNCrypt");

    s.write_all(&[0x00]).await.unwrap();
    let mut cver = [0u8; 2];
    s.read_exact(&mut cver).await.unwrap();
    assert_eq!(cver, [0, 2], "客户端 VeNCrypt 版本应为 0x0002");

    s.write_all(&1u16.to_be_bytes()).await.unwrap();
    s.write_all(&subtype.to_be_bytes()).await.unwrap();
    let mut chosen = [0u8; 4];
    s.read_exact(&mut chosen).await.unwrap();
    assert_eq!(
        u32::from_be_bytes(chosen),
        subtype,
        "客户端应选择服务器提供的 VeNCrypt 子类型"
    );

    // X509 家族：TLS 握手前服务器发送证书链；客户端应正确跳过。
    if matches!(subtype, 260..=262) {
        let der = pem_der(TEST_CERT_PEM);
        s.write_all(&1u32.to_be_bytes()).await.unwrap();
        s.write_all(&(der.len() as u32).to_be_bytes())
            .await
            .unwrap();
        s.write_all(&der).await.unwrap();
    }

    let mut tls = test_tls_acceptor().accept(s).await.unwrap();
    let mut resent = [0u8; 4];
    tls.read_exact(&mut resent).await.unwrap();
    assert_eq!(u32::from_be_bytes(resent), subtype, "TLS 后应重发子类型");
    tls.write_all(&0u32.to_be_bytes()).await.unwrap();
    tls
}

/// X509Vnc(261)：仅密码凭证时也必须选中并走 VNC DES 挑战应答。
#[tokio::test]
async fn vencrypt_x509_vnc_uses_des_auth() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut tls = vencrypt_tls_negotiate(s, 261).await;

        let challenge: Vec<u8> = (0..16).collect();
        tls.write_all(&challenge).await.unwrap();
        let mut response = [0u8; 16];
        tls.read_exact(&mut response).await.unwrap();
        assert_eq!(
            response,
            [
                0xb8, 0x66, 0x92, 0x41, 0x25, 0xc8, 0xee, 0xbb, 0x9d, 0xeb, 0xc1, 0xdb, 0x61, 0xc5,
                0x38, 0xe2,
            ],
            "X509Vnc 必须走 DES 挑战应答，而不是明文用户名/密码"
        );
        tls.write_all(&0u32.to_be_bytes()).await.unwrap();
        server_init_block(&mut tls).await;
    });

    let creds = VncCredentials {
        username: None,
        password: Some("password".into()),
    };
    let policy = VncTlsPolicy::Pinned(vec![pem_der(TEST_CERT_PEM)]);
    VncClient::connect_with_policy("127.0.0.1", port, &creds, policy)
        .await
        .unwrap();
    server.await.unwrap();
}

/// TlsVnc(258)：用户名+密码齐全但服务器只提供 Vnc 家族时也能连接。
#[tokio::test]
async fn vencrypt_tls_vnc_accepts_user_password_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut tls = vencrypt_tls_negotiate(s, 258).await;

        let challenge: Vec<u8> = (0..16).collect();
        tls.write_all(&challenge).await.unwrap();
        let mut response = [0u8; 16];
        tls.read_exact(&mut response).await.unwrap();
        assert_eq!(
            response,
            [
                0xb8, 0x66, 0x92, 0x41, 0x25, 0xc8, 0xee, 0xbb, 0x9d, 0xeb, 0xc1, 0xdb, 0x61, 0xc5,
                0x38, 0xe2,
            ]
        );
        tls.write_all(&0u32.to_be_bytes()).await.unwrap();
        server_init_block(&mut tls).await;
    });

    let creds = VncCredentials {
        username: Some("vncadmin".into()),
        password: Some("password".into()),
    };
    let policy = VncTlsPolicy::Pinned(vec![pem_der(TEST_CERT_PEM)]);
    VncClient::connect_with_policy("127.0.0.1", port, &creds, policy)
        .await
        .unwrap();
    server.await.unwrap();
}

/// X509None(260)：无凭证 → 匿名 TLS，客户端不应发送任何认证数据。
#[tokio::test]
async fn vencrypt_x509_none_is_anonymous() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut tls = vencrypt_tls_negotiate(s, 260).await;

        let mut peek = [0u8; 8];
        let no_creds = tokio::time::timeout(Duration::from_millis(80), tls.read(&mut peek))
            .await
            .is_err();
        assert!(no_creds, "None 子类型不应发送用户名/密码/挑战应答");
        tls.write_all(&0u32.to_be_bytes()).await.unwrap();
        server_init_block(&mut tls).await;
    });

    let policy = VncTlsPolicy::Pinned(vec![pem_der(TEST_CERT_PEM)]);
    VncClient::connect_with_policy(
        "127.0.0.1",
        port,
        &VncCredentials::default(),
        policy,
    )
    .await
    .unwrap();
    server.await.unwrap();
}

/// Pinned 策略：固定到服务器的自签证书时握手成功。
#[tokio::test]
async fn vencrypt_pinned_cert_policy_succeeds() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut tls = vencrypt_tls_negotiate(s, 257).await;
        tls.write_all(&0u32.to_be_bytes()).await.unwrap(); // SecurityResult
        server_init_block(&mut tls).await;
    });

    let policy = VncTlsPolicy::Pinned(vec![pem_der(TEST_CERT_PEM)]);
    VncClient::connect_with_policy("127.0.0.1", port, &VncCredentials::default(), policy)
        .await
        .unwrap();
    server.await.unwrap();
}

/// SystemRoots 策略：自签证书不在系统根中，握手必须失败（证明策略确实生效）。
#[tokio::test]
async fn vencrypt_system_roots_policy_rejects_self_signed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let Ok((mut s, _)) = listener.accept().await else {
            return;
        };
        // 必须先完成 RFB/VeNCrypt 协商，客户端才会进入 TLS 握手。
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        let _ = s.read_exact(&mut ver).await;
        s.write_all(&[1, 19]).await.unwrap();
        let mut sel = [0u8; 1];
        let _ = s.read_exact(&mut sel).await;
        s.write_all(&[0]).await.unwrap();
        let mut cver = [0u8; 2];
        let _ = s.read_exact(&mut cver).await;
        s.write_all(&1u16.to_be_bytes()).await.unwrap();
        s.write_all(&257u32.to_be_bytes()).await.unwrap(); // TlsNone
        let mut chosen = [0u8; 4];
        let _ = s.read_exact(&mut chosen).await;
        let _ = test_tls_acceptor().accept(s).await; // 客户端会因证书不被信任而拒绝
    });

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        VncClient::connect_with_policy(
            "127.0.0.1",
            port,
            &VncCredentials::default(),
            VncTlsPolicy::SystemRoots,
        ),
    )
    .await;
    assert!(result.is_ok(), "连接流程不应超时");
    assert!(result.unwrap().is_err(), "系统根策略不应接受本地自签证书");
    server.abort();
}

// ─── RFB 4.x 与新增编码的端到端 wire 证据 ────────────────────────────────

/// RFB 4.0 服务器：客户端应识别版本号并回落到 3.8 完成握手，不报错。
#[tokio::test]
async fn vnc_rfb4_handshake_falls_back_to_38() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 004.000\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        assert_eq!(&ver, b"RFB 003.008\n", "应向 4.0 服务器回落至 3.8");
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        assert_eq!(sel[0], 1);
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block(&mut s).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    server.await.unwrap();
}

/// ZRLE：solid tile（subencoding=1 + CPIXEL 红）经 zlib 压缩后解码为红色像素。
#[tokio::test]
async fn vnc_zrle_frame_decode() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block_wh(&mut s, 2, 2).await;

        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();

        // ZRLE tile：subencoding=1（单色），CPIXEL = [B=0,G=0,R=255]。
        let compressed = zlib_chunk(&[1u8, 0, 0, 255]);
        let mut update = Vec::new();
        update.extend_from_slice(&[0, 0]); // FramebufferUpdate + padding
        update.extend_from_slice(&1u16.to_be_bytes()); // 1 rect
        update.extend_from_slice(&0u16.to_be_bytes()); // x
        update.extend_from_slice(&0u16.to_be_bytes()); // y
        update.extend_from_slice(&2u16.to_be_bytes()); // w
        update.extend_from_slice(&2u16.to_be_bytes()); // h
        update.extend_from_slice(&16i32.to_be_bytes()); // ZRLE
        update.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
        update.extend_from_slice(&compressed);
        s.write_all(&update).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.request_full_update().await.unwrap();
    assert_eq!(client.read_update().await.unwrap(), 1);
    let rgba = client.framebuffer.rgba();
    assert_eq!(rgba.len(), 16);
    assert_eq!(&rgba[0..4], &[255, 0, 0, 255]);
    assert_eq!(&rgba[12..16], &[255, 0, 0, 255]);
    server.await.unwrap();
}

/// Tight：FillCompression（整块单色）+ BasicCompression/CopyFilter（zlib 压缩）两种子编码。
#[tokio::test]
async fn vnc_tight_frame_decode() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block_wh(&mut s, 4, 4).await;

        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();

        // 4 TPIXEL（[R,G,B]）：红/绿/蓝/白。dataSize=12，走 compact 长度 + zlib。
        let compressed = zlib_chunk(&[
            255, 0, 0, // 红
            0, 255, 0, // 绿
            0, 0, 255, // 蓝
            255, 255, 255, // 白
        ]);
        let mut update = Vec::new();
        update.extend_from_slice(&[0, 0]);
        update.extend_from_slice(&2u16.to_be_bytes()); // 2 rects
                                                       // rect1：FillCompression，TPIXEL 红填满 4x4。
        update.extend_from_slice(&0u16.to_be_bytes()); // x
        update.extend_from_slice(&0u16.to_be_bytes()); // y
        update.extend_from_slice(&4u16.to_be_bytes()); // w
        update.extend_from_slice(&4u16.to_be_bytes()); // h
        update.extend_from_slice(&7i32.to_be_bytes()); // Tight
        update.extend_from_slice(&[0x80, 255, 0, 0]); // control=Fill, TPIXEL 红
                                                      // rect2：BasicCompression stream 0 / CopyFilter，覆盖第一行。
        update.extend_from_slice(&0u16.to_be_bytes()); // x
        update.extend_from_slice(&0u16.to_be_bytes()); // y
        update.extend_from_slice(&4u16.to_be_bytes()); // w
        update.extend_from_slice(&1u16.to_be_bytes()); // h
        update.extend_from_slice(&7i32.to_be_bytes()); // Tight
        update.extend_from_slice(&[0x00]); // control=Basic(stream 0, no filter)
        update.extend_from_slice(&[compressed.len() as u8]); // compact 长度（<128）
        update.extend_from_slice(&compressed);
        s.write_all(&update).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.request_full_update().await.unwrap();
    assert_eq!(client.read_update().await.unwrap(), 2);
    let rgba = client.framebuffer.rgba();
    assert_eq!(&rgba[0..4], &[255, 0, 0, 255], "红");
    assert_eq!(&rgba[4..8], &[0, 255, 0, 255], "绿");
    assert_eq!(&rgba[8..12], &[0, 0, 255, 255], "蓝");
    assert_eq!(&rgba[12..16], &[255, 255, 255, 255], "白");
    assert_eq!(
        &rgba[16..20],
        &[255, 0, 0, 255],
        "FillCompression 第二行仍为红"
    );
    server.await.unwrap();
}

/// Tight JPEG 子编码：真实 1x1 红色 JPEG 经 wire 解码为红色 BGRX 像素。
#[tokio::test]
async fn vnc_tight_jpeg_frame_decode() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block_wh(&mut s, 1, 1).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();

        let jpeg = b64_decode(RED_1X1_JPEG);
        let mut update = Vec::new();
        update.extend_from_slice(&[0, 0]);
        update.extend_from_slice(&1u16.to_be_bytes()); // 1 rect
        update.extend_from_slice(&0u16.to_be_bytes()); // x
        update.extend_from_slice(&0u16.to_be_bytes()); // y
        update.extend_from_slice(&1u16.to_be_bytes()); // w
        update.extend_from_slice(&1u16.to_be_bytes()); // h
        update.extend_from_slice(&7i32.to_be_bytes()); // Tight
        update.extend_from_slice(&[0x90]); // bits 7-4 = 1001 → JPEG
        update.extend_from_slice(&compact_len(jpeg.len()));
        update.extend_from_slice(&jpeg);
        s.write_all(&update).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.request_full_update().await.unwrap();
    assert_eq!(client.read_update().await.unwrap(), 1);
    let rgba = client.framebuffer.rgba();
    assert_eq!(rgba.len(), 4);
    // JPEG 有损：红通道可能是 254，用容差断言。
    assert!(
        rgba[0] >= 250 && rgba[1] <= 5 && rgba[2] <= 5 && rgba[3] == 255,
        "JPEG 解码应为近似纯红像素: {rgba:?}"
    );
    server.await.unwrap();
}

/// 损坏的 JPEG 必须给出明确解码错误，而不是静默输出乱码或声称"未实现"。
#[tokio::test]
async fn vnc_tight_jpeg_malformed_reports_decode_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block_wh(&mut s, 1, 1).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();

        let mut update = Vec::new();
        update.extend_from_slice(&[0, 0]);
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&7i32.to_be_bytes());
        update.extend_from_slice(&[0x90]);
        update.extend_from_slice(&compact_len(2));
        update.extend_from_slice(&[0xff, 0xd8]); // 只有 SOI，无法解码
        s.write_all(&update).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.request_full_update().await.unwrap();
    let err = client.read_update().await.unwrap_err().to_string();
    assert!(
        err.contains("JPEG 解码失败"),
        "应明确报告 JPEG 解码失败: {err}"
    );
    assert!(!err.contains("未实现"), "不应再声称 JPEG 未实现: {err}");
    server.await.unwrap();
}

/// RRE(2)：背景色 + 子矩形应正确解码，子矩形坐标相对本矩形。
#[tokio::test]
async fn vnc_rre_frame_decode() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block_wh(&mut s, 4, 2).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();

        let mut update = Vec::new();
        update.extend_from_slice(&[0, 0]);
        update.extend_from_slice(&1u16.to_be_bytes()); // 1 rect
        update.extend_from_slice(&0u16.to_be_bytes()); // x
        update.extend_from_slice(&0u16.to_be_bytes()); // y
        update.extend_from_slice(&4u16.to_be_bytes()); // w
        update.extend_from_slice(&2u16.to_be_bytes()); // h
        update.extend_from_slice(&2i32.to_be_bytes()); // RRE
        update.extend_from_slice(&[255, 0, 0, 0]); // 背景蓝 BGRX
        update.extend_from_slice(&1u16.to_be_bytes()); // 1 个子矩形
        update.extend_from_slice(&[0, 0, 255, 0]); // 红
        update.extend_from_slice(&1u16.to_be_bytes()); // sx
        update.extend_from_slice(&0u16.to_be_bytes()); // sy
        update.extend_from_slice(&2u16.to_be_bytes()); // sw
        update.extend_from_slice(&1u16.to_be_bytes()); // sh
        s.write_all(&update).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.request_full_update().await.unwrap();
    assert_eq!(client.read_update().await.unwrap(), 1);
    let rgba = client.framebuffer.rgba();
    assert_eq!(&rgba[0..4], &[0, 0, 255, 255], "x=0 是背景蓝");
    assert_eq!(&rgba[4..8], &[255, 0, 0, 255], "子矩形红");
    assert_eq!(&rgba[8..12], &[255, 0, 0, 255], "子矩形覆盖 2 列");
    assert_eq!(&rgba[12..16], &[0, 0, 255, 255], "x=3 回到背景");
    assert_eq!(&rgba[16..20], &[0, 0, 255, 255], "第二行全是背景");
    server.await.unwrap();
}

/// Fence(248) 往返：服务器请求 → 客户端必须回应（清 Request 位、保留 payload）；
/// 客户端主动请求 → 服务器回应后客户端记录扩展已确认。
#[tokio::test]
async fn vnc_fence_roundtrip() {
    use jsh_vnc::client::{FENCE_FLAG_BLOCK_BEFORE, FENCE_FLAG_REQUEST, FENCE_FLAG_SYNC_NEXT};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block_wh(&mut s, 2, 1).await;

        // 服务器发 Fence 请求：客户端应回应 flags=BlockBefore、payload 原样。
        let mut fence = vec![248u8, 0, 0, 0];
        fence.extend_from_slice(&(FENCE_FLAG_BLOCK_BEFORE | FENCE_FLAG_REQUEST).to_be_bytes());
        fence.push(3);
        fence.extend_from_slice(b"abc");
        s.write_all(&fence).await.unwrap();

        let mut reply = [0u8; 9];
        s.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[0], 248, "应为 ClientFence");
        assert_eq!(&reply[1..4], &[0, 0, 0], "padding");
        assert_eq!(
            u32::from_be_bytes([reply[4], reply[5], reply[6], reply[7]]),
            FENCE_FLAG_BLOCK_BEFORE,
            "回应应清掉 Request 位并保留 BlockBefore"
        );
        assert_eq!(reply[8], 3, "payload 长度应原样");
        let mut payload = [0u8; 3];
        s.read_exact(&mut payload).await.unwrap();
        assert_eq!(&payload, b"abc");

        // 客户端主动发 Fence 请求，服务器回应（Request 已清）。
        let mut request = [0u8; 9];
        s.read_exact(&mut request).await.unwrap();
        assert_eq!(request[0], 248);
        assert_eq!(
            u32::from_be_bytes([request[4], request[5], request[6], request[7]]),
            FENCE_FLAG_SYNC_NEXT | FENCE_FLAG_REQUEST
        );
        let mut fence = vec![248u8, 0, 0, 0];
        fence.extend_from_slice(&FENCE_FLAG_SYNC_NEXT.to_be_bytes());
        fence.push(3);
        fence.extend_from_slice(b"xyz");
        s.write_all(&fence).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    assert_eq!(client.read_update().await.unwrap(), 0, "Fence 不是像素矩形");
    assert!(client.fence_supported(), "收到服务器 Fence 后应标记已确认");
    client
        .send_fence(FENCE_FLAG_SYNC_NEXT | FENCE_FLAG_REQUEST, b"xyz")
        .await
        .unwrap();
    assert_eq!(client.read_update().await.unwrap(), 0);
    server.await.unwrap();
}

/// ContinuousUpdates(-313)：服务器确认 → 客户端开启 → 增量请求被节流 →
/// 关闭并收到 EndOfContinuousUpdates 后恢复请求。
#[tokio::test]
async fn vnc_continuous_updates_negotiation_and_throttle() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block_wh(&mut s, 8, 4).await;

        // 支持确认（EndOfContinuousUpdates）。
        s.write_all(&[150]).await.unwrap();

        // 开启：EnableContinuousUpdates(1, 0,0,8,4)。
        let mut enable = [0u8; 10];
        s.read_exact(&mut enable).await.unwrap();
        assert_eq!(enable[0], 150);
        assert_eq!(enable[1], 1);
        assert_eq!(&enable[6..8], &8u16.to_be_bytes());
        assert_eq!(&enable[8..10], &4u16.to_be_bytes());

        // 连续更新期间增量请求必须被客户端节流（线上无字节）。
        let throttled = tokio::time::timeout(Duration::from_millis(120), s.read_u8()).await;
        assert!(throttled.is_err(), "连续更新期间不应发送增量请求");

        // 关闭。
        let mut disable = [0u8; 10];
        s.read_exact(&mut disable).await.unwrap();
        assert_eq!(disable[0], 150);
        assert_eq!(disable[1], 0);

        // 服务器关闭通知。
        s.write_all(&[150]).await.unwrap();

        // 关闭后增量请求恢复。
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();
        assert_eq!(req[0], 3);
        assert_eq!(req[1], 1, "应为增量请求");
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    assert_eq!(client.read_update().await.unwrap(), 0);
    assert!(client.continuous_updates_supported());

    client.enable_continuous_updates(true).await.unwrap();
    assert!(client.continuous_updates_active());
    // 两次增量请求都应为 no-op。
    client.request_incremental_update().await.unwrap();
    client.request_incremental_update().await.unwrap();
    // 给服务器留出「确认线上无增量请求」的观察窗口，再关闭。
    tokio::time::sleep(Duration::from_millis(250)).await;

    client.enable_continuous_updates(false).await.unwrap();
    assert!(!client.continuous_updates_active());
    assert_eq!(client.read_update().await.unwrap(), 0); // EndOfContinuousUpdates
    assert!(!client.continuous_updates_active());
    client.request_incremental_update().await.unwrap();
    // 断开/重连复位：复用对象时必须清空扩展状态。
    client.reset_extensions();
    assert!(!client.continuous_updates_active());
    assert!(!client.continuous_updates_supported());
    assert!(!client.fence_supported());
    server.await.unwrap();
}

/// ExtendedDesktopSize(-308)：带屏幕布局的伪编码矩形应被完整解析并更新帧缓冲，
/// 且同一帧内后续矩形不错位。
#[tokio::test]
async fn vnc_extended_desktop_size_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block_wh(&mut s, 2, 1).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();

        let mut update = Vec::new();
        update.extend_from_slice(&[0, 0]);
        update.extend_from_slice(&2u16.to_be_bytes()); // 2 rects
                                                       // rect1：ExtendedDesktopSize，新尺寸 4x2，1 个屏幕。
        update.extend_from_slice(&0u16.to_be_bytes()); // x
        update.extend_from_slice(&0u16.to_be_bytes()); // y
        update.extend_from_slice(&4u16.to_be_bytes()); // w（新 fb 宽）
        update.extend_from_slice(&2u16.to_be_bytes()); // h（新 fb 高）
        update.extend_from_slice(&(-308i32).to_be_bytes());
        update.push(1); // number-of-screens
        update.extend_from_slice(&0u16.to_be_bytes()); // screen x
        update.extend_from_slice(&0u16.to_be_bytes()); // screen y
        update.extend_from_slice(&4u16.to_be_bytes()); // screen w
        update.extend_from_slice(&2u16.to_be_bytes()); // screen h
        update.extend_from_slice(&0u32.to_be_bytes()); // flags
                                                       // rect2：Raw 单像素红色，验证伪编码数据被完整跳过。
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&0i32.to_be_bytes());
        update.extend_from_slice(&[0, 0, 255, 0]);
        s.write_all(&update).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.request_full_update().await.unwrap();
    assert_eq!(client.read_update().await.unwrap(), 2);
    assert_eq!(client.size(), (4, 2), "帧缓冲尺寸应更新为新尺寸");
    let rgba = client.framebuffer.rgba();
    assert_eq!(rgba.len(), 4 * 2 * 4);
    assert_eq!(&rgba[0..4], &[255, 0, 0, 255], "后续 Raw 矩形应正确解析");
    server.await.unwrap();
}

/// 恶意/异常服务器发来 65535×65535 的矩形头：必须在分配像素缓冲前拒绝，
/// 而不是按 w×h×4 申请十几 GB 内存（矩形尺寸来自网络，不可信）。
#[tokio::test]
async fn vnc_rejects_oversized_rectangle_before_allocating() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s.read_exact(&mut sel).await.unwrap();
        s.write_all(&[0, 0, 0, 0]).await.unwrap();
        server_init_block(&mut s).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();

        let mut update = Vec::new();
        update.extend_from_slice(&[0, 0]); // FramebufferUpdate
        update.extend_from_slice(&1u16.to_be_bytes()); // 1 rect
        update.extend_from_slice(&0u16.to_be_bytes()); // x
        update.extend_from_slice(&0u16.to_be_bytes()); // y
        update.extend_from_slice(&65535u16.to_be_bytes()); // w
        update.extend_from_slice(&65535u16.to_be_bytes()); // h
        update.extend_from_slice(&0i32.to_be_bytes()); // Raw
        s.write_all(&update).await.unwrap();
        // 故意不发送像素数据：客户端应在读取前就拒绝这个尺寸。
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.request_full_update().await.unwrap();
    let err = client.read_update().await.unwrap_err();
    assert!(err.to_string().contains("矩形尺寸"), "{err}");
    server.await.unwrap();
}

// ─── 安全协商回退 / 3.3 None 兼容 ────────────────────────────────────────

/// 假服务器完成一次 RFB 3.8 None 握手并返回流。
async fn accept_none_handshake(listener: &TcpListener, w: u16, h: u16) -> tokio::net::TcpStream {
    let (mut s, _) = listener.accept().await.unwrap();
    s.write_all(b"RFB 003.008\n").await.unwrap();
    let mut ver = [0u8; 12];
    s.read_exact(&mut ver).await.unwrap();
    s.write_all(&[1, 1]).await.unwrap();
    let mut sel = [0u8; 1];
    s.read_exact(&mut sel).await.unwrap();
    assert_eq!(sel[0], 1, "客户端应选择 None");
    s.write_all(&[0, 0, 0, 0]).await.unwrap();
    server_init_block_wh(&mut s, w, h).await;
    s
}

fn raw_update(updates: &[(u16, u16, u16, u16, [u8; 4])]) -> Vec<u8> {
    let mut update = Vec::new();
    update.extend_from_slice(&[0, 0]); // FramebufferUpdate + padding
    update.extend_from_slice(&(updates.len() as u16).to_be_bytes());
    for &(x, y, w, h, px) in updates {
        update.extend_from_slice(&x.to_be_bytes());
        update.extend_from_slice(&y.to_be_bytes());
        update.extend_from_slice(&w.to_be_bytes());
        update.extend_from_slice(&h.to_be_bytes());
        update.extend_from_slice(&0i32.to_be_bytes()); // Raw
        for _ in 0..(w as usize * h as usize) {
            update.extend_from_slice(&px);
        }
    }
    update
}

/// VeNCrypt 子类型列表无可匹配变体时，应重新连接并回退到下一个安全类型 VncAuth。
#[tokio::test]
async fn vnc_falls_back_from_vencrypt_subtype_to_vnc_auth() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        // 第一次连接：客户端选择 VeNCrypt(19)，服务器只给不支持的子类型 999。
        let (mut s1, _) = listener.accept().await.unwrap();
        s1.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s1.read_exact(&mut ver).await.unwrap();
        s1.write_all(&[2, 19, 2]).await.unwrap();
        let mut sel = [0u8; 1];
        s1.read_exact(&mut sel).await.unwrap();
        assert_eq!(sel[0], 19, "首选应为 VeNCrypt");
        s1.write_all(&[0x00]).await.unwrap();
        let mut cver = [0u8; 2];
        s1.read_exact(&mut cver).await.unwrap();
        s1.write_all(&1u16.to_be_bytes()).await.unwrap();
        s1.write_all(&999u32.to_be_bytes()).await.unwrap();
        drop(s1);

        // 第二次连接：跳过 VeNCrypt，客户端选择 VncAuth(2) 并完成 DES 认证。
        let (mut s2, _) = listener.accept().await.unwrap();
        s2.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s2.read_exact(&mut ver).await.unwrap();
        s2.write_all(&[2, 19, 2]).await.unwrap();
        let mut sel = [0u8; 1];
        s2.read_exact(&mut sel).await.unwrap();
        assert_eq!(sel[0], 2, "VeNCrypt 失败后应回退到 VncAuth");
        let challenge: Vec<u8> = (0..16).collect();
        s2.write_all(&challenge).await.unwrap();
        let mut response = [0u8; 16];
        s2.read_exact(&mut response).await.unwrap();
        assert_eq!(
            response,
            [
                0xb8, 0x66, 0x92, 0x41, 0x25, 0xc8, 0xee, 0xbb, 0x9d, 0xeb, 0xc1, 0xdb, 0x61, 0xc5,
                0x38, 0xe2,
            ]
        );
        s2.write_all(&0u32.to_be_bytes()).await.unwrap();
        server_init_block(&mut s2).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let creds = VncCredentials {
        username: None,
        password: Some("password".into()),
    };
    VncClient::connect("127.0.0.1", port, &creds)
        .await
        .unwrap();
    server.await.unwrap();
}

/// TLS(18) 握手失败后应回退到下一个安全类型 None。
#[tokio::test]
async fn vnc_falls_back_to_none_when_tls_handshake_fails() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        s1.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s1.read_exact(&mut ver).await.unwrap();
        s1.write_all(&[3, 18, 2, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s1.read_exact(&mut sel).await.unwrap();
        assert_eq!(sel[0], 18, "无 TLS 证书配置时应首选匿名 TLS");
        s1.write_all(b"this is definitely not a TLS ServerHello").await.unwrap();
        drop(s1);

        let mut s2 = accept_none_handshake(&listener, 2, 1).await;
        let _ = &mut s2; // 已由 accept_none_handshake 完成
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    server.await.unwrap();
}

/// TLS 升级后服务器只提供密码认证（VncAuth），但客户端无凭证 → 协商失败，
/// 应重新连接并回退到原始列表中的 None。
#[tokio::test]
async fn vnc_falls_back_after_post_tls_list_has_only_password_auth() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (s1, _) = listener.accept().await.unwrap();
        let mut s1 = s1;
        s1.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        s1.read_exact(&mut ver).await.unwrap();
        s1.write_all(&[3, 18, 2, 1]).await.unwrap();
        let mut sel = [0u8; 1];
        s1.read_exact(&mut sel).await.unwrap();
        assert_eq!(sel[0], 18);
        let mut tls = test_tls_acceptor().accept(s1).await.unwrap();
        // 升级后列表只有 VncAuth(2)，无凭证客户端不可用。
        tls.write_all(&[1, 2]).await.unwrap();
        drop(tls);

        let mut s2 = accept_none_handshake(&listener, 2, 1).await;
        let _ = &mut s2;
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let policy = VncTlsPolicy::Pinned(vec![pem_der(TEST_CERT_PEM)]);
    VncClient::connect_with_policy("127.0.0.1", port, &VncCredentials::default(), policy)
        .await
        .unwrap();
    server.await.unwrap();
}

/// RFB 3.3 服务器选择 None 时，即使保存了密码凭证也允许连接（且不发送多余的
/// 客户端安全类型选择字节）。
#[tokio::test]
async fn rfb33_server_none_allowed_with_saved_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.003\n").await.unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).await.unwrap();
        assert_eq!(&ver, b"RFB 003.003\n");
        // 3.3 由服务器指定安全类型：1 = None；无 SecurityResult。
        s.write_all(&1u32.to_be_bytes()).await.unwrap();
        server_init_block(&mut s).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let creds = VncCredentials {
        username: None,
        password: Some("saved-secret".into()),
    };
    let client = VncClient::connect("127.0.0.1", port, &creds)
        .await
        .unwrap();
    assert_eq!(client.size(), (2, 1));
    server.await.unwrap();
}

// ─── 空闲超时（按块重置）/ 取消安全 ─────────────────────────────────────

/// 大消息分段到达：每块间隔小于空闲超时、总时长超过空闲超时必须成功。
#[tokio::test]
async fn read_update_idle_timeout_resets_on_progress() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let mut s = accept_none_handshake(&listener, 2, 1).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();
        let update = raw_update(&[(0, 0, 2, 1, [0, 0, 255, 0])]); // 24 字节
        for chunk in update.chunks(4) {
            s.write_all(chunk).await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.set_read_idle_timeout(Duration::from_millis(150));
    client.request_full_update().await.unwrap();
    let started = std::time::Instant::now();
    assert_eq!(client.read_update().await.unwrap(), 1);
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "测试总耗时应超过单次空闲超时: {:?}",
        started.elapsed()
    );
    assert_eq!(&client.framebuffer.rgba()[0..4], &[255, 0, 0, 255]);
    server.await.unwrap();
}

/// 消息体中途停滞超过空闲超时 → 明确超时错误，不会永久挂起。
#[tokio::test]
async fn read_update_idle_timeout_fires_when_body_stalls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let mut s = accept_none_handshake(&listener, 2, 1).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();
        let update = raw_update(&[(0, 0, 2, 1, [0, 0, 255, 0])]);
        s.write_all(&update[..6]).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.set_read_idle_timeout(Duration::from_millis(120));
    client.request_full_update().await.unwrap();
    let started = std::time::Instant::now();
    let err = client.read_update().await.unwrap_err();
    assert!(
        err.to_string().contains("空闲超时"),
        "应报告空闲超时: {err}"
    );
    assert!(started.elapsed() < Duration::from_millis(1200));
    server.abort();
}

/// 外部 `tokio::time::timeout` 取消半途的 read_update 后，已收字节保留在
/// 内部缓冲；重新调用 read_update 能继续完成同一条消息且状态不错位。
#[tokio::test]
async fn read_update_external_cancel_is_cancel_safe() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let mut s = accept_none_handshake(&listener, 2, 1).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();
        let update = raw_update(&[(0, 0, 2, 1, [0, 0, 255, 0])]);
        s.write_all(&update[..10]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        s.write_all(&update[10..]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.request_full_update().await.unwrap();
    let first = tokio::time::timeout(Duration::from_millis(40), client.read_update()).await;
    assert!(first.is_err(), "首次调用应在半途被取消");
    let n = tokio::time::timeout(Duration::from_secs(2), client.read_update())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 1, "保留已收字节后应完成同一条消息");
    assert_eq!(&client.framebuffer.rgba()[0..4], &[255, 0, 0, 255]);
    server.await.unwrap();
}

/// 取消句柄可中止阻塞在等待消息类型字节上的 read_update，返回 Cancelled 且不泄漏连接。
#[tokio::test]
async fn cancel_handle_aborts_blocked_read_update() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let mut s = accept_none_handshake(&listener, 2, 1).await;
        let mut buf = [0u8; 64];
        loop {
            match s.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    let client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    let handle = client.cancel_handle();
    let task = tokio::spawn(async move {
        let mut client = client;
        let res = client.read_update().await;
        (client, res)
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    handle.cancel();
    let (client, res) = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    let err = res.unwrap_err();
    assert!(err.to_string().contains("取消"), "应返回取消错误: {err}");
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

// ─── 剪贴板（Latin-1 + 事件 + 上限）────────────────────────────────────

#[tokio::test]
async fn vnc_server_cut_text_reports_clipboard_and_drains_oversize() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let mut s = accept_none_handshake(&listener, 2, 1).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();

        // 标准 ISO-8859-1 文本 "hié!"（0xE9 = é）。
        let text = [b'h', b'i', 0xE9, b'!'];
        let mut cut = vec![3u8, 0, 0, 0];
        cut.extend_from_slice(&(text.len() as u32).to_be_bytes());
        cut.extend_from_slice(&text);
        s.write_all(&cut).await.unwrap();

        // 超大剪贴板：必须完整排空且不缓存内容，后续消息仍对齐。
        let oversized = jsh_vnc::MAX_CLIPBOARD_BYTES + 4;
        s.write_all(&[3, 0, 0, 0]).await.unwrap();
        s.write_all(&(oversized as u32).to_be_bytes()).await.unwrap();
        let chunk = vec![b'x'; 8192];
        let mut remaining = oversized;
        while remaining > 0 {
            let n = remaining.min(chunk.len());
            s.write_all(&chunk[..n]).await.unwrap();
            remaining -= n;
        }
        let update = raw_update(&[(0, 0, 2, 1, [0, 0, 255, 0])]);
        s.write_all(&update).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.request_full_update().await.unwrap();

    assert_eq!(client.read_update().await.unwrap(), 0);
    assert_eq!(client.take_clipboard().as_deref(), Some("hié!"));
    assert!(client.take_clipboard().is_none());

    assert_eq!(client.read_update().await.unwrap(), 0, "超大 CutText 应排空忽略");
    assert!(client.take_clipboard().is_none());

    assert_eq!(client.read_update().await.unwrap(), 1);
    assert_eq!(&client.framebuffer.rgba()[0..4], &[255, 0, 0, 255]);
    server.await.unwrap();
}

/// 标准 ClientCutText 必须发送 ISO-8859-1 字节；Latin-1 外字符应显式报错而不是写入 UTF-8。
#[tokio::test]
async fn vnc_client_cut_text_encodes_latin1_and_rejects_unrepresentable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let mut s = accept_none_handshake(&listener, 2, 1).await;
        // 第一条："café" → Latin-1 字节。
        let mut hdr = [0u8; 8];
        s.read_exact(&mut hdr).await.unwrap();
        assert_eq!(hdr[0], 6, "应为 ClientCutText");
        assert_eq!(&hdr[1..8], &[0, 0, 0, 0, 0, 0, 4]);
        let mut body = [0u8; 4];
        s.read_exact(&mut body).await.unwrap();
        assert_eq!(body, [b'c', b'a', b'f', 0xE9], "必须为 ISO-8859-1 而非 UTF-8");
        // 第二条：失败的 UTF-8 文本不应产生任何字节；紧接着的 "ok" 必须完整对齐。
        s.read_exact(&mut hdr).await.unwrap();
        assert_eq!(hdr[0], 6);
        assert_eq!(&hdr[4..8], &2u32.to_be_bytes());
        let mut ok = [0u8; 2];
        s.read_exact(&mut ok).await.unwrap();
        assert_eq!(&ok, b"ok");
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    client.send_client_cut_text("café").await.unwrap();
    assert!(
        client.send_client_cut_text("你好").await.is_err(),
        "非 Latin-1 字符应显式报错"
    );
    client.send_client_cut_text("ok").await.unwrap();
    server.await.unwrap();
}

// ─── 脏区裁剪与尺寸变化 ─────────────────────────────────────────────────

#[tokio::test]
async fn take_dirty_clips_out_of_bounds_rect_and_resets_on_resize() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let mut s = accept_none_handshake(&listener, 4, 4).await;
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();

        // 1) 越界 Raw 矩形：x=3,y=2,w=4,h=4（真实像素只覆盖 1x2）。
        let update = raw_update(&[(3, 2, 4, 4, [0, 0, 255, 0])]);
        s.write_all(&update).await.unwrap();

        // 2) DesktopSize 缩小到 2x1（1 个矩形，无附加负载）。
        let mut resize = Vec::new();
        resize.extend_from_slice(&[0, 0]);
        resize.extend_from_slice(&1u16.to_be_bytes());
        resize.extend_from_slice(&0u16.to_be_bytes());
        resize.extend_from_slice(&0u16.to_be_bytes());
        resize.extend_from_slice(&2u16.to_be_bytes());
        resize.extend_from_slice(&1u16.to_be_bytes());
        resize.extend_from_slice(&(-223i32).to_be_bytes());
        s.write_all(&resize).await.unwrap();

        // 3) 缩小后再发越界 Raw：x=1,y=0,w=2,h=1（只覆盖 1 列）。
        let update2 = raw_update(&[(1, 0, 2, 1, [0, 255, 0, 0])]);
        s.write_all(&update2).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
    });

    let mut client = VncClient::connect("127.0.0.1", port, &VncCredentials::default())
        .await
        .unwrap();
    assert_eq!(client.size(), (4, 4));
    client.request_full_update().await.unwrap();

    assert_eq!(client.read_update().await.unwrap(), 1);
    let dirty = client.take_dirty().expect("应有脏区");
    assert_eq!(dirty, (3, 2, 1, 2), "脏区必须裁剪到帧缓冲内");
    assert_eq!(client.framebuffer.rgba_rect(dirty.0, dirty.1, dirty.2, dirty.3).len(), 8);
    assert_eq!(&client.framebuffer.rgba()[0..4], &[0, 0, 0, 0], "越界外区域不应被写");
    let off = (2 * 4 + 3) * 4;
    assert_eq!(&client.framebuffer.rgba()[off..off + 4], &[255, 0, 0, 255]);

    assert_eq!(client.read_update().await.unwrap(), 1);
    assert_eq!(client.size(), (2, 1));
    let dirty = client.take_dirty().expect("尺寸变化后应整屏脏");
    assert_eq!(dirty, (0, 0, 2, 1));
    assert_eq!(client.framebuffer.rgba_rect(0, 0, 2, 1).len(), 8);

    assert_eq!(client.read_update().await.unwrap(), 1);
    let dirty = client.take_dirty().expect("应有脏区");
    assert_eq!(dirty, (1, 0, 1, 1));
    let rect = client.framebuffer.rgba_rect(dirty.0, dirty.1, dirty.2, dirty.3);
    assert_eq!(rect.len(), 4);
    assert_eq!(rect, vec![0, 255, 0, 255]);
    server.await.unwrap();
}
