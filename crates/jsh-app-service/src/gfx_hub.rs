//! 图形帧二进制通道枢纽（P0.1）。
//!
//! 前端通过 `gfx_subscribe` 把一个 Tauri `Channel<InvokeResponseBody>` 注册到指定会话；
//! 事件桥收到 `FrameUpdated` 后，若该会话存在二进制订阅者，就把帧编码成
//! 「40 字节包头 + 紧凑 RGBA」直接推入 Channel（大帧由 Tauri 内部 fetch 传输），
//! 不再走 base64 + JSON 的 `gfx:frame`。没有订阅者时保留旧路径作为回退，
//! 因此前端订阅失败/卸载后画面仍能继续。
//!
//! 包格式（小端，`JGF1`）：
//!
//! ```text
//! offset  size  field
//! 0       4     magic = "JGF1"
//! 4       2     version = 1
//! 6       2     kind: 0 = rect RGBA
//! 8       4     session id
//! 12      4     seq（每会话单调递增）
//! 16      2     left
//! 18      2     top
//! 20      2     width
//! 22      2     height
//! 24      2     fb_width
//! 26      2     fb_height
//! 28      4     stride（字节；紧凑行 = width * 4）
//! 32      2     format: 0 = RGBA8 紧凑
//! 34      2     flags: bit0 = full_refresh
//! 36      4     at_ms 低 32 位（Unix 毫秒；0 = 未启用延迟诊断）
//! 40      N     RGBA 像素
//! ```
//!
//! `at_ms` 只放低 32 位：前端用 `(Date.now() - atMsLo) >>> 0` 取模还原延迟，
//! 只要端到端延迟小于 49.7 天就是精确值，同时保持 40 字节定长头。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use jsh_core::SessionId;

/// 二进制帧订阅者的抽象出口（桌面壳可用 Tauri Channel / Slint 通道 / mpsc 实现）。
///
/// 返回 `Err` 表示订阅者已失效，枢纽会就地移除该订阅，避免留下“有订阅者但
/// 永远收不到帧”的半迁移状态。
pub trait FrameSink: Send + Sync {
    /// 发送一个完整的 JGF1 帧包（40 字节头 + 紧凑 RGBA 像素）。
    fn send_frame(&self, packet: Vec<u8>) -> Result<(), String>;
}

/// 基于 tokio mpsc 的订阅出口：原生桌面入口可直接从接收端拿二进制帧包。
pub struct MpscFrameSink {
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
}

impl FrameSink for MpscFrameSink {
    fn send_frame(&self, packet: Vec<u8>) -> Result<(), String> {
        self.tx.try_send(packet).map_err(|e| e.to_string())
    }
}

/// 二进制包头长度。
pub const FRAME_HEADER_LEN: usize = 40;
/// 魔数 "JGF1" 的小端 u32 读法（前端 `DataView.getUint32(0, true)`）。
pub const FRAME_MAGIC: u32 = 0x3146_474A;
/// 当前包版本。
pub const FRAME_VERSION: u16 = 1;
/// 包类型：矩形 RGBA。
pub const KIND_RECT_RGBA: u16 = 0;
/// 像素格式：紧凑 RGBA8。
pub const FORMAT_RGBA8: u16 = 0;
/// 标志位：全量刷新（前端应清空纹理/画布后再画）。
pub const FLAG_FULL_REFRESH: u16 = 0x0001;

/// 一次订阅的句柄：前端用它注销（多窗口下同一会话可有多个订阅）。
pub type GfxSubscription = u64;

/// 每会话的订阅状态（序号按会话独立，避免多会话时前端误判丢帧）。
struct SessionSubs {
    seq: u32,
    channels: Vec<(GfxSubscription, Arc<dyn FrameSink>)>,
}

/// 帧订阅枢纽：事件桥与命令层共享。
#[derive(Default)]
pub struct GfxHub {
    inner: Mutex<HashMap<SessionId, SessionSubs>>,
    next_sub: AtomicU64,
}

impl GfxHub {
    /// 注册一个二进制帧订阅（任意 [`FrameSink`]），返回订阅句柄。
    pub fn subscribe(&self, sid: SessionId, channel: Arc<dyn FrameSink>) -> GfxSubscription {
        let sub = self.next_sub.fetch_add(1, Ordering::Relaxed) + 1;
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entry(sid)
            .or_insert_with(|| SessionSubs {
                seq: 0,
                channels: Vec::new(),
            })
            .channels
            .push((sub, channel));
        sub
    }

    /// 注册一个基于 mpsc 的二进制帧订阅；调用方从接收端读取 JGF1 帧包。
    /// 队列满或接收端关闭时该订阅会被自动移除。
    pub fn subscribe_mpsc(
        &self,
        sid: SessionId,
        capacity: usize,
    ) -> (GfxSubscription, tokio::sync::mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity.max(1));
        let sub = self.subscribe(sid, Arc::new(MpscFrameSink { tx }));
        (sub, rx)
    }

    /// 注销一个订阅；最后一个订阅移除后删除会话条目。
    pub fn unsubscribe(&self, sid: SessionId, sub: GfxSubscription) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.get_mut(&sid) {
            entry.channels.retain(|(id, _)| *id != sub);
            if entry.channels.is_empty() {
                guard.remove(&sid);
            }
        }
    }

    /// 该会话当前是否有二进制订阅者（事件桥据此决定是否还发旧 JSON 事件）。
    pub fn has_subscriber(&self, sid: SessionId) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(&sid)
            .map(|e| !e.channels.is_empty())
            .unwrap_or(false)
    }

    /// 编码并推送一帧；返回是否有订阅者收到。
    ///
    /// 发送失败的 Channel（WebView 已销毁/重载）会被就地清理，下一次调用即回退到
    /// 旧 JSON 事件，不会留下“有订阅者但永远收不到”的半迁移状态。
    #[allow(clippy::too_many_arguments)]
    pub fn send_frame(
        &self,
        sid: SessionId,
        rect: (u16, u16, u16, u16),
        fb: (u16, u16),
        stride: u32,
        pixels: &[u8],
        flags: u16,
        at_ms: u64,
    ) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = guard.get_mut(&sid) else {
            return false;
        };
        if entry.channels.is_empty() {
            guard.remove(&sid);
            return false;
        }
        let seq = entry.seq;
        entry.seq = entry.seq.wrapping_add(1);
        let mut packet = encode_frame_packet(
            seq,
            sid.get() as u32,
            rect,
            fb,
            stride,
            pixels,
            flags,
            at_ms,
        );
        let mut any_sent = false;
        let mut i = 0;
        while i < entry.channels.len() {
            // 最后一个订阅者直接拿走包；多订阅者才克隆（帧通常远大于包头）。
            let is_last = i + 1 == entry.channels.len();
            let body = if is_last {
                std::mem::take(&mut packet)
            } else {
                packet.clone()
            };
            match entry.channels[i].1.send_frame(body) {
                Ok(()) => {
                    any_sent = true;
                    i += 1;
                }
                Err(err) => {
                    tracing::debug!("gfx 二进制通道发送失败，移除订阅: {err}");
                    entry.channels.remove(i);
                }
            }
        }
        if entry.channels.is_empty() {
            guard.remove(&sid);
        }
        any_sent
    }
}

/// 编码一个帧包：40 字节定长头 + 紧凑像素。
#[allow(clippy::too_many_arguments)]
pub fn encode_frame_packet(
    seq: u32,
    sid: u32,
    rect: (u16, u16, u16, u16),
    fb: (u16, u16),
    stride: u32,
    pixels: &[u8],
    flags: u16,
    at_ms: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + pixels.len());
    out.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
    out.extend_from_slice(&FRAME_VERSION.to_le_bytes());
    out.extend_from_slice(&KIND_RECT_RGBA.to_le_bytes());
    out.extend_from_slice(&sid.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&rect.0.to_le_bytes());
    out.extend_from_slice(&rect.1.to_le_bytes());
    out.extend_from_slice(&rect.2.to_le_bytes());
    out.extend_from_slice(&rect.3.to_le_bytes());
    out.extend_from_slice(&fb.0.to_le_bytes());
    out.extend_from_slice(&fb.1.to_le_bytes());
    out.extend_from_slice(&stride.to_le_bytes());
    out.extend_from_slice(&FORMAT_RGBA8.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&(at_ms as u32).to_le_bytes());
    out.extend_from_slice(pixels);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_header_layout_is_stable() {
        let pixels = vec![7u8; 4 * 3 * 2];
        let packet = encode_frame_packet(
            9,
            42,
            (1, 2, 3, 2),
            (16, 8),
            12,
            &pixels,
            1,
            0x1234_5678_9abc,
        );
        assert_eq!(packet.len(), FRAME_HEADER_LEN + pixels.len());
        let u16_at = |o: usize| u16::from_le_bytes([packet[o], packet[o + 1]]);
        let u32_at =
            |o: usize| u32::from_le_bytes([packet[o], packet[o + 1], packet[o + 2], packet[o + 3]]);
        assert_eq!(&packet[0..4], b"JGF1");
        assert_eq!(u16_at(4), FRAME_VERSION);
        assert_eq!(u16_at(6), KIND_RECT_RGBA);
        assert_eq!(u32_at(8), 42);
        assert_eq!(u32_at(12), 9);
        assert_eq!(u16_at(16), 1);
        assert_eq!(u16_at(18), 2);
        assert_eq!(u16_at(20), 3);
        assert_eq!(u16_at(22), 2);
        assert_eq!(u16_at(24), 16);
        assert_eq!(u16_at(26), 8);
        assert_eq!(u32_at(28), 12);
        assert_eq!(u16_at(32), FORMAT_RGBA8);
        assert_eq!(u16_at(34), 1);
        // 时间戳只保留低 32 位，前端按模 2^32 还原。
        assert_eq!(u32_at(36), 0x5678_9abc);
        assert_eq!(&packet[FRAME_HEADER_LEN..], &pixels[..]);
    }

    #[test]
    fn unsubscribe_removes_empty_session_entry() {
        // Channel 需要 Tauri 运行时才能构造，这里只验证无订阅时的查询/注销路径。
        let hub = GfxHub::default();
        assert!(!hub.has_subscriber(SessionId(1)));
        hub.unsubscribe(SessionId(1), 1);
        assert!(!hub.has_subscriber(SessionId(1)));
    }
}
