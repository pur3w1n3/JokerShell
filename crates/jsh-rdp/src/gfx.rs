//! EGFX AVC 接线：把 `ironrdp_egfx::decode::H264Decoder` 适配到
//! [`jsh_gfx::VideoPipeline`]。
//!
//! 能力协商规则（见 `docs/07-graphics-acceleration.md` §4.4）：
//! - 只有管线真的能解 H.264 时才宣告 AVC420；
//! - 只有 `supports_yuv420()` 为真、且 AVC444 两路配对经过验证后才宣告 AVC444；
//! - 其余情况显式 `AVC_DISABLED`，保留 V10 的 RemoteFX Progressive / ClearCodec。
//!
//! 解码失败时：
//! - 记录降级原因与统计；
//! - 返回最后一帧，避免 EGFX 会话因单帧错误断开或黑屏；
//! - 管线切到兜底后丢弃到下一个 IDR（由 `jsh-gfx` 负责）；
//! - 共享状态标记降级，下次能力协商（重连/协议重置）会回到 `AVC_DISABLED`。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ironrdp_egfx::client::GraphicsPipelineHandler;
use ironrdp_egfx::decode::{
    DecodedFrame as EgfxFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame,
};
use ironrdp_egfx::pdu::{
    CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitiesV81Flags, CapabilitiesV8Flags,
    CapabilitySet as GfxCapabilitySet,
};
use jsh_gfx::{
    AvcSupport, Codec, DecodeOutcome, DegradeReason, EncodedFrame, PixelData, Rect, VideoPipeline,
};

pub use jsh_gfx::DecodePolicy;

#[cfg(test)]
use jsh_gfx::{DecoderCaps, DecoderId};
#[cfg(test)]
use std::collections::VecDeque;

/// 会话级 AVC 状态：解码器与能力 handler 共享。
///
/// handler 在能力协商时读取；解码器在运行中标记降级。由于 IronRDP 的
/// `GraphicsPipelineClient` 只在通道建立时协商能力，降级标记真正生效
/// 是在下一次重连/协议重置（文档里明确说明，不假装能热切换）。
#[derive(Debug)]
pub struct AvcRuntimeState {
    avc420: AtomicBool,
    avc444: AtomicBool,
    degraded: AtomicBool,
    fallback_count: AtomicU64,
}

impl AvcRuntimeState {
    pub fn new(avc: AvcSupport) -> Self {
        Self {
            avc420: AtomicBool::new(avc.avc420),
            avc444: AtomicBool::new(avc.avc444),
            degraded: AtomicBool::new(false),
            fallback_count: AtomicU64::new(0),
        }
    }

    /// 当前可宣告的 AVC 能力；已降级时全部关闭。
    pub fn avc_support(&self) -> AvcSupport {
        if self.degraded.load(Ordering::Relaxed) {
            return AvcSupport::disabled();
        }
        AvcSupport {
            avc420: self.avc420.load(Ordering::Relaxed),
            avc444: self.avc444.load(Ordering::Relaxed),
        }
    }

    /// 标记降级（幂等；只在第一次记日志）。
    pub fn mark_degraded(&self, reason: DegradeReason) {
        let first = !self.degraded.swap(true, Ordering::Relaxed);
        if matches!(
            reason,
            DegradeReason::DecodeError
                | DegradeReason::DeviceLost
                | DegradeReason::UnsupportedProfile
                | DegradeReason::RepeatedTimeout
                | DegradeReason::OutOfMemory
                | DegradeReason::NoSoftwareFallback
        ) {
            self.fallback_count.fetch_add(1, Ordering::Relaxed);
        }
        if first {
            tracing::warn!("RDP 图形解码降级：{reason}；下次协商将不再宣告 AVC");
        } else {
            tracing::debug!("RDP 图形解码降级（已标记）：{reason}");
        }
    }

    pub fn degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }

    pub fn fallback_count(&self) -> u64 {
        self.fallback_count.load(Ordering::Relaxed)
    }
}

/// 按 AVC 能力生成 EGFX 能力集。
///
/// 不宣告 AVC 时显式 `AVC_DISABLED`，否则 IronRDP 会把隐含 AVC 的 V10
/// 能力集过滤掉，只剩 V8，反而失去 Progressive/ClearCodec。
pub fn capability_sets(avc: AvcSupport) -> Vec<GfxCapabilitySet> {
    if avc.avc420 && avc.avc444 {
        vec![
            GfxCapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::SMALL_CACHE,
            },
            GfxCapabilitySet::V10_4 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            GfxCapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            },
        ]
    } else if avc.avc420 {
        // 只有 AVC420：V8.1 是唯一能表达「只支持 AVC420」的能力集。
        vec![
            GfxCapabilitySet::V8_1 {
                flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
            },
            GfxCapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            },
        ]
    } else {
        vec![
            GfxCapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::SMALL_CACHE | CapabilitiesV107Flags::AVC_DISABLED,
            },
            GfxCapabilitySet::V10_4 {
                flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_DISABLED,
            },
            GfxCapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            },
        ]
    }
}

/// EGFX 图形能力 handler：根据共享 AVC 状态宣告能力集。
pub struct AvcGfxHandler {
    state: Arc<AvcRuntimeState>,
}

impl AvcGfxHandler {
    pub fn new(state: Arc<AvcRuntimeState>) -> Self {
        Self { state }
    }
}

impl GraphicsPipelineHandler for AvcGfxHandler {
    fn capabilities(&self) -> Vec<GfxCapabilitySet> {
        capability_sets(self.state.avc_support())
    }
}

/// `H264Decoder` 适配器：压缩帧 → [`VideoPipeline`] → RGBA/YUV420。
pub struct GfxH264Decoder {
    pipeline: VideoPipeline,
    state: Arc<AvcRuntimeState>,
    /// AVC444 两路配对是否已在真实解码器上验证（无验证时绝不宣告 AVC444）。
    avc444_verified: bool,
    /// 最后一帧（解码失败时返回，避免会话断开/黑屏）。
    last_rgba: Option<(Vec<u8>, u16, u16)>,
    last_yuv: Option<Yuv420Frame>,
    frames_since_log: u32,
    last_log: Instant,
}

impl GfxH264Decoder {
    pub fn new(
        pipeline: VideoPipeline,
        state: Arc<AvcRuntimeState>,
        avc444_verified: bool,
    ) -> Self {
        Self {
            pipeline,
            state,
            avc444_verified,
            last_rgba: None,
            last_yuv: None,
            frames_since_log: 0,
            last_log: Instant::now(),
        }
    }

    pub fn pipeline(&self) -> &VideoPipeline {
        &self.pipeline
    }

    fn encoded<'a>(&self, data: &'a [u8]) -> EncodedFrame<'a> {
        EncodedFrame {
            codec: Codec::H264,
            data,
            dst: Rect::default(),
            surface: 0,
            received_at: Instant::now(),
            keyframe: jsh_gfx::h264::contains_idr(data),
        }
    }

    /// 记录降级原因，并按 1 秒/120 帧输出统计（`JSH_GFX_LOG=1` 时 info，否则 debug）。
    fn note_outcome(&mut self, outcome: &DecodeOutcome) {
        match outcome {
            DecodeOutcome::Decoded(_) => {}
            DecodeOutcome::Dropped(err) => tracing::debug!("AVC 帧丢弃：{err}"),
            DecodeOutcome::FellBack { reason, error } => {
                self.state.mark_degraded(*reason);
                tracing::warn!("AVC 解码回落：{error}（{reason}）");
            }
            DecodeOutcome::Unavailable(reason) => {
                self.state.mark_degraded(*reason);
                tracing::warn!("AVC 解码不可用：{reason}");
            }
        }
        self.frames_since_log = self.frames_since_log.saturating_add(1);
        if self.frames_since_log >= 120 || self.last_log.elapsed() >= Duration::from_secs(1) {
            self.frames_since_log = 0;
            self.last_log = Instant::now();
            let summary = self.pipeline.snapshot().summary();
            if std::env::var_os("JSH_GFX_LOG").is_some() {
                tracing::info!("[GFX] {summary}");
            } else {
                tracing::debug!("[GFX] {summary}");
            }
        }
    }

    fn failure_message(&self) -> String {
        let reason = self
            .pipeline
            .degrade_reason()
            .map(|r| format!("{r}"))
            .unwrap_or_else(|| "解码失败".to_string());
        format!("AVC 解码失败且没有可用的上一帧：{reason}")
    }
}

impl H264Decoder for GfxH264Decoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<EgfxFrame> {
        let outcome = self.pipeline.decode(&self.encoded(data));
        self.note_outcome(&outcome);
        match outcome {
            DecodeOutcome::Decoded(frame) => {
                let (rgba, width, height) = frame
                    .to_rgba_bt709_full()
                    .ok_or_else(|| DecoderError::msg("解码器输出的像素格式无法转换为紧凑 RGBA"))?;
                self.last_rgba = Some((rgba.clone(), width, height));
                Ok(EgfxFrame::new(rgba, u32::from(width), u32::from(height)))
            }
            // 保持最后一帧：EGFX 会话不因单帧错误断开。
            _ => match &self.last_rgba {
                Some((rgba, width, height)) => Ok(EgfxFrame::new(
                    rgba.clone(),
                    u32::from(*width),
                    u32::from(*height),
                )),
                None => Err(DecoderError::msg(self.failure_message())),
            },
        }
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let outcome = self.pipeline.decode(&self.encoded(data));
        self.note_outcome(&outcome);
        match outcome {
            DecodeOutcome::Decoded(frame) => {
                let (width, height) = (frame.width, frame.height);
                let yuv = match frame.pixels {
                    PixelData::Yuv420 {
                        y,
                        u,
                        v,
                        y_stride,
                        uv_stride,
                    } => Yuv420Frame::new(width, height, y, y_stride, u, v, uv_stride)?,
                    PixelData::Nv12 { data, stride } => {
                        let (y, u, v, uv_stride) =
                            jsh_gfx::yuv::split_nv12(width, height, &data, stride)
                                .ok_or_else(|| DecoderError::msg("NV12 平面不完整"))?;
                        Yuv420Frame::new(width, height, y, stride, u, v, uv_stride)?
                    }
                    PixelData::Rgba8 { .. } => {
                        return Err(DecoderError::msg(
                            "当前解码器只输出 RGBA，无法满足 AVC444 的 YUV420 接口",
                        ))
                    }
                };
                self.last_yuv = Some(yuv.clone());
                Ok(yuv)
            }
            _ => self
                .last_yuv
                .clone()
                .ok_or_else(|| DecoderError::msg(self.failure_message())),
        }
    }

    fn supports_yuv420(&self) -> bool {
        self.avc444_verified && self.pipeline.is_usable() && self.pipeline.avc_support().avc444
    }

    fn wait_until_ready(&mut self) -> bool {
        let ready = self.pipeline.is_usable() && self.pipeline.avc_support().avc420;
        if !ready {
            tracing::warn!(
                "H.264 解码器未就绪（{}），本次不宣告 AVC",
                self.pipeline
                    .degrade_reason()
                    .map(|r| r.to_string())
                    .unwrap_or_else(|| "无解码组件".to_string())
            );
        }
        ready
    }

    fn reset(&mut self) {
        self.pipeline.reset();
        // 复位通常伴随分辨率/表面变化：清掉旧帧，避免把过期尺寸画回去。
        self.last_rgba = None;
        self.last_yuv = None;
    }
}

/// 队列版假解码器数据（仅测试使用）。
#[cfg(test)]
#[derive(Debug)]
enum FakeOutput {
    Rgba(u8),
    Yuv(u8),
    Fail(jsh_gfx::DecodeError),
}

#[cfg(test)]
struct FakeDecoder {
    id: DecoderId,
    caps: DecoderCaps,
    script: VecDeque<FakeOutput>,
    calls: u8,
}

#[cfg(test)]
impl FakeDecoder {
    fn new(id: DecoderId, caps: DecoderCaps, script: Vec<FakeOutput>) -> Self {
        Self {
            id,
            caps,
            script: script.into(),
            calls: 0,
        }
    }

    fn next(&mut self) -> Result<FakeOutput, jsh_gfx::DecodeError> {
        self.calls = self.calls.wrapping_add(1);
        match self.script.pop_front() {
            Some(FakeOutput::Fail(e)) => Err(e),
            Some(other) => Ok(other),
            None => {
                if self.caps.avc444 {
                    Ok(FakeOutput::Yuv(self.calls))
                } else {
                    Ok(FakeOutput::Rgba(self.calls))
                }
            }
        }
    }
}

#[cfg(test)]
impl jsh_gfx::decoders::VideoDecoder for FakeDecoder {
    fn id(&self) -> DecoderId {
        self.id
    }

    fn caps(&self) -> DecoderCaps {
        self.caps
    }

    fn decode(
        &mut self,
        _frame: &EncodedFrame<'_>,
    ) -> Result<jsh_gfx::DecodedFrame, jsh_gfx::DecodeError> {
        match self.next()? {
            FakeOutput::Rgba(fill) => Ok(rgba_frame(fill)),
            FakeOutput::Yuv(fill) => Ok(yuv_frame(fill)),
            FakeOutput::Fail(e) => Err(e),
        }
    }

    fn decode_yuv420(
        &mut self,
        _frame: &EncodedFrame<'_>,
    ) -> Result<jsh_gfx::DecodedFrame, jsh_gfx::DecodeError> {
        if !self.caps.avc444 {
            return Err(jsh_gfx::DecodeError::UnsupportedProfile);
        }
        match self.next()? {
            FakeOutput::Yuv(fill) => Ok(yuv_frame(fill)),
            FakeOutput::Rgba(fill) => Ok(rgba_frame(fill)),
            FakeOutput::Fail(e) => Err(e),
        }
    }

    fn supports_yuv420(&self) -> bool {
        self.caps.avc444
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
fn rgba_frame(fill: u8) -> jsh_gfx::DecodedFrame {
    jsh_gfx::DecodedFrame {
        pixels: PixelData::Rgba8 {
            data: vec![fill; 2 * 2 * 4],
            stride: 8,
        },
        width: 2,
        height: 2,
        dst: Rect::default(),
        decoder: DecoderId::FfmpegSoftware,
        decode_time: Duration::ZERO,
    }
}

#[cfg(test)]
fn yuv_frame(fill: u8) -> jsh_gfx::DecodedFrame {
    jsh_gfx::DecodedFrame {
        pixels: PixelData::Yuv420 {
            y: vec![16u8; 4],
            u: vec![fill; 1],
            v: vec![fill.wrapping_add(100); 1],
            y_stride: 2,
            uv_stride: 1,
        },
        width: 2,
        height: 2,
        dst: Rect::default(),
        decoder: DecoderId::FfmpegSoftware,
        decode_time: Duration::ZERO,
    }
}

#[cfg(test)]
fn pipeline_with(candidates: &[jsh_gfx::DecoderCandidate], policy: DecodePolicy) -> VideoPipeline {
    let candidates = candidates.to_vec();
    jsh_gfx::VideoPipeline::from_candidates(
        policy,
        &candidates,
        Arc::new(jsh_gfx::GfxStats::new()),
        &mut |id| {
            let caps = candidates
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.caps)
                .unwrap_or_default();
            Some(Box::new(FakeDecoder::new(id, caps, Vec::new())))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsh_gfx::DecoderCandidate;

    fn hw_caps() -> DecoderCaps {
        DecoderCaps::hardware(true, true)
    }

    fn sw_caps() -> DecoderCaps {
        DecoderCaps::software(true, true)
    }

    #[test]
    fn no_decoder_keeps_avc_disabled() {
        let sets = capability_sets(AvcSupport::disabled());
        assert!(matches!(
            sets[0],
            GfxCapabilitySet::V10_7 { flags } if flags.contains(CapabilitiesV107Flags::AVC_DISABLED)
        ));
        assert!(matches!(
            sets[1],
            GfxCapabilitySet::V10_4 { flags } if flags.contains(CapabilitiesV104Flags::AVC_DISABLED)
        ));
        assert!(matches!(
            sets[2],
            GfxCapabilitySet::V8 { flags } if flags.contains(CapabilitiesV8Flags::SMALL_CACHE)
        ));

        let pipeline = pipeline_with(&[], DecodePolicy::Auto);
        let state = Arc::new(AvcRuntimeState::new(pipeline.avc_support()));
        let handler = AvcGfxHandler::new(state);
        let sets = handler.capabilities();
        assert!(matches!(
            sets[0],
            GfxCapabilitySet::V10_7 { flags } if flags.contains(CapabilitiesV107Flags::AVC_DISABLED)
        ));
        // 没有解码器：wait_until_ready 必须为 false。
        let mut decoder = GfxH264Decoder::new(
            pipeline,
            Arc::new(AvcRuntimeState::new(AvcSupport::disabled())),
            false,
        );
        assert!(!decoder.wait_until_ready());
        assert!(!decoder.supports_yuv420());
    }

    #[test]
    fn avc420_only_uses_v8_1_and_never_advertises_444() {
        let sets = capability_sets(AvcSupport {
            avc420: true,
            avc444: false,
        });
        assert_eq!(sets.len(), 2);
        assert!(matches!(
            sets[0],
            GfxCapabilitySet::V8_1 { flags } if flags.contains(CapabilitiesV81Flags::AVC420_ENABLED)
        ));
        assert!(matches!(sets[1], GfxCapabilitySet::V8 { .. }));
    }

    #[test]
    fn avc444_advertised_only_when_capability_reports_it() {
        let sets = capability_sets(AvcSupport {
            avc420: true,
            avc444: true,
        });
        assert!(matches!(
            sets[0],
            GfxCapabilitySet::V10_7 { flags } if !flags.contains(CapabilitiesV107Flags::AVC_DISABLED)
        ));
    }

    #[test]
    fn avc444_two_views_pair_in_order() {
        let candidates = [
            DecoderCandidate::new(DecoderId::FfmpegD3d11Va, hw_caps(), true),
            DecoderCandidate::new(DecoderId::FfmpegSoftware, sw_caps(), true),
        ];
        let pipeline = pipeline_with(&candidates, DecodePolicy::Auto);
        let state = Arc::new(AvcRuntimeState::new(pipeline.avc_support()));
        let mut decoder = GfxH264Decoder::new(pipeline, state, true);
        assert!(decoder.supports_yuv420());
        // 两路必须按调用顺序返回：第 1 路 u=1，第 2 路 u=2（假解码器每次调用递增）。
        let first = decoder
            .decode_yuv420(&[0, 0, 1, 0x65, 1])
            .expect("main view");
        assert_eq!(first.u_row(0).expect("u row")[0], 1);
        let second = decoder
            .decode_yuv420(&[0, 0, 1, 0x65, 2])
            .expect("aux view");
        assert_eq!(second.u_row(0).expect("u row")[0], 2);
    }

    #[test]
    fn supports_yuv420_requires_verification_flag() {
        let candidates = [DecoderCandidate::new(
            DecoderId::FfmpegSoftware,
            sw_caps(),
            true,
        )];
        let pipeline = pipeline_with(&candidates, DecodePolicy::Auto);
        let state = Arc::new(AvcRuntimeState::new(pipeline.avc_support()));
        let unverified = GfxH264Decoder::new(pipeline, state, false);
        assert!(!unverified.supports_yuv420());
    }

    #[test]
    fn decode_failure_returns_last_frame() {
        let candidates = [DecoderCandidate::new(
            DecoderId::FfmpegSoftware,
            DecoderCaps::software(true, false),
            true,
        )];
        let pipeline = jsh_gfx::VideoPipeline::from_candidates(
            DecodePolicy::Auto,
            &candidates,
            Arc::new(jsh_gfx::GfxStats::new()),
            &mut |id| {
                Some(Box::new(FakeDecoder::new(
                    id,
                    DecoderCaps::software(true, false),
                    vec![
                        FakeOutput::Rgba(7),
                        FakeOutput::Fail(jsh_gfx::DecodeError::InvalidData("坏帧".into())),
                    ],
                )))
            },
        );
        let state = Arc::new(AvcRuntimeState::new(pipeline.avc_support()));
        let mut decoder = GfxH264Decoder::new(pipeline, state.clone(), false);
        let first = decoder.decode(&[0, 0, 1, 0x65, 1]).expect("first");
        assert_eq!(first.data()[0], 7);
        // 第二帧失败：返回上一帧而不是 Err（会话不断开）。
        let second = decoder.decode(&[0, 0, 1, 0x41, 2]).expect("cached");
        assert_eq!(second.data(), first.data());
        // 管线仍是软件路径；坏帧不触发切换。
        assert!(!state.degraded());
    }

    #[test]
    fn gpu_failure_marks_state_degraded() {
        let candidates = [
            DecoderCandidate::new(DecoderId::FfmpegD3d11Va, hw_caps(), true),
            DecoderCandidate::new(DecoderId::FfmpegSoftware, sw_caps(), true),
        ];
        let pipeline = jsh_gfx::VideoPipeline::from_candidates(
            DecodePolicy::Auto,
            &candidates,
            Arc::new(jsh_gfx::GfxStats::new()),
            &mut |id| {
                let script = if id == DecoderId::FfmpegD3d11Va {
                    vec![FakeOutput::Fail(jsh_gfx::DecodeError::DeviceLost)]
                } else {
                    vec![]
                };
                Some(Box::new(FakeDecoder::new(id, hw_caps(), script)))
            },
        );
        let state = Arc::new(AvcRuntimeState::new(pipeline.avc_support()));
        let mut decoder = GfxH264Decoder::new(pipeline, state.clone(), false);
        // 首帧就失败且没有缓存：返回 Err 是诚实的；但降级状态必须被记录。
        assert!(decoder.decode(&[0, 0, 1, 0x65, 1]).is_err());
        assert!(state.degraded());
        assert_eq!(state.avc_support(), AvcSupport::disabled());
        assert_eq!(state.fallback_count(), 1);
    }
}
