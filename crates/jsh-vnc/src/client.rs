//! 真实 RFB wire I/O：TCP/TLS 连接、版本/安全握手（None / VNC-Auth / TLS / VeNCrypt）、
//! FramebufferUpdate 解码、输入事件发送。
//! 解码结果写入 RGBA 帧缓冲，交给上层（Tauri 前端 canvas）渲染。

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use jsh_core::{DomainError, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tracing::info;

use crate::codec::{
    decode_tight_fill, decode_tight_jpeg, decode_tight_pixels, decode_zrle_tiles, tight_data_size,
    TightFilter, ZlibStream,
};
use crate::{
    choose_security, choose_vencrypt_subtype, RfbVersion, SecurityType, VeNCryptAuthKind,
    VncCredentials, VncTlsPolicy, ENCODING_FALLBACK, PSEUDO_ENCODINGS, PSEUDO_ENCODING_CURSOR,
    PSEUDO_ENCODING_DESKTOP_SIZE, PSEUDO_ENCODING_EXTENDED_DESKTOP_SIZE,
};

// ─── VNC 认证（RFB "VNC authentication" DES 挑战-应答）──────────────────

pub mod vnc_auth {
    /// VNC 的 DES 密钥：取密码前 8 字节，每个字节按位反转（RFB 特例）。
    pub fn des_key_bytes(password: &str) -> [u8; 8] {
        let mut key = [0u8; 8];
        for (i, &b) in password.as_bytes().iter().take(8).enumerate() {
            key[i] = b.reverse_bits();
        }
        key
    }

    /// 16 字节挑战 → 16 字节应答（两段 DES-ECB 加密）。
    pub fn challenge_response(challenge: &[u8; 16], password: &str) -> [u8; 16] {
        use des::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
        let cipher = des::Des::new(&GenericArray::from(des_key_bytes(password)));
        let mut out = [0u8; 16];
        for (half, out_half) in challenge.chunks_exact(8).zip(out.chunks_exact_mut(8)) {
            let mut block = GenericArray::clone_from_slice(half);
            cipher.encrypt_block(&mut block);
            out_half.copy_from_slice(&block);
        }
        out
    }
}

// ─── TLS 证书策略（默认 accept-any：VNC 服务器普遍自签证书）─────────────

#[derive(Debug)]
struct AcceptAnyServerCert;

impl rustls::client::danger::ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &rustls_pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls_pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls_pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls_pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            rustls::SignatureScheme::ED25519,
        ]
    }
}

/// 按证书策略构建 TLS connector：
/// - `AcceptAny`：危险 verifier，保持 VNC 自签服务器的向后兼容；
/// - `SystemRoots`：加载系统根（失败回退 webpki 内置根），由 rustls 校验链与主机名；
/// - `Pinned`：把固定证书加入根存储，仍由 rustls 校验主机名与签名。
fn tls_connector(policy: &VncTlsPolicy) -> Result<tokio_rustls::TlsConnector> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(|e| DomainError::protocol("vnc", format!("TLS 配置失败: {e}")))?;

    let config = match policy {
        VncTlsPolicy::AcceptAny => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
            .with_no_client_auth(),
        VncTlsPolicy::SystemRoots => {
            let mut roots = rustls::RootCertStore::empty();
            let native = rustls_native_certs::load_native_certs();
            for cert in native.certs {
                let _ = roots.add(cert);
            }
            if roots.is_empty() {
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            }
            builder.with_root_certificates(roots).with_no_client_auth()
        }
        VncTlsPolicy::Pinned(der_certs) => {
            let mut roots = rustls::RootCertStore::empty();
            for der in der_certs {
                roots
                    .add(rustls_pki_types::CertificateDer::from(der.clone()))
                    .map_err(|e| DomainError::protocol("vnc", format!("固定证书无效: {e}")))?;
            }
            if roots.is_empty() {
                return Err(DomainError::protocol("vnc", "固定证书列表为空"));
            }
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    };
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config)))
}

#[cfg(test)]
mod tls_policy_tests {
    use super::*;

    #[test]
    fn connector_builds_for_every_policy() {
        assert!(tls_connector(&VncTlsPolicy::AcceptAny).is_ok());
        assert!(tls_connector(&VncTlsPolicy::SystemRoots).is_ok());
        assert!(tls_connector(&VncTlsPolicy::Pinned(vec![Vec::new()])).is_err());
    }

    /// 用系统里真实可用的自签证书做 Pinned 策略构建测试（如有）。
    #[test]
    fn connector_builds_with_valid_pinned_cert() {
        // 只验证「合法 DER 能被加入 RootCertStore 并构建出 connector」；
        // 真正的链校验由 rustls 负责，此处不需要有效 TLS 会话。
        let native = rustls_native_certs::load_native_certs();
        if let Some(cert) = native.certs.into_iter().next() {
            let der = cert.as_ref().to_vec();
            assert!(tls_connector(&VncTlsPolicy::Pinned(vec![der])).is_ok());
        }
    }
}

// ─── 流抽象：明文 TCP 或 TLS，同一套 AsyncRead/AsyncWrite ───────────────

/// ServerInit 桌面名最大保留字节数（超出部分必须读取并丢弃以保持流对齐）。
const MAX_DESKTOP_NAME_KEEP: usize = 4096;

/// 按 `name_len` 从流中读取 ServerInit 桌面名，最多保留前 4096 字节并丢弃剩余。
async fn read_server_init_name<R: AsyncRead + Unpin>(
    stream: &mut R,
    name_len: usize,
) -> Result<Vec<u8>> {
    let keep = name_len.min(MAX_DESKTOP_NAME_KEEP);
    let mut name = vec![0u8; keep];
    if keep > 0 {
        stream
            .read_exact(&mut name)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取桌面名失败: {e}")))?;
    }
    let mut remaining = name_len - keep;
    let mut discard = [0u8; 4096];
    while remaining > 0 {
        let want = remaining.min(discard.len());
        stream
            .read_exact(&mut discard[..want])
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("排空桌面名剩余数据失败: {e}")))?;
        remaining -= want;
    }
    Ok(name)
}

enum VncStream {
    Tcp(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    /// 读写分离后的独立读端 + 有界写通道（避免 read_update 阻塞鼠标/键盘输入，同时防止对端卡死导致内存无界增长）。
    Split {
        read: tokio::io::ReadHalf<Box<VncStream>>,
        tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    },
    /// TLS 升级期间的临时占位（所有权被移出）。
    Taken,
}

/// 独立 VNC 输入写句柄（无锁投递到后台写任务，不与帧读取竞争互斥锁）。
#[derive(Clone)]
pub struct VncWriter {
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    buttons: Arc<std::sync::atomic::AtomicU8>,
    width: u16,
    height: u16,
}

impl VncWriter {
    /// 发送指针事件（RFB type 5），支持显式指定按钮掩码或沿用当前按下状态（用于拖动）。
    pub fn send_pointer_event(&self, x: u16, y: u16, buttons: u8) -> Result<()> {
        self.buttons
            .store(buttons, std::sync::atomic::Ordering::Relaxed);
        let mut pdu = [0u8; 6];
        pdu[0] = 5;
        pdu[1] = buttons;
        pdu[2..4].copy_from_slice(&x.to_be_bytes());
        pdu[4..6].copy_from_slice(&y.to_be_bytes());
        match self.tx.try_send(pdu.to_vec()) {
            Ok(()) => Ok(()),
            // 写队列满时丢弃高频率指针事件，避免背压积压旧坐标。
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err(DomainError::network("vnc", "VNC 写通道已关闭", false))
            }
        }
    }

    /// 鼠标移动：保持当前按钮掩码，支持 VNC 窗口拖动与文字框选。
    pub fn send_mouse_move(&self, x: u16, y: u16) -> Result<()> {
        let mask = self.buttons.load(std::sync::atomic::Ordering::Relaxed);
        self.send_pointer_event(x, y, mask)
    }

    /// 鼠标按键按下/松开：按位更新按钮掩码（0左/1中/2右/3滚轮上/4滚轮下）。
    pub fn send_mouse_button(&self, button: u8, pressed: bool, x: u16, y: u16) -> Result<()> {
        let bit = match button {
            0 => 1u8,
            1 => 2u8,
            2 => 4u8,
            3 => 8u8,  // RFB wheel up
            4 => 16u8, // RFB wheel down
            _ => 0u8,
        };
        let cur = self.buttons.load(std::sync::atomic::Ordering::Relaxed);
        let next = if pressed { cur | bit } else { cur & !bit };
        self.send_pointer_event(x, y, next)
    }

    /// 发送按键事件（RFB type 4）。
    pub fn send_key_event(&self, keysym: u32, down: bool) -> Result<()> {
        let mut pdu = [0u8; 8];
        pdu[0] = 4;
        pdu[1] = u8::from(down);
        pdu[4..8].copy_from_slice(&keysym.to_be_bytes());
        self.tx.try_send(pdu.to_vec()).map_err(|e| match e {
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                DomainError::network("vnc", "VNC 写队列已满", true)
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                DomainError::network("vnc", "VNC 写通道已关闭", false)
            }
        })
    }

    /// 发送剪贴板文本（RFB ClientCutText, type 6, Latin-1/UTF-8）。
    pub fn send_client_cut_text(&self, text: &str) -> Result<()> {
        let bytes = text.as_bytes();
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        let mut pdu = Vec::with_capacity(8 + bytes.len());
        pdu.push(6);
        pdu.extend_from_slice(&[0, 0, 0]);
        pdu.extend_from_slice(&len.to_be_bytes());
        pdu.extend_from_slice(bytes);
        self.tx.try_send(pdu).map_err(|e| match e {
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                DomainError::network("vnc", "VNC 写队列已满", true)
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                DomainError::network("vnc", "VNC 写通道已关闭", false)
            }
        })
    }

    /// 请求一帧完整更新（供前端画面刷新按钮无锁触发）。
    pub fn request_full_update(&self) -> Result<()> {
        let mut req = [0u8; 10];
        req[0] = 3;
        req[1] = 0;
        req[2..4].copy_from_slice(&0u16.to_be_bytes());
        req[4..6].copy_from_slice(&0u16.to_be_bytes());
        req[6..8].copy_from_slice(&self.width.to_be_bytes());
        req[8..10].copy_from_slice(&self.height.to_be_bytes());
        self.tx.try_send(req.to_vec()).map_err(|e| match e {
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                DomainError::network("vnc", "VNC 写队列已满", true)
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                DomainError::network("vnc", "VNC 写通道已关闭", false)
            }
        })
    }
}

impl AsyncRead for VncStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Self::Split { read, .. } => Pin::new(read).poll_read(cx, buf),
            Self::Taken => Poll::Ready(Err(std::io::Error::other("VNC 流正在升级 TLS"))),
        }
    }
}

impl AsyncWrite for VncStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, data),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, data),
            Self::Split { tx, .. } => match tx.try_send(data.to_vec()) {
                Ok(()) => Poll::Ready(Ok(data.len())),
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Poll::Ready(Err(
                    std::io::Error::new(std::io::ErrorKind::WriteZero, "VNC 写队列已满"),
                )),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "VNC 写通道已关闭"),
                )),
            },
            Self::Taken => Poll::Ready(Err(std::io::Error::other("VNC 流正在升级 TLS"))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Self::Split { .. } => Poll::Ready(Ok(())),
            Self::Taken => Poll::Ready(Err(std::io::Error::other("VNC 流正在升级 TLS"))),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Self::Split { .. } => Poll::Ready(Ok(())),
            Self::Taken => Poll::Ready(Err(std::io::Error::other("VNC 流正在升级 TLS"))),
        }
    }
}

// ─── Fence / ContinuousUpdates 扩展常量（RFB 社区规范）──────────────────

/// ClientFence / ServerFence 的消息类型（两方向同号）。
const MSG_FENCE: u8 = 248;
/// EnableContinuousUpdates 与 EndOfContinuousUpdates 共用消息类型 150。
const MSG_CONTINUOUS_UPDATES: u8 = 150;

/// Fence 标志位：本端已支持全部已定义位（低 3 位）。
pub const FENCE_FLAG_BLOCK_BEFORE: u32 = 1 << 0;
pub const FENCE_FLAG_BLOCK_AFTER: u32 = 1 << 1;
pub const FENCE_FLAG_SYNC_NEXT: u32 = 1 << 2;
/// 置位表示「请回应」；回应时清掉此位并保留其余位。
pub const FENCE_FLAG_REQUEST: u32 = 1 << 31;
/// Fence payload 上限（TigerVNC 实现同样限制为 64 字节）。
const FENCE_MAX_PAYLOAD: usize = 64;

/// RFB 规范定义的 Hextile 子编码位；历史上这里整体错位一位导致画面雪花。
const HEXTILE_RAW: u8 = 0x01;
const HEXTILE_BACKGROUND: u8 = 0x02;
const HEXTILE_FOREGROUND: u8 = 0x04;
const HEXTILE_ANY_SUBRECTS: u8 = 0x08;
const HEXTILE_SUBRECTS_COLORED: u8 = 0x10;

// ─── 帧缓冲 ─────────────────────────────────────────────────────────────

/// 32bpp 小端 BGRX 像素格式（发给服务器请求）。
fn requested_pixel_format() -> [u8; 16] {
    [
        32, // bits per pixel
        24, // depth
        0,  // little endian
        1,  // true color
        0, 255, // red max (u16 BE)
        0, 255, // green max
        0, 255, // blue max
        0,   // red shift
        8,   // green shift
        16,  // blue shift
        0, 0, 0, // padding
    ]
}

/// RGBA 帧缓冲（供 UI 渲染线程读取快照）。
#[derive(Clone)]
pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    pixels: Arc<Mutex<Vec<u8>>>,
}

/// 单帧缓冲上限（256 MiB）。服务器声明的帧缓冲可能来自网络，必须设防，
/// 否则合理尺寸之外的声明会直接把进程拖入 OOM。
const MAX_FRAMEBUFFER_BYTES: usize = 256 * 1024 * 1024;

impl Framebuffer {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| {
                DomainError::protocol(
                    "vnc",
                    format!("帧缓冲尺寸过大导致计算溢出: {width}x{height}"),
                )
            })?;
        if len > MAX_FRAMEBUFFER_BYTES {
            return Err(DomainError::protocol(
                "vnc",
                format!("帧缓冲尺寸 {width}x{height} 超过上限 {MAX_FRAMEBUFFER_BYTES} 字节"),
            ));
        }
        Ok(Self {
            width,
            height,
            pixels: Arc::new(Mutex::new(vec![0u8; len])),
        })
    }

    pub fn rgba(&self) -> Vec<u8> {
        self.pixels.lock().map(|p| p.clone()).unwrap_or_default()
    }

    /// 仅提取变化矩形的 RGBA，stride = 宽 * 4，避免每帧传输整屏 3MB。
    /// 先把矩形裁到帧缓冲范围，避免 x+w 越界时拷到下一行行首造成画面错位。
    pub fn rgba_rect(&self, x: u16, y: u16, w: u16, h: u16) -> Vec<u8> {
        let fw = self.width as usize;
        let fh = self.height as usize;
        let x0 = (x as usize).min(fw);
        let y0 = (y as usize).min(fh);
        let cw = (w as usize).min(fw.saturating_sub(x0));
        let ch = (h as usize).min(fh.saturating_sub(y0));
        let stride = cw * 4;
        let mut out = vec![0u8; stride * ch];
        let Ok(pixels) = self.pixels.lock() else {
            return out;
        };
        for row in 0..ch {
            let src = ((y0 + row) * fw + x0) * 4;
            let dst = row * stride;
            if src + stride <= pixels.len() {
                out[dst..dst + stride].copy_from_slice(&pixels[src..src + stride]);
            }
        }
        out
    }

    /// 32bpp BGRX（小端内存序 [B,G,R,X]）→ RGBA u32（[R,G,B,255]）。
    #[inline]
    fn bgrx_to_rgba(px: u32) -> u32 {
        (px & 0x0000_FF00) | ((px & 0x0000_00FF) << 16) | ((px >> 16) & 0x0000_00FF) | 0xFF00_0000
    }

    fn lock_pixels(&self) -> Result<std::sync::MutexGuard<'_, Vec<u8>>> {
        self.pixels
            .lock()
            .map_err(|_| DomainError::protocol("vnc", "帧缓冲锁被污染"))
    }

    /// 写入 BGRX 矩形（Raw/Hextile/Tight/ZRLE 共用）：行级裁剪 + u32 混淆。
    ///
    /// 旧实现逐像素做 4 次边界检查 + 4 次分支写；现在每行一次长度校验，
    /// 像素用 u32 读取/交换/写回（编译器可向量化）。
    fn put_rect(&self, x: u16, y: u16, w: u16, h: u16, data: &[u8]) -> Result<()> {
        let fw = self.width as usize;
        let fh = self.height as usize;
        let (x, y) = (x as usize, y as usize);
        let (w, h) = (w as usize, h as usize);
        if w == 0 || h == 0 {
            return Ok(());
        }
        let src_row = w * 4;
        // 源数据必须完整覆盖整个矩形（即使目标被裁剪），否则是协议错误。
        if data.len() < src_row.saturating_mul(h) {
            return Err(DomainError::protocol("vnc", "矩形像素数据不足"));
        }
        if x >= fw || y >= fh {
            return Ok(());
        }
        let cw = w.min(fw - x);
        let ch = h.min(fh - y);
        let dst_row = cw * 4;
        let mut pixels = self.lock_pixels()?;
        for row in 0..ch {
            let src = &data[row * src_row..row * src_row + dst_row];
            let dst_start = ((y + row) * fw + x) * 4;
            let dst = &mut pixels[dst_start..dst_start + dst_row];
            for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                let px = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                d.copy_from_slice(&Self::bgrx_to_rgba(px).to_le_bytes());
            }
        }
        Ok(())
    }

    /// 直接写入已是 RGBA 的矩形（CopyRect 回退路径）：行级拷贝 + 裁剪。
    fn put_rgba_rect(&self, x: u16, y: u16, w: u16, h: u16, data: &[u8]) -> Result<()> {
        let fw = self.width as usize;
        let fh = self.height as usize;
        let (x, y) = (x as usize, y as usize);
        let (w, h) = (w as usize, h as usize);
        if w == 0 || h == 0 || x >= fw || y >= fh {
            return Ok(());
        }
        let cw = w.min(fw - x);
        let ch = h.min(fh - y);
        let row = cw * 4;
        let mut pixels = self.lock_pixels()?;
        for r in 0..ch {
            let src_start = r * w * 4;
            let Some(src) = data.get(src_start..src_start + row) else {
                break; // 容忍短数据：已写入的行保持有效。
            };
            let dst_start = ((y + r) * fw + x) * 4;
            pixels[dst_start..dst_start + row].copy_from_slice(src);
        }
        Ok(())
    }

    /// 用单个 BGRX 颜色填充矩形（Hextile 背景/子矩形）。
    fn fill_rect(&self, x: u16, y: u16, w: u16, h: u16, color: &[u8]) -> Result<()> {
        let fw = self.width as usize;
        let fh = self.height as usize;
        let (x, y) = (x as usize, y as usize);
        let (w, h) = (w as usize, h as usize);
        if w == 0 || h == 0 || x >= fw || y >= fh {
            return Ok(());
        }
        let cw = w.min(fw - x);
        let ch = h.min(fh - y);
        let c = [color[0], color[1], color[2], color[3]];
        let px = Self::bgrx_to_rgba(u32::from_le_bytes(c)).to_le_bytes();
        let mut pixels = self.lock_pixels()?;
        for r in 0..ch {
            let start = ((y + r) * fw + x) * 4;
            for d in pixels[start..start + cw * 4].chunks_exact_mut(4) {
                d.copy_from_slice(&px);
            }
        }
        Ok(())
    }

    /// CopyRect 原地拷贝（memmove 语义，重叠安全）。返回 false 表示源/目标越界，
    /// 调用方回退到带零填充的裁剪路径。
    ///
    /// 行内用 `copy_within`（memmove）；当目标在源下方时必须自底向上遍历行，
    /// 否则会覆盖还没读的源行。
    fn copy_rect(&self, dx: u16, dy: u16, sx: u16, sy: u16, w: u16, h: u16) -> Result<bool> {
        let fw = self.width as usize;
        let fh = self.height as usize;
        let (dx, dy, sx, sy) = (dx as usize, dy as usize, sx as usize, sy as usize);
        let (w, h) = (w as usize, h as usize);
        if w == 0 || h == 0 {
            return Ok(true);
        }
        if sx + w > fw || sy + h > fh || dx + w > fw || dy + h > fh {
            return Ok(false);
        }
        let row = w * 4;
        let mut pixels = self.lock_pixels()?;
        let down = dy > sy;
        for i in 0..h {
            let r = if down { h - 1 - i } else { i };
            let src = ((sy + r) * fw + sx) * 4;
            let dst = ((dy + r) * fw + dx) * 4;
            pixels.copy_within(src..src + row, dst);
        }
        Ok(true)
    }
}

/// CopyRect 源坐标裁剪：超出帧缓冲的列/行保持为零，不会绕到下一行行首。
fn copy_rect_pixels(
    snapshot: &[u8],
    fw: usize,
    fh: usize,
    sx: u16,
    sy: u16,
    w: u16,
    h: u16,
) -> Vec<u8> {
    let mut data = vec![0u8; w as usize * h as usize * 4];
    for row in 0..h as usize {
        let src_row = sy as usize + row;
        if src_row >= fh {
            break;
        }
        for col in 0..w as usize {
            let src_col = sx as usize + col;
            if src_col >= fw {
                continue;
            }
            let s = (src_row * fw + src_col) * 4;
            let d = (row * w as usize + col) * 4;
            if s + 4 <= snapshot.len() && d + 4 <= data.len() {
                data[d..d + 4].copy_from_slice(&snapshot[s..s + 4]);
            }
        }
    }
    data
}

// ─── 客户端 ─────────────────────────────────────────────────────────────

/// 已连接的 VNC 客户端。
pub struct VncClient {
    stream: VncStream,
    host: String,
    /// TLS 证书校验策略，贯穿 TLS(18) 与 VeNCrypt 的 TLS 子类型升级。
    tls_policy: VncTlsPolicy,
    pub framebuffer: Framebuffer,
    width: u16,
    height: u16,
    bytes_per_pixel: usize,
    /// 自上次取走以来发生变化的矩形边界（合并）；为 None 表示无变化。
    dirty: Option<(u16, u16, u16, u16)>,
    /// ZRLE 使用一条贯穿整个连接的 zlib 流（Z_SYNC_FLUSH 分块）。
    zrle_zlib: ZlibStream,
    /// Tight 有 4 条独立 zlib 流，由 compression-control 低位选择/重置。
    tight_zlib: [ZlibStream; 4],
    /// 服务器已发过 EndOfContinuousUpdates / Fence，确认扩展可用。
    continuous_updates_supported: bool,
    /// 本端最近一次 EnableContinuousUpdates 的状态（服务器仍可能用
    /// EndOfContinuousUpdates 单方面关闭，收到后必须复位）。
    continuous_updates_active: bool,
    /// 服务器已确认 Fence 扩展（收到过 ServerFence）。
    fence_supported: bool,
}

impl VncClient {
    /// 连接并完成完整握手（含安全认证）。
    ///
    /// 证书策略默认 [`VncTlsPolicy::AcceptAny`]，保持旧调用方（app / wire 测试）兼容；
    /// 需要校验证书时改用 [`VncClient::connect_with_policy`]。
    pub async fn connect(host: &str, port: u16, creds: &VncCredentials) -> Result<Self> {
        Self::connect_with_policy(host, port, creds, VncTlsPolicy::default()).await
    }

    /// 可配置 TLS 证书策略的连接入口（builder 语义：策略在握手前注入）。
    pub async fn connect_with_policy(
        host: &str,
        port: u16,
        creds: &VncCredentials,
        tls_policy: VncTlsPolicy,
    ) -> Result<Self> {
        let stream = TcpStream::connect((host, port))
            .await
            .map_err(|e| DomainError::network("vnc", format!("连接失败: {e}"), true))?;
        // 关闭 Nagle 算法，消除鼠标指针(6B)/按键(8B)小包 40~200ms 延迟。
        let _ = stream.set_nodelay(true);
        let mut client = Self {
            stream: VncStream::Tcp(stream),
            host: host.to_string(),
            tls_policy,
            framebuffer: Framebuffer::new(0, 0).expect("空帧缓冲必然合法"),
            width: 0,
            height: 0,
            bytes_per_pixel: 4,
            dirty: None,
            zrle_zlib: ZlibStream::new(),
            tight_zlib: std::array::from_fn(|_| ZlibStream::new()),
            continuous_updates_supported: false,
            continuous_updates_active: false,
            fence_supported: false,
        };
        client.handshake(creds).await?;
        Ok(client)
    }

    /// 握手完成后将底层流拆分为独立读端与后台写任务，返回无锁 `VncWriter`。
    /// 这样读循环等待/解码帧时不再阻塞鼠标和键盘输入，消除 VNC 操作卡顿。
    pub fn detach_writer(&mut self) -> VncWriter {
        if let VncStream::Split { tx, .. } = &self.stream {
            return VncWriter {
                tx: tx.clone(),
                buttons: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                width: self.width,
                height: self.height,
            };
        }
        let raw = std::mem::replace(&mut self.stream, VncStream::Taken);
        let (read, mut write) = tokio::io::split(Box::new(raw));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(512);
        tokio::spawn(async move {
            let mut batch = Vec::with_capacity(256);
            while let Some(first) = rx.recv().await {
                batch.clear();
                batch.extend_from_slice(&first);
                // 合并队列中已就绪的小包一次写出并 flush，兼顾低延迟与低 syscall 开销。
                while batch.len() < 4096 {
                    match rx.try_recv() {
                        Ok(more) => batch.extend_from_slice(&more),
                        Err(_) => break,
                    }
                }
                if write.write_all(&batch).await.is_err() || write.flush().await.is_err() {
                    break;
                }
            }
        });
        self.stream = VncStream::Split {
            read,
            tx: tx.clone(),
        };
        VncWriter {
            tx,
            buttons: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            width: self.width,
            height: self.height,
        }
    }

    async fn handshake(&mut self, creds: &VncCredentials) -> Result<()> {
        // 1. 版本协商
        let mut ver = [0u8; 12];
        self.stream
            .read_exact(&mut ver)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取服务器版本失败: {e}")))?;
        let server_ver = RfbVersion::parse(&ver)?;
        let client_ver = RfbVersion::V3_8;
        let negotiated = RfbVersion::negotiate(client_ver, server_ver);
        self.stream
            .write_all(negotiated.client_line().as_bytes())
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("发送客户端版本失败: {e}")))?;

        // 2. 安全类型协商（3.7+ 为类型列表；3.3 为 4 字节整数）
        let sec_type = if negotiated == RfbVersion::V3_3 {
            let raw = self
                .stream
                .read_u32()
                .await
                .map_err(|e| DomainError::protocol("vnc", format!("读取安全类型失败: {e}")))?;
            SecurityType::from_u8(raw as u8)
                .ok_or_else(|| DomainError::protocol("vnc", "服务器安全类型不受支持"))?
        } else {
            let types = self.read_security_types().await?;
            choose_security(&types, creds)?
        };
        self.stream
            .write_all(&[sec_type as u8])
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("选择安全类型失败: {e}")))?;

        // 3. 执行认证（TLS/VeNCrypt 内部会升级流）
        self.perform_security(sec_type, negotiated, creds, 0)
            .await?;

        // 4. ClientInit: shared flag = 1
        self.stream
            .write_all(&[1])
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("发送 ClientInit 失败: {e}")))?;

        // 5. ServerInit
        self.width = self
            .stream
            .read_u16()
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取帧宽失败: {e}")))?;
        self.height = self
            .stream
            .read_u16()
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取帧高失败: {e}")))?;
        let mut pf = [0u8; 16];
        self.stream
            .read_exact(&mut pf)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取像素格式失败: {e}")))?;
        self.bytes_per_pixel = pf[0] as usize;
        let name_len = self
            .stream
            .read_u32()
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取桌面名长度失败: {e}")))?
            as usize;
        // 必须按声明的总长度排空桌面名，只保留前 4096 字节用于展示；
        // 旧实现只读 min(name_len, 4096)，超长名称残留会错位后续像素格式/更新流。
        let _name = read_server_init_name(&mut self.stream, name_len).await?;

        // 6. 请求 32bpp RGBA 像素格式 + 编码偏好
        let mut set_pf = vec![0u8; 20];
        set_pf[0] = 0; // SetPixelFormat
        set_pf[4..20].copy_from_slice(&requested_pixel_format());
        self.stream
            .write_all(&set_pf)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("设置像素格式失败: {e}")))?;
        self.bytes_per_pixel = 4;

        // 同时声明 DesktopSize/ExtendedDesktopSize、Fence/ContinuousUpdates 与
        // Tight JPEG 质量伪编码：服务器只在客户端声明后才启用这些扩展 / 使用
        // JPEG 子编码。Fence/ContinuousUpdates 的状态机在消息处理处实现。
        let encodings: Vec<i32> = ENCODING_FALLBACK
            .iter()
            .map(|e| *e as i32)
            .chain(PSEUDO_ENCODINGS.iter().copied())
            .collect();
        let mut set_enc = vec![0u8; 4 + encodings.len() * 4];
        set_enc[0] = 2; // SetEncodings
        let n = encodings.len() as u16;
        set_enc[2..4].copy_from_slice(&n.to_be_bytes());
        for (i, enc) in encodings.iter().enumerate() {
            set_enc[4 + i * 4..8 + i * 4].copy_from_slice(&enc.to_be_bytes());
        }
        self.stream
            .write_all(&set_enc)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("设置编码偏好失败: {e}")))?;

        self.framebuffer = Framebuffer::new(self.width as u32, self.height as u32)?;
        info!(
            "VNC 握手完成: {}x{} {:?}",
            self.width, self.height, server_ver
        );
        Ok(())
    }

    /// 读取安全类型列表（3.7+：count + list；空列表 = 带原因拒绝）。
    async fn read_security_types(&mut self) -> Result<Vec<u8>> {
        let count = self
            .stream
            .read_u8()
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取安全类型数量失败: {e}")))?;
        if count == 0 {
            let len = self.stream.read_u32().await.unwrap_or(0) as usize;
            let mut reason = vec![0u8; len.min(4096)];
            let _ = self.stream.read_exact(&mut reason).await;
            return Err(DomainError::protocol(
                "vnc",
                format!("服务器拒绝连接: {}", String::from_utf8_lossy(&reason)),
            ));
        }
        let mut types = vec![0u8; count as usize];
        self.stream
            .read_exact(&mut types)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取安全类型列表失败: {e}")))?;
        Ok(types)
    }

    /// 执行选定安全类型的认证流程。
    async fn perform_security(
        &mut self,
        sec_type: SecurityType,
        negotiated: RfbVersion,
        creds: &VncCredentials,
        depth: u8,
    ) -> Result<()> {
        if depth > 2 {
            return Err(DomainError::protocol("vnc", "安全类型升级层数过深"));
        }
        match sec_type {
            SecurityType::None => {
                if negotiated != RfbVersion::V3_3 {
                    let ok = self.stream.read_u32().await.map_err(|e| {
                        DomainError::protocol("vnc", format!("读取安全结果失败: {e}"))
                    })?;
                    if ok != 0 {
                        return Err(DomainError::protocol("vnc", "安全握手失败"));
                    }
                }
            }
            SecurityType::VncAuth => {
                let password = creds.password.as_deref().ok_or_else(|| {
                    DomainError::protocol("vnc", "VNC Auth 需要密码，但凭证中没有密码")
                })?;
                self.vnc_auth_exchange(password).await?;
                info!("VNC 认证完成: VNC-Auth(DES)");
            }
            SecurityType::Tls => {
                // 匿名 TLS 升级，随后服务器重新提供安全类型列表。
                self.upgrade_tls().await?;
                let types = self.read_security_types().await?;
                let next = choose_security(&types, creds)?;
                self.stream.write_all(&[next as u8]).await.map_err(|e| {
                    DomainError::protocol("vnc", format!("选择升级后安全类型失败: {e}"))
                })?;
                Box::pin(self.perform_security(next, negotiated, creds, depth + 1)).await?;
            }
            SecurityType::VeNCrypt => {
                self.vencrypt_handshake(creds).await?;
            }
            other => {
                return Err(DomainError::protocol(
                    "vnc",
                    format!("安全类型 {other:?} 尚未支持（支持 None/VNC-Auth/TLS/VeNCrypt）"),
                ));
            }
        }
        Ok(())
    }

    /// 标准 VNC Auth 的 16 字节 DES 挑战-应答交换。
    /// 同时被安全类型 2 与 VeNCrypt 的 TlsVnc/X509Vnc 子类型复用。
    async fn vnc_auth_exchange(&mut self, password: &str) -> Result<()> {
        let mut challenge = [0u8; 16];
        self.stream
            .read_exact(&mut challenge)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取挑战失败: {e}")))?;
        let response = vnc_auth::challenge_response(&challenge, password);
        self.stream
            .write_all(&response)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("发送应答失败: {e}")))?;
        let ok = self
            .stream
            .read_u32()
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取认证结果失败: {e}")))?;
        if ok != 0 {
            return Err(DomainError::protocol(
                "vnc",
                "VNC 密码认证被拒绝（密码错误？）",
            ));
        }
        Ok(())
    }

    /// TLS 升级（证书校验策略由连接入口指定的 `tls_policy` 决定）。
    async fn upgrade_tls(&mut self) -> Result<()> {
        let connector = tls_connector(&self.tls_policy)?;
        let server_name = rustls_pki_types::ServerName::try_from(self.host.clone())
            .map_err(|e| DomainError::protocol("vnc", format!("无效主机名 {}: {e}", self.host)))?;
        let tcp = match std::mem::replace(&mut self.stream, VncStream::Taken) {
            VncStream::Tcp(s) => s,
            _ => return Err(DomainError::protocol("vnc", "流状态错误（TLS 升级）")),
        };
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("TLS 握手失败: {e}")))?;
        self.stream = VncStream::Tls(Box::new(tls));
        info!("VNC TLS 升级完成");
        Ok(())
    }

    /// VeNCrypt (类型 19) 完整握手：版本协商 → 子类型选择 → (可选 TLS) → 凭证。
    async fn vencrypt_handshake(&mut self, creds: &VncCredentials) -> Result<()> {
        // 服务器版本：1 字节 0（版本一致）或 1 字节长度(2) + 2 字节版本。
        let marker = self
            .stream
            .read_u8()
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("VeNCrypt 读取版本失败: {e}")))?;
        if marker != 0 {
            let _version = self.stream.read_u16().await.unwrap_or(0);
        }
        // 客户端版本 0x0002。
        self.stream
            .write_all(&[0x00, 0x02])
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("VeNCrypt 发送版本失败: {e}")))?;

        // 服务器子类型列表。
        let count =
            self.stream.read_u16().await.map_err(|e| {
                DomainError::protocol("vnc", format!("VeNCrypt 读取子类型数失败: {e}"))
            })?;
        let mut subtypes = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let sub = self.stream.read_u32().await.map_err(|e| {
                DomainError::protocol("vnc", format!("VeNCrypt 读取子类型失败: {e}"))
            })?;
            subtypes.push(sub);
        }

        // 选择子类型：按凭证匹配 Plain / VncAuth(DES) / 匿名 三种家族。
        let chosen = choose_vencrypt_subtype(&subtypes, creds)?;

        self.stream
            .write_all(&(chosen as u32).to_be_bytes())
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("VeNCrypt 发送子类型失败: {e}")))?;

        if chosen.needs_tls() {
            if chosen.is_x509() {
                // X509 变体：服务器在 TLS 前发送证书链（跳过，由 tls_policy 决定信任谁）。
                let n = self.stream.read_u32().await.unwrap_or(0);
                for _ in 0..n {
                    let len = self.stream.read_u32().await.unwrap_or(0) as usize;
                    let mut skip = vec![0u8; len.min(65536)];
                    let _ = self.stream.read_exact(&mut skip).await;
                }
            }
            self.upgrade_tls().await?;
            // TLS 完成后重发子类型并等待确认。
            self.stream
                .write_all(&(chosen as u32).to_be_bytes())
                .await
                .map_err(|e| {
                    DomainError::protocol("vnc", format!("VeNCrypt 重发子类型失败: {e}"))
                })?;
            let ok =
                self.stream.read_u32().await.map_err(|e| {
                    DomainError::protocol("vnc", format!("VeNCrypt 读取确认失败: {e}"))
                })?;
            if ok != 0 {
                return Err(DomainError::protocol("vnc", "VeNCrypt 子类型确认失败"));
            }
        }

        // 三种家族的认证数据格式完全不同：Plain 发字符串、Vnc 走 DES 挑战、None 无凭证。
        match chosen.auth_kind() {
            VeNCryptAuthKind::PlainCredentials => {
                let username = creds.username.as_deref().unwrap_or("");
                let password = creds.password.as_deref().unwrap_or("");
                self.write_u32_str(username).await?;
                self.write_u32_str(password).await?;
                let ok = self.stream.read_u32().await.map_err(|e| {
                    DomainError::protocol("vnc", format!("VeNCrypt 读取认证结果失败: {e}"))
                })?;
                if ok != 0 {
                    return Err(DomainError::protocol(
                        "vnc",
                        "VeNCrypt 用户名/密码认证被拒绝",
                    ));
                }
            }
            VeNCryptAuthKind::VncAuth => {
                let password = creds.password.as_deref().ok_or_else(|| {
                    DomainError::protocol("vnc", "VeNCrypt Vnc 子类型需要密码，但凭证中没有密码")
                })?;
                self.vnc_auth_exchange(password).await?;
            }
            VeNCryptAuthKind::None => {
                // 匿名 TLS：没有凭证交换，但服务器仍发送 SecurityResult（3.7+）。
                let ok = self.stream.read_u32().await.map_err(|e| {
                    DomainError::protocol("vnc", format!("VeNCrypt 读取安全结果失败: {e}"))
                })?;
                if ok != 0 {
                    return Err(DomainError::protocol("vnc", "VeNCrypt 匿名安全握手失败"));
                }
            }
        }
        info!("VNC 认证完成: VeNCrypt {:?}", chosen);
        Ok(())
    }

    async fn write_u32_str(&mut self, s: &str) -> Result<()> {
        let bytes = s.as_bytes();
        let mut msg = Vec::with_capacity(4 + bytes.len());
        msg.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        msg.extend_from_slice(bytes);
        self.stream
            .write_all(&msg)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("写入失败: {e}")))
    }

    // ── 输入事件 ──

    /// PointerEvent：buttons 位掩码 bit0=左键 bit1=中键 bit2=右键。
    pub async fn send_pointer_event(&mut self, x: u16, y: u16, buttons: u8) -> Result<()> {
        let mut pdu = [0u8; 6];
        pdu[0] = 5;
        pdu[1] = buttons;
        pdu[2..4].copy_from_slice(&x.to_be_bytes());
        pdu[4..6].copy_from_slice(&y.to_be_bytes());
        self.stream
            .write_all(&pdu)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("发送指针事件失败: {e}")))
    }

    /// KeyEvent：X11 keysym。
    pub async fn send_key_event(&mut self, keysym: u32, down: bool) -> Result<()> {
        let mut pdu = [0u8; 8];
        pdu[0] = 4;
        pdu[1] = u8::from(down);
        pdu[4..8].copy_from_slice(&keysym.to_be_bytes());
        self.stream
            .write_all(&pdu)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("发送按键事件失败: {e}")))
    }

    /// ClientCutText：剪贴板文本。
    pub async fn send_client_cut_text(&mut self, text: &str) -> Result<()> {
        let bytes = text.as_bytes();
        let mut pdu = Vec::with_capacity(8 + bytes.len());
        pdu.push(6);
        pdu.extend_from_slice(&[0; 3]);
        pdu.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        pdu.extend_from_slice(bytes);
        self.stream
            .write_all(&pdu)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("发送剪贴板失败: {e}")))
    }

    // ── Fence / ContinuousUpdates ──

    /// 发送 ClientFence（消息 248）：请求数据流同步或回应服务器请求。
    /// payload 上限 64 字节。
    pub async fn send_fence(&mut self, flags: u32, payload: &[u8]) -> Result<()> {
        if payload.len() > FENCE_MAX_PAYLOAD {
            return Err(DomainError::protocol(
                "vnc",
                format!(
                    "Fence payload {} 字节超过上限 {FENCE_MAX_PAYLOAD}",
                    payload.len()
                ),
            ));
        }
        let mut msg = Vec::with_capacity(4 + 4 + 1 + payload.len());
        msg.push(MSG_FENCE);
        msg.extend_from_slice(&[0, 0, 0]); // padding
        msg.extend_from_slice(&flags.to_be_bytes());
        msg.push(payload.len() as u8);
        msg.extend_from_slice(payload);
        self.stream
            .write_all(&msg)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("发送 Fence 失败: {e}")))
    }

    /// 是否已收到服务器的 Fence 确认（服务器回应的 Fence 或主动请求）。
    pub fn fence_supported(&self) -> bool {
        self.fence_supported
    }

    /// 是否已收到服务器的 ContinuousUpdates 支持确认。
    pub fn continuous_updates_supported(&self) -> bool {
        self.continuous_updates_supported
    }

    /// 本端最近一次 EnableContinuousUpdates 的状态。
    pub fn continuous_updates_active(&self) -> bool {
        self.continuous_updates_active
    }

    /// 断开/重连复位：清除 Fence / ContinuousUpdates 的协商与激活状态。
    ///
    /// 正常重连应新建 `VncClient`（状态天然为空）；复用同一对象重连的调用方
    /// 必须在重新握手前调用本方法，避免把旧连接的支持/激活状态带进新连接。
    pub fn reset_extensions(&mut self) {
        self.continuous_updates_supported = false;
        self.continuous_updates_active = false;
        self.fence_supported = false;
    }

    /// 开启/关闭连续更新（消息 150），按 RFB 规范附带整个帧缓冲区域。
    ///
    /// 状态机：必须先收到服务器的 EndOfContinuousUpdates（支持确认）才能开启；
    /// 开启时先发一条 Fence 请求做数据流同步（BlockBefore），关闭时在
    /// EnableContinuousUpdates 之后再发一条 Fence（BlockAfter），确保服务器
    /// 已处理切换。连续更新开启期间服务器会忽略增量请求，因此
    /// [`Self::request_incremental_update`] 会被节流成 no-op。
    pub async fn enable_continuous_updates(&mut self, enable: bool) -> Result<()> {
        if enable && !self.continuous_updates_supported {
            return Err(DomainError::protocol(
                "vnc",
                "服务器尚未确认 ContinuousUpdates（未收到 EndOfContinuousUpdates），不能开启",
            ));
        }
        if enable && self.continuous_updates_active {
            return Ok(()); // 幂等：重复开启不再发消息。
        }
        if enable {
            // 同步握手：确保服务器处理完之前的请求后再进入连续模式。
            if self.fence_supported {
                self.send_fence(FENCE_FLAG_BLOCK_BEFORE | FENCE_FLAG_REQUEST, b"CU")
                    .await?;
            }
        }

        self.write_enable_continuous_updates(enable).await?;
        self.continuous_updates_active = enable;

        if !enable && self.fence_supported {
            // BlockAfter：服务器处理完关闭消息后再回应，避免后续增量请求与连续更新竞态。
            self.send_fence(FENCE_FLAG_BLOCK_AFTER | FENCE_FLAG_REQUEST, b"CU")
                .await?;
        }
        Ok(())
    }

    /// 真正写出 EnableContinuousUpdates（不带状态机判断），帧缓冲尺寸变化后
    /// 需要以新坐标重发时复用。
    async fn write_enable_continuous_updates(&mut self, enable: bool) -> Result<()> {
        let mut msg = [0u8; 10];
        msg[0] = MSG_CONTINUOUS_UPDATES;
        msg[1] = u8::from(enable);
        msg[2..4].copy_from_slice(&0u16.to_be_bytes());
        msg[4..6].copy_from_slice(&0u16.to_be_bytes());
        msg[6..8].copy_from_slice(&self.width.to_be_bytes());
        msg[8..10].copy_from_slice(&self.height.to_be_bytes());
        self.stream.write_all(&msg).await.map_err(|e| {
            DomainError::protocol("vnc", format!("发送 EnableContinuousUpdates 失败: {e}"))
        })
    }

    /// 处理服务器发来的 ServerFence（消息 248）：带 Request 位时必须回应。
    async fn handle_server_fence(&mut self) -> Result<()> {
        let mut padding = [0u8; 3];
        self.stream
            .read_exact(&mut padding)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取 Fence 头失败: {e}")))?;
        let flags = self
            .stream
            .read_u32()
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取 Fence flags 失败: {e}")))?;
        let len = self
            .stream
            .read_u8()
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取 Fence 长度失败: {e}")))?
            as usize;
        if len > FENCE_MAX_PAYLOAD {
            return Err(DomainError::protocol(
                "vnc",
                format!("服务器 Fence payload {len} 字节超过上限 {FENCE_MAX_PAYLOAD}"),
            ));
        }
        let mut payload = vec![0u8; len];
        self.stream
            .read_exact(&mut payload)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取 Fence payload 失败: {e}")))?;
        self.fence_supported = true;
        if flags & FENCE_FLAG_REQUEST != 0 {
            // 规范：回应时清 Request 位，并清掉本端不认识的位（本端支持低 3 位）。
            let supported = FENCE_FLAG_BLOCK_BEFORE | FENCE_FLAG_BLOCK_AFTER | FENCE_FLAG_SYNC_NEXT;
            let response = flags & !FENCE_FLAG_REQUEST & supported;
            self.send_fence(response, &payload).await?;
        }
        Ok(())
    }

    // ── 帧更新 ──

    /// 请求一帧完整更新。
    pub async fn request_full_update(&mut self) -> Result<()> {
        let mut req = [0u8; 10];
        req[0] = 3; // FramebufferUpdateRequest
        req[1] = 0; // incremental = false
                    // RFB 规格：x-position, y-position, width, height（之前误把宽高填进 x/y，
                    // 发出零尺寸请求，服务器合法地不响应——VNC 图形从未工作的根因）。
        req[2..4].copy_from_slice(&0u16.to_be_bytes());
        req[4..6].copy_from_slice(&0u16.to_be_bytes());
        req[6..8].copy_from_slice(&self.width.to_be_bytes());
        req[8..10].copy_from_slice(&self.height.to_be_bytes());
        self.stream
            .write_all(&req)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("请求画面更新失败: {e}")))?;
        Ok(())
    }

    /// 请求增量更新。连续更新开启期间服务器会忽略增量请求（RFB 规范），
    /// 因此这里直接节流为 no-op，避免无意义的请求堆积。
    pub async fn request_incremental_update(&mut self) -> Result<()> {
        if self.continuous_updates_active {
            return Ok(());
        }
        let mut req = [0u8; 10];
        req[0] = 3;
        req[1] = 1;
        req[2..4].copy_from_slice(&0u16.to_be_bytes());
        req[4..6].copy_from_slice(&0u16.to_be_bytes());
        req[6..8].copy_from_slice(&self.width.to_be_bytes());
        req[8..10].copy_from_slice(&self.height.to_be_bytes());
        self.stream
            .write_all(&req)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("请求增量更新失败: {e}")))?;
        Ok(())
    }

    /// 累积变化区域；运行时只需推送这一小块，而不是整屏 RGBA。
    fn mark_dirty(&mut self, x: u16, y: u16, w: u16, h: u16) {
        self.dirty = Some(match self.dirty.take() {
            None => (x, y, w, h),
            Some((dx, dy, dw, dh)) => {
                let x2 = x.saturating_add(w).max(dx.saturating_add(dw));
                let y2 = y.saturating_add(h).max(dy.saturating_add(dh));
                let nx = x.min(dx);
                let ny = y.min(dy);
                (nx, ny, x2.saturating_sub(nx), y2.saturating_sub(ny))
            }
        });
    }

    /// 取走并清空变化区域。
    pub fn take_dirty(&mut self) -> Option<(u16, u16, u16, u16)> {
        self.dirty.take()
    }

    /// 读取并处理一帧 FramebufferUpdate，返回处理的矩形数。
    pub async fn read_update(&mut self) -> Result<usize> {
        let msg_type = self
            .stream
            .read_u8()
            .await
            .map_err(|e| DomainError::network("vnc", format!("读取消息类型失败: {e}"), true))?;
        match msg_type {
            0 => {
                let _padding = self.stream.read_u8().await.unwrap_or(0);
                let count =
                    self.stream.read_u16().await.map_err(|e| {
                        DomainError::protocol("vnc", format!("读取矩形数量失败: {e}"))
                    })?;
                for _ in 0..count {
                    self.read_rectangle().await?;
                }
                Ok(count as usize)
            }
            1 => {
                // SetColourMapEntries: 1B padding + 2B first-colour + 2B count + count*6B
                let _ = self.stream.read_u8().await;
                let _ = self.stream.read_u16().await;
                let n = self.stream.read_u16().await.unwrap_or(0) as usize;
                let mut remaining = n * 6;
                let mut buf = [0u8; 4096];
                while remaining > 0 {
                    let take = remaining.min(buf.len());
                    self.stream
                        .read_exact(&mut buf[..take])
                        .await
                        .map_err(|e| {
                            DomainError::network("vnc", format!("读取调色板失败: {e}"), true)
                        })?;
                    remaining -= take;
                }
                Ok(0)
            }
            2 => {
                // Bell：无负载字节，正常忽略（绝不能当作协议错误断开连接）。
                Ok(0)
            }
            3 => {
                // ServerCutText: 3B padding + 4B length + length 字节文本（必须完整排空防流错位）。
                let mut pad = [0u8; 3];
                self.stream.read_exact(&mut pad).await.map_err(|e| {
                    DomainError::network("vnc", format!("读取 CutText 头失败: {e}"), true)
                })?;
                let len = self.stream.read_u32().await.map_err(|e| {
                    DomainError::network("vnc", format!("读取 CutText 长度失败: {e}"), true)
                })? as usize;
                let mut remaining = len;
                let mut preview = Vec::with_capacity(len.min(256));
                let mut buf = [0u8; 4096];
                while remaining > 0 {
                    let take = remaining.min(buf.len());
                    self.stream
                        .read_exact(&mut buf[..take])
                        .await
                        .map_err(|e| {
                            DomainError::network("vnc", format!("读取 CutText 负载失败: {e}"), true)
                        })?;
                    if preview.len() < 256 {
                        let keep = (256 - preview.len()).min(take);
                        preview.extend_from_slice(&buf[..keep]);
                    }
                    remaining -= take;
                }
                info!(
                    "VNC ServerCutText ({len}B): {}",
                    String::from_utf8_lossy(&preview)
                );
                Ok(0)
            }
            150 => {
                // EndOfContinuousUpdates：既是扩展支持确认，也是服务器关闭
                // 连续更新后的通知。无论哪种都必须复位本端状态。
                self.continuous_updates_supported = true;
                self.continuous_updates_active = false;
                info!("VNC 服务器 ContinuousUpdates 已关闭/确认支持");
                Ok(0)
            }
            248 => {
                self.handle_server_fence().await?;
                Ok(0)
            }
            _ => Err(DomainError::protocol(
                "vnc",
                format!("未知消息类型: {msg_type}"),
            )),
        }
    }

    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    async fn read_rectangle(&mut self) -> Result<()> {
        let mut head = [0u8; 12];
        self.stream
            .read_exact(&mut head)
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取矩形头失败: {e}")))?;
        let x = u16::from_be_bytes([head[0], head[1]]);
        let y = u16::from_be_bytes([head[2], head[3]]);
        let w = u16::from_be_bytes([head[4], head[5]]);
        let h = u16::from_be_bytes([head[6], head[7]]);
        let enc = i32::from_be_bytes([head[8], head[9], head[10], head[11]]);
        // 矩形宽高来自网络：所有编码的解码缓冲都按 w×h×bpp 分配。
        // 先用帧缓冲上限校验，否则一个 65535×65535 的矩形就能申请十几 GB。
        let rect_bytes = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(self.bytes_per_pixel))
            .ok_or_else(|| DomainError::protocol("vnc", format!("矩形尺寸溢出: {w}x{h}")))?;
        if rect_bytes > MAX_FRAMEBUFFER_BYTES {
            return Err(DomainError::protocol(
                "vnc",
                format!("矩形尺寸 {w}x{h} 超过上限（{MAX_FRAMEBUFFER_BYTES} 字节）"),
            ));
        }
        // 记录变化区域，供上层只推送这一块；DesktopSize 变化按全屏处理。
        self.mark_dirty(x, y, w, h);
        // 伪编码（负值）：桌面尺寸变化 / 光标形状 / ExtendedDesktopSize。
        // 服务器通常只在客户端声明对应伪编码时才发送；未声明的视为协议异常并携带值报错。
        if enc < 0 {
            // DesktopSize：无附加数据，调整帧缓冲。
            if enc == PSEUDO_ENCODING_DESKTOP_SIZE {
                self.framebuffer = Framebuffer::new(w as u32, h as u32)?;
                self.width = w;
                self.height = h;
                self.bytes_per_pixel = 4;
                // 连续更新会沿用旧的区域坐标，尺寸变化后必须按新尺寸重发。
                if self.continuous_updates_active {
                    self.write_enable_continuous_updates(true).await?;
                }
                info!("VNC 桌面尺寸变更为 {w}x{h}");
                return Ok(());
            }
            // ExtendedDesktopSize：矩形 w/h 即新帧缓冲尺寸；随后是
            // 1 字节屏幕数 + 每屏 12 字节布局（x/y/w/h u16 BE + flags u32 BE）。
            // 单帧缓冲模型忽略各屏布局，但必须完整跳过，否则后续矩形会错位。
            if enc == PSEUDO_ENCODING_EXTENDED_DESKTOP_SIZE {
                let n_screens =
                    self.stream.read_u8().await.map_err(|e| {
                        DomainError::protocol("vnc", format!("读取屏幕数量失败: {e}"))
                    })?;
                for _ in 0..n_screens {
                    let mut layout = [0u8; 12];
                    self.stream.read_exact(&mut layout).await.map_err(|e| {
                        DomainError::protocol("vnc", format!("读取屏幕布局失败: {e}"))
                    })?;
                }
                self.framebuffer = Framebuffer::new(w as u32, h as u32)?;
                self.width = w;
                self.height = h;
                self.bytes_per_pixel = 4;
                if self.continuous_updates_active {
                    self.write_enable_continuous_updates(true).await?;
                }
                info!("VNC 桌面尺寸变更为 {w}x{h}（{n_screens} 个屏幕）");
                return Ok(());
            }
            // Cursor 伪编码（RFC 6143）：矩形头 w/h 即光标图像尺寸，
            // 数据 = hotspotX(u16) + hotspotY(u16) + 像素(w*h*bpp) + 掩码(ceil(w/8)*h)。
            // 旧实现错误地又读了一次宽高（多读 8 字节）导致后续帧错位卡死。
            if enc == PSEUDO_ENCODING_CURSOR {
                let mut hotspot = [0u8; 4];
                self.stream
                    .read_exact(&mut hotspot)
                    .await
                    .map_err(|e| DomainError::protocol("vnc", format!("读取光标热点失败: {e}")))?;
                let cw = w as usize;
                let ch = h as usize;
                let pix = cw
                    .checked_mul(ch)
                    .and_then(|n| n.checked_mul(self.bytes_per_pixel))
                    .ok_or_else(|| DomainError::protocol("vnc", "光标像素数据长度溢出"))?;
                let mut skip = vec![0u8; pix];
                self.stream
                    .read_exact(&mut skip)
                    .await
                    .map_err(|e| DomainError::protocol("vnc", format!("读取光标像素失败: {e}")))?;
                let mask_len = cw.div_ceil(8) * ch;
                let mut mask = vec![0u8; mask_len];
                self.stream
                    .read_exact(&mut mask)
                    .await
                    .map_err(|e| DomainError::protocol("vnc", format!("读取光标掩码失败: {e}")))?;
                return Ok(());
            }
            return Err(DomainError::protocol(
                "vnc",
                format!("收到未处理的伪编码 {enc}（矩形 {x},{y} {w}x{h}）"),
            ));
        }

        match enc {
            0 => {
                // Raw
                let len = w as usize * h as usize * self.bytes_per_pixel;
                let mut data = vec![0u8; len];
                self.stream
                    .read_exact(&mut data)
                    .await
                    .map_err(|e| DomainError::protocol("vnc", format!("读取 Raw 像素失败: {e}")))?;
                self.framebuffer.put_rect(x, y, w, h, &data)?;
            }
            1 => {
                // CopyRect
                let sx = self.stream.read_u16().await.unwrap_or(0);
                let sy = self.stream.read_u16().await.unwrap_or(0);
                // 常见路径：在帧缓冲内原地 memmove，不再整屏克隆（1080p 旧路径每次 8.29 MB）。
                // 越界（服务器给的源/目标超出屏幕）才回退到带零填充的裁剪语义。
                if !self.framebuffer.copy_rect(x, y, sx, sy, w, h)? {
                    let snapshot = self.framebuffer.rgba();
                    let data = copy_rect_pixels(
                        &snapshot,
                        self.framebuffer.width as usize,
                        self.framebuffer.height as usize,
                        sx,
                        sy,
                        w,
                        h,
                    );
                    self.framebuffer.put_rgba_rect(x, y, w, h, &data)?;
                }
            }
            2 => {
                // RRE：背景像素 + 子矩形数量 + 每个子矩形（像素 + x/y/w/h，均相对本矩形）。
                let bg = self.read_pixel().await?;
                let count = self.stream.read_u16().await.map_err(|e| {
                    DomainError::protocol("vnc", format!("读取 RRE 子矩形数量失败: {e}"))
                })? as usize;
                self.framebuffer.fill_rect(x, y, w, h, &bg)?;
                for _ in 0..count {
                    let color = self.read_pixel().await?;
                    let sx = self.stream.read_u16().await.unwrap_or(0);
                    let sy = self.stream.read_u16().await.unwrap_or(0);
                    let sw = self.stream.read_u16().await.unwrap_or(0);
                    let sh = self.stream.read_u16().await.unwrap_or(0);
                    // fill_rect 自行裁剪越界子矩形；saturating_add 防止坐标回绕。
                    self.framebuffer.fill_rect(
                        x.saturating_add(sx),
                        y.saturating_add(sy),
                        sw,
                        sh,
                        &color,
                    )?;
                }
            }
            5 => {
                // Hextile
                self.read_hextile(x, y, w, h).await?;
            }
            7 => {
                // Tight（仅非 JPEG 子集）
                self.read_tight(x, y, w, h).await?;
            }
            16 => {
                // ZRLE：整个矩形一个 4 字节长度 + 一条持续 zlib 流的一段。
                let len =
                    self.stream.read_u32().await.map_err(|e| {
                        DomainError::protocol("vnc", format!("读取 ZRLE 长度失败: {e}"))
                    })? as usize;
                if len > MAX_FRAMEBUFFER_BYTES {
                    return Err(DomainError::protocol("vnc", "ZRLE 压缩块过大"));
                }
                let mut compressed = vec![0u8; len];
                self.stream.read_exact(&mut compressed).await.map_err(|e| {
                    DomainError::protocol("vnc", format!("读取 ZRLE 压缩数据失败: {e}"))
                })?;
                let raw = self.zrle_zlib.inflate_chunk(
                    &compressed,
                    (w as usize)
                        .saturating_mul(h as usize)
                        .saturating_mul(4)
                        .saturating_add(1024 * 1024),
                )?;
                let pixels = decode_zrle_tiles(&raw, w as usize, h as usize)?;
                self.framebuffer.put_rect(x, y, w, h, &pixels)?;
            }
            _ => {
                return Err(DomainError::protocol(
                    "vnc",
                    format!(
                        "服务器使用了未协商的编码 {enc}，已协商: {:?}",
                        ENCODING_FALLBACK
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Tight 编码：compression-control →（可选 filter/palette）→ 紧凑长度 + zlib 数据。
    /// sub=9 为 JpegCompression：紧凑长度 + JPEG 字节流（不经过 zlib）。
    async fn read_tight(&mut self, x: u16, y: u16, w: u16, h: u16) -> Result<()> {
        let control =
            self.stream.read_u8().await.map_err(|e| {
                DomainError::protocol("vnc", format!("读取 Tight 控制字节失败: {e}"))
            })?;
        // 低 4 位是 zlib 流重置掩码（即使 Fill/JPEG 也要先重置）。
        for (i, stream) in self.tight_zlib.iter_mut().enumerate() {
            if control & (1 << i) != 0 {
                stream.reset();
            }
        }
        // bits 7-4：0..7 = BasicCompression（低 2 位选流，bit 2 表示显式 filter），
        // 8 = FillCompression，9 = JpegCompression。
        let sub = control >> 4;
        let pixels = match sub {
            0..=7 => {
                let stream_id = (sub & 0x03) as usize;
                let filter = if sub & 0x04 != 0 {
                    let id = self.stream.read_u8().await.map_err(|e| {
                        DomainError::protocol("vnc", format!("读取 Tight filter-id 失败: {e}"))
                    })?;
                    match id {
                        0 => TightFilter::Copy,
                        2 => TightFilter::Gradient,
                        1 => {
                            let n = self.stream.read_u8().await.map_err(|e| {
                                DomainError::protocol(
                                    "vnc",
                                    format!("读取 Tight 调色板大小失败: {e}"),
                                )
                            })? as usize
                                + 1;
                            let mut colors = Vec::with_capacity(n);
                            for _ in 0..n {
                                let mut tp = [0u8; 3];
                                self.stream.read_exact(&mut tp).await.map_err(|e| {
                                    DomainError::protocol(
                                        "vnc",
                                        format!("读取 Tight 调色板失败: {e}"),
                                    )
                                })?;
                                // TPIXEL = [R,G,B]，帧缓冲需要 BGRX。
                                colors.push([tp[2], tp[1], tp[0], 0]);
                            }
                            TightFilter::Palette { colors }
                        }
                        other => {
                            return Err(DomainError::protocol(
                                "vnc",
                                format!("未知 Tight filter-id {other}"),
                            ));
                        }
                    }
                } else {
                    TightFilter::Copy
                };
                let palette_colors = match &filter {
                    TightFilter::Palette { colors } => Some(colors.len()),
                    _ => None,
                };
                let data_size = tight_data_size(w as usize, h as usize, palette_colors);
                if data_size > MAX_FRAMEBUFFER_BYTES {
                    return Err(DomainError::protocol("vnc", "Tight 矩形数据过大"));
                }
                // 过滤后不足 12 字节时服务器不压缩、也不发长度字段，直接跟原数据。
                let filtered = if data_size < 12 {
                    let mut raw = vec![0u8; data_size];
                    self.stream.read_exact(&mut raw).await.map_err(|e| {
                        DomainError::protocol("vnc", format!("读取 Tight 原始数据失败: {e}"))
                    })?;
                    raw
                } else {
                    let len = self.read_compact_len().await?;
                    if len > MAX_FRAMEBUFFER_BYTES {
                        return Err(DomainError::protocol("vnc", "Tight 压缩块过大"));
                    }
                    let mut compressed = vec![0u8; len];
                    self.stream.read_exact(&mut compressed).await.map_err(|e| {
                        DomainError::protocol("vnc", format!("读取 Tight 压缩数据失败: {e}"))
                    })?;
                    self.tight_zlib[stream_id]
                        .inflate_chunk(&compressed, data_size.saturating_add(1024 * 1024))?
                };
                decode_tight_pixels(&filtered, w as usize, h as usize, filter)?
            }
            8 => {
                // FillCompression：一个 TPIXEL 填满整个矩形。
                let mut tp = [0u8; 3];
                self.stream.read_exact(&mut tp).await.map_err(|e| {
                    DomainError::protocol("vnc", format!("读取 Tight 填充色失败: {e}"))
                })?;
                decode_tight_fill(&tp, w as usize, h as usize)?
            }
            9 => {
                // JpegCompression：control byte → 紧凑长度 → JPEG 字节流。
                // 不经 zlib 流、不过滤器；由 jpeg-decoder 解成 RGB24 再转 BGRX。
                let len = self.read_compact_len().await?;
                if len > MAX_FRAMEBUFFER_BYTES {
                    return Err(DomainError::protocol("vnc", "Tight JPEG 数据过大"));
                }
                let mut jpeg = vec![0u8; len];
                self.stream.read_exact(&mut jpeg).await.map_err(|e| {
                    DomainError::protocol("vnc", format!("读取 Tight JPEG 数据失败: {e}"))
                })?;
                decode_tight_jpeg(&jpeg, w as usize, h as usize)?
            }
            other => {
                return Err(DomainError::protocol(
                    "vnc",
                    format!("非法 Tight 子编码 {other}"),
                ));
            }
        };
        self.framebuffer.put_rect(x, y, w, h, &pixels)
    }

    /// Tight 的 1~3 字节紧凑长度编码。
    async fn read_compact_len(&mut self) -> Result<usize> {
        let b0 = self
            .stream
            .read_u8()
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取 Tight 长度失败: {e}")))?
            as usize;
        let mut len = b0 & 0x7f;
        if b0 & 0x80 != 0 {
            let b1 =
                self.stream.read_u8().await.map_err(|e| {
                    DomainError::protocol("vnc", format!("读取 Tight 长度失败: {e}"))
                })? as usize;
            len |= (b1 & 0x7f) << 7;
            if b1 & 0x80 != 0 {
                let b2 = self.stream.read_u8().await.map_err(|e| {
                    DomainError::protocol("vnc", format!("读取 Tight 长度失败: {e}"))
                })? as usize;
                len |= b2 << 14;
            }
        }
        Ok(len)
    }

    async fn read_hextile(&mut self, x: u16, y: u16, w: u16, h: u16) -> Result<()> {
        const TILE: usize = 16;
        let mut bg = [0u8; 4];
        let mut fg = [0u8; 4];
        let mut prev_raw = false;
        let mut prev_colored = false;

        for ty in (0..h as usize).step_by(TILE) {
            for tx in (0..w as usize).step_by(TILE) {
                let tw = TILE.min(w as usize - tx);
                let th = TILE.min(h as usize - ty);
                let mask = self.stream.read_u8().await.unwrap_or(0);

                // 规范：Raw 位一旦置位，其它位全部无意义，后面直接跟像素数据。
                if mask & HEXTILE_RAW != 0 {
                    let len = tw * th * self.bytes_per_pixel;
                    let mut data = vec![0u8; len];
                    self.stream.read_exact(&mut data).await.map_err(|e| {
                        DomainError::protocol("vnc", format!("读取 Hextile Raw 失败: {e}"))
                    })?;
                    self.framebuffer.put_rect(
                        x + tx as u16,
                        y + ty as u16,
                        tw as u16,
                        th as u16,
                        &data,
                    )?;
                    // Raw 之后 bg/fg 都不允许继续沿用。
                    bg = [0u8; 4];
                    fg = [0u8; 4];
                    prev_raw = true;
                    prev_colored = false;
                    continue;
                }

                // 背景不可跨 Raw tile 沿用；前景不可跨 Raw 或 SubrectsColored tile 沿用。
                if prev_raw {
                    bg = [0u8; 4];
                }
                if prev_raw || prev_colored {
                    fg = [0u8; 4];
                }
                if mask & HEXTILE_BACKGROUND != 0 {
                    bg = self.read_pixel().await?;
                }
                if mask & HEXTILE_FOREGROUND != 0 {
                    fg = self.read_pixel().await?;
                }

                // 纯色背景直接填充，不再分配 tile 大小的 Vec 再走 put_rect。
                self.framebuffer.fill_rect(
                    x + tx as u16,
                    y + ty as u16,
                    tw as u16,
                    th as u16,
                    &bg,
                )?;

                if mask & HEXTILE_ANY_SUBRECTS != 0 {
                    let n = self.stream.read_u8().await.unwrap_or(0) as usize;
                    for _ in 0..n {
                        // colored subrect: color(4B) → x/y(1B) → w/h(1B)
                        let color = if mask & HEXTILE_SUBRECTS_COLORED != 0 {
                            self.read_pixel().await?
                        } else {
                            fg
                        };
                        let pos = self.stream.read_u8().await.unwrap_or(0);
                        let size = self.stream.read_u8().await.unwrap_or(0);
                        let sx = (pos >> 4) as usize;
                        let sy = (pos & 0x0F) as usize;
                        let sw = (size >> 4) as usize + 1;
                        let sh = (size & 0x0F) as usize + 1;
                        self.framebuffer.fill_rect(
                            x + tx as u16 + sx as u16,
                            y + ty as u16 + sy as u16,
                            sw as u16,
                            sh as u16,
                            &color,
                        )?;
                    }
                }
                prev_raw = false;
                prev_colored = mask & HEXTILE_SUBRECTS_COLORED != 0;
            }
        }
        Ok(())
    }

    async fn read_pixel(&mut self) -> Result<[u8; 4]> {
        let mut p = [0u8; 4];
        self.stream
            .read_exact(&mut p[..self.bytes_per_pixel])
            .await
            .map_err(|e| DomainError::protocol("vnc", format!("读取颜色失败: {e}")))?;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framebuffer_rejects_overflowing_size() {
        // 旧的 u32 乘法会回绕成 0 或约 4GB 的分配；必须明确报错。
        assert!(Framebuffer::new(32768, 32768).is_err());
        assert!(Framebuffer::new(65535, 65535).is_err());
        assert!(Framebuffer::new(2, 2).is_ok());
    }

    #[test]
    fn put_rect_rejects_short_data() {
        let fb = Framebuffer::new(2, 1).unwrap();
        assert!(fb.put_rect(0, 0, 2, 1, &[0, 0, 255, 0]).is_err());
        assert!(fb.put_rect(0, 0, 1, 1, &[0, 0, 255, 0]).is_ok());
        assert_eq!(&fb.rgba()[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn rgba_rect_clamps_to_framebuffer() {
        let fb = Framebuffer::new(2, 2).unwrap();
        // 红、绿 / 蓝、白（BGRX 小端）。
        let data = vec![0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
        fb.put_rect(0, 0, 2, 2, &data).unwrap();
        // 从 x=1 请求 3 列，应只返回 1 列 × 2 行，而不是把下一行行首当本行尾部。
        let rect = fb.rgba_rect(1, 0, 3, 2);
        assert_eq!(rect.len(), 8);
        assert_eq!(&rect[0..4], &[0, 255, 0, 255]);
        assert_eq!(&rect[4..8], &[255, 255, 255, 255]);
        assert!(fb.rgba_rect(5, 0, 2, 2).is_empty());
    }

    #[test]
    fn copy_rect_source_is_clamped() {
        let fb = Framebuffer::new(2, 2).unwrap();
        let data = vec![0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
        fb.put_rect(0, 0, 2, 2, &data).unwrap();
        let snapshot = fb.rgba();
        let out = copy_rect_pixels(&snapshot, 2, 2, 1, 0, 3, 2);
        assert_eq!(out.len(), 3 * 2 * 4);
        assert_eq!(&out[0..4], &[0, 255, 0, 255]);
        assert_eq!(&out[4..8], &[0, 0, 0, 0], "越界源列应保持为零");
        assert_eq!(&out[12..16], &[255, 255, 255, 255]);

        let below = copy_rect_pixels(&snapshot, 2, 2, 0, 5, 1, 1);
        assert_eq!(below, vec![0u8; 4], "越界源行应保持为零");
    }

    /// 4×2 帧缓冲，R 通道 = 行主序号（1..=8）。
    fn gradient_fb() -> Framebuffer {
        let fb = Framebuffer::new(4, 2).unwrap();
        let mut data = Vec::new();
        for i in 1..=8u8 {
            data.extend_from_slice(&[0, 0, i * 10, 0]);
        }
        fb.put_rect(0, 0, 4, 2, &data).unwrap();
        fb
    }

    fn red_row(fb: &Framebuffer, y: u16) -> Vec<u8> {
        fb.rgba_rect(0, y, 4, 1)
            .chunks_exact(4)
            .map(|p| p[0])
            .collect()
    }

    #[test]
    fn copy_rect_overlap_is_memmove_semantics() {
        let fb = gradient_fb();
        // 向右重叠（目标在源右侧）：必须先把最右的源像素搬走。
        assert!(fb.copy_rect(1, 0, 0, 0, 3, 1).unwrap());
        assert_eq!(red_row(&fb, 0), vec![10, 10, 20, 30]);
        // 向下重叠（目标在源下方）：必须自底向上遍历行。
        let fb = gradient_fb();
        assert!(fb.copy_rect(0, 1, 0, 0, 4, 1).unwrap());
        assert_eq!(red_row(&fb, 1), vec![10, 20, 30, 40]);
        // 向上重叠（目标在源上方）：自上而下即可。
        let fb = gradient_fb();
        assert!(fb.copy_rect(0, 0, 0, 1, 4, 1).unwrap());
        assert_eq!(red_row(&fb, 0), vec![50, 60, 70, 80]);
        // 越界返回 false，由调用方回退到零填充裁剪路径。
        assert!(!fb.copy_rect(3, 0, 0, 0, 2, 1).unwrap());
        assert!(!fb.copy_rect(0, 0, 5, 0, 1, 1).unwrap());
    }

    #[test]
    fn fill_rect_clips_and_converts_bgrx() {
        let fb = Framebuffer::new(3, 2).unwrap();
        // BGRX 绿 [0,255,0] → RGBA [0,255,0,255]。
        fb.fill_rect(2, 1, 5, 5, &[0, 255, 0, 0]).unwrap();
        let all = fb.rgba();
        let (row, col, row_px) = (1usize, 2usize, 3usize);
        let off = (row * row_px + col) * 4;
        assert_eq!(&all[off..][..4], &[0, 255, 0, 255]);
        assert_eq!(&all[0..4], &[0, 0, 0, 0], "未填充区域保持原样");
        // 完全越界不应 panic。
        fb.fill_rect(10, 10, 2, 2, &[0, 0, 0, 0]).unwrap();
    }

    #[test]
    fn hextile_mask_bits_match_rfb_spec() {
        // 回归：旧实现把五个位整体左移了一位，导致解码错位、画面雪花。
        assert_eq!(HEXTILE_RAW, 0x01);
        assert_eq!(HEXTILE_BACKGROUND, 0x02);
        assert_eq!(HEXTILE_FOREGROUND, 0x04);
        assert_eq!(HEXTILE_ANY_SUBRECTS, 0x08);
        assert_eq!(HEXTILE_SUBRECTS_COLORED, 0x10);
    }

    #[test]
    fn vnc_des_key_is_bit_reversed() {
        // 参考实现（pyDes + RFB 位反转规则）：password -> 0e86ceceeef64e26
        assert_eq!(vnc_auth::des_key_bytes("password"), {
            let mut k = [0u8; 8];
            k.copy_from_slice(&[0x0e, 0x86, 0xce, 0xce, 0xee, 0xf6, 0x4e, 0x26]);
            k
        });
    }

    #[test]
    fn vnc_des_challenge_response_vector() {
        // 参考向量（独立 DES 实现生成）：
        // password="password", challenge=000102..0f → b866924125c8eebb9debc1db61c538e2
        let mut challenge = [0u8; 16];
        for (i, b) in challenge.iter_mut().enumerate() {
            *b = i as u8;
        }
        assert_eq!(
            vnc_auth::challenge_response(&challenge, "password"),
            [
                0xb8, 0x66, 0x92, 0x41, 0x25, 0xc8, 0xee, 0xbb, 0x9d, 0xeb, 0xc1, 0xdb, 0x61, 0xc5,
                0x38, 0xe2,
            ]
        );
    }

    #[test]
    fn vnc_des_password_truncated_to_8() {
        // 超长密码只取前 8 字节。
        let a = vnc_auth::challenge_response(&[0u8; 16], "abcdefgh");
        let b = vnc_auth::challenge_response(&[0u8; 16], "abcdefgh-extra");
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn server_init_name_drains_tail_and_keeps_prefix() {
        let data: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();
        let mut cur: &[u8] = &data;
        let kept = read_server_init_name(&mut cur, data.len()).await.unwrap();
        assert_eq!(kept.len(), 4096, "仅保留前 4096 字节用于展示");
        assert_eq!(kept, data[..4096]);
        assert!(
            cur.is_empty(),
            "超出 4096 的桌面名必须全部排空，实际剩余 {} 字节",
            cur.len()
        );

        let short = b"desktop";
        let mut cur: &[u8] = short;
        let kept = read_server_init_name(&mut cur, short.len()).await.unwrap();
        assert_eq!(kept, short);
        assert!(cur.is_empty());
    }

    /// 诊断用：抓取本地 VNC 服务的首帧 RGBA（默认忽略，不进常规测试）。
    #[tokio::test]
    #[ignore]
    async fn dump_live_frame() {
        let creds = VncCredentials {
            username: None,
            password: Some(std::env::var("VNC_PASS").unwrap_or_else(|_| "testpass".into())),
        };
        let host = std::env::var("VNC_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let port: u16 = std::env::var("VNC_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5901);
        let mut c = VncClient::connect(&host, port, &creds).await.unwrap();
        c.request_full_update().await.unwrap();
        for i in 0..5 {
            match c.read_update().await {
                Ok(n) => println!("UPDATE {i}: {n} rects"),
                Err(e) => {
                    println!("UPDATE {i} ERROR: {e}");
                    break;
                }
            }
            c.request_incremental_update().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let (w, h) = c.size();
        let rgba = c.framebuffer.rgba();
        std::fs::create_dir_all("target").ok();
        std::fs::write("target/vnc_frame.raw", &rgba).unwrap();
        println!(
            "FRAME {w}x{h} bytes={} bpp={}",
            rgba.len(),
            c.bytes_per_pixel
        );
    }
}
