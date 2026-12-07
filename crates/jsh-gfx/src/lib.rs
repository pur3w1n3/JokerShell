//! 与协议无关的图形解码管线（P1）。
//!
//! 分层：
//! - [`types`]：编码帧 / 解码能力 / 像素数据 / 错误与降级原因；
//! - [`probe`]：能力矩阵与选择策略；
//! - [`pipeline`]：GPU 优先、CPU 兜底、失败降级状态机；
//! - [`stats`]：计数与解码耗时 p50/p95；
//! - [`decoders`]：可插拔 `VideoDecoder` trait；
//! - [`plugin`]（feature `ffmpeg-plugin`）：动态加载可选 FFmpeg 组件。
//!
//! 协议层（`jsh-rdp` / `jsh-vnc`）只通过适配器使用本 crate，不把 H.264
//! 解码塞进协议循环。没有解码组件时 [`VideoPipeline::avc_support`] 返回
//! 全 false，调用方必须保持 AVC 能力关闭（`AVC_DISABLED`）。

pub mod decoders;
pub mod ffmpeg_abi;
pub mod h264;
pub mod pipeline;
pub mod probe;
pub mod stats;
pub mod types;
pub mod yuv;

#[cfg(feature = "ffmpeg-plugin")]
pub mod plugin;

pub use pipeline::{DecodeOutcome, DecodePolicy, PipelineState, VideoPipeline};
pub use probe::{select_decoder, DecoderCandidate, Selection};
pub use stats::{GfxStats, GfxStatsSnapshot, Histogram};
pub use types::{
    AvcSupport, Codec, DecodeError, DecodedFrame, DecoderCaps, DecoderId, DegradeReason,
    EncodedFrame, PixelData, Rect,
};
