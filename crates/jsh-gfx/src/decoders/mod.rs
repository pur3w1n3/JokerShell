//! 可插拔视频解码器。
//!
//! `jsh-gfx` 只定义 trait 与策略；具体后端（FFmpeg 组件、平台硬解）在各自
//! 模块/子 crate 实现。协议层（`jsh-rdp` / `jsh-vnc`）通过适配器调用。

use crate::types::{DecodeError, DecodedFrame, DecoderCaps, DecoderId, EncodedFrame};

pub mod null;

/// 一个 H.264 解码器实例。
///
/// `Send` 是 IronRDP DVC 框架的要求（解码器随会话线程移动）；
/// 不要求 `Sync`，实例同一时刻只被一个线程使用。
pub trait VideoDecoder: Send {
    fn id(&self) -> DecoderId;
    fn caps(&self) -> DecoderCaps;

    /// 同步解码一帧。输入可能是 Annex B 或 AVCC，由实现归一化。
    fn decode(&mut self, frame: &EncodedFrame<'_>) -> Result<DecodedFrame, DecodeError>;

    /// 解码为 YUV 4:2:0 平面（AVC444 两路重组需要）。
    ///
    /// 必须返回「本次输入对应的那一帧」，不能缓存/延迟返回：AVC444 依赖
    /// 两次调用严格配对。默认实现表示不支持。
    fn decode_yuv420(&mut self, _frame: &EncodedFrame<'_>) -> Result<DecodedFrame, DecodeError> {
        Err(DecodeError::UnsupportedProfile)
    }

    /// 是否实现了 [`VideoDecoder::decode_yuv420`]。
    fn supports_yuv420(&self) -> bool {
        false
    }

    /// 冲刷延迟帧（B 帧/硬件队列）。实时场景通常不需要。
    fn flush(&mut self) -> Result<Vec<DecodedFrame>, DecodeError> {
        Ok(Vec::new())
    }

    /// 丢弃参考帧状态；下一次必须等关键帧。
    fn reset(&mut self);

    /// 后端可读名称（日志展示），默认用 id。
    fn backend_name(&self) -> &str {
        self.id().as_str()
    }
}
