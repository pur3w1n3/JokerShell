//! 双路径视频解码管线：GPU 优先、CPU 兜底、失败降级与统计。
//!
//! 管线只产出 [`DecodedFrame`]，不做上屏；RDP/VNC 适配器负责把结果写回帧缓冲。
//! 关键约束：
//! - 切换解码器后 H.264 参考帧已失效，必须丢弃到下一个 IDR；
//! - `InvalidData` 只丢帧，不切换（换解码器也没用）；
//! - 没有解码组件时 [`VideoPipeline::avc_support`] 必须为 false，
//!   调用方（EGFX handler）据此保持 `AVC_DISABLED`。

use std::sync::Arc;
use std::time::Instant;

use crate::decoders::VideoDecoder;
use crate::probe::{select_decoder, DecoderCandidate};
use crate::stats::{GfxStats, GfxStatsSnapshot};
use crate::types::{
    AvcSupport, DecodeError, DecodedFrame, DecoderCaps, DecoderId, DegradeReason, EncodedFrame,
};

/// 连续超时多少次才降级（避免一次 GPU 抖动就误杀）。
const TIMEOUT_THRESHOLD: u32 = 3;

/// 解码策略（来自设置 `graphics.decode` 或调试环境变量）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecodePolicy {
    /// 硬件可用则硬件，失败回落 CPU。
    #[default]
    Auto,
    /// 用户偏好 GPU：与 Auto 相同的选择，但探测不到硬件时记录明确原因。
    GpuPreferred,
    /// 强制 CPU（兼容/省电/排障）。
    CpuOnly,
    /// 强制硬件（调试）：不可用时不静默回落。
    ForceHardware,
}

impl DecodePolicy {
    /// 设置字符串（auto / gpu / cpu；`force` 仅调试环境变量使用）。
    pub fn from_setting(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "cpu" => DecodePolicy::CpuOnly,
            "gpu" => DecodePolicy::GpuPreferred,
            "force" | "force-hardware" => DecodePolicy::ForceHardware,
            _ => DecodePolicy::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DecodePolicy::Auto => "auto",
            DecodePolicy::GpuPreferred => "gpu",
            DecodePolicy::CpuOnly => "cpu",
            DecodePolicy::ForceHardware => "force",
        }
    }
}

/// 解码状态（诊断展示）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipelineState {
    Hardware,
    Software,
    Failed,
}

/// 一次解码尝试的结果。
#[derive(Debug)]
pub enum DecodeOutcome {
    Decoded(DecodedFrame),
    /// 本帧不可解（坏帧/等待关键帧），解码器未切换。
    Dropped(DecodeError),
    /// 主解码器失败并已切到兜底；需要等下一个关键帧。
    FellBack {
        reason: DegradeReason,
        error: DecodeError,
    },
    /// 没有可用解码器。
    Unavailable(DegradeReason),
}

/// 双路径解码管线。
pub struct VideoPipeline {
    primary: Option<Box<dyn VideoDecoder>>,
    fallback: Option<Box<dyn VideoDecoder>>,
    policy: DecodePolicy,
    using_fallback: bool,
    failed: bool,
    /// 切换/复位后等待 IDR。
    awaiting_keyframe: bool,
    consecutive_timeouts: u32,
    degrade_reason: Option<DegradeReason>,
    stats: Arc<GfxStats>,
}

impl std::fmt::Debug for VideoPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoPipeline")
            .field("policy", &self.policy)
            .field("using_fallback", &self.using_fallback)
            .field("failed", &self.failed)
            .field("awaiting_keyframe", &self.awaiting_keyframe)
            .field("degrade_reason", &self.degrade_reason)
            .finish_non_exhaustive()
    }
}

impl VideoPipeline {
    /// 用显式候选列表构造（测试与平台后端注入）。
    pub fn from_candidates(
        policy: DecodePolicy,
        candidates: &[DecoderCandidate],
        stats: Arc<GfxStats>,
        factory: &mut dyn FnMut(DecoderId) -> Option<Box<dyn VideoDecoder>>,
    ) -> Self {
        let selection = select_decoder(candidates, policy);
        let mut primary = selection.primary.and_then(&mut *factory);
        let mut fallback = selection.fallback.and_then(&mut *factory);
        let mut reason = selection.reason;
        // 主解码器初始化失败时，兜底候选顶上，而不是整条管线判死。
        if primary.is_none() {
            primary = fallback.take();
            if primary.is_some() {
                reason = Some(DegradeReason::DecoderUnavailable);
            }
        }
        let mut pipeline = Self {
            primary,
            fallback,
            policy,
            using_fallback: false,
            failed: false,
            awaiting_keyframe: false,
            consecutive_timeouts: 0,
            degrade_reason: reason,
            stats,
        };
        if let Some(decoder) = &pipeline.primary {
            pipeline
                .stats
                .configure(decoder.id(), decoder.backend_name(), decoder.caps());
            // 成功选中也可能带原因（例如用户强制 CPU、无硬件只有软件）。
            if let Some(reason) = pipeline.degrade_reason {
                pipeline.stats.set_degrade(reason);
            }
        } else {
            pipeline.failed = true;
            let reason = pipeline.degrade_reason.unwrap_or(DegradeReason::NoDecoder);
            pipeline.degrade_reason = Some(reason);
            pipeline.stats.set_degrade(reason);
            tracing::warn!("图形解码不可用：{reason}");
        }
        pipeline
    }

    /// 打开本机默认管线：尝试动态加载可选 FFmpeg 组件。
    ///
    /// 组件缺失/损坏/ABI 不符时自动退到「无解码器」，
    /// 不阻塞应用启动；EGFX 会保持 AVC 关闭。
    pub fn open(policy: DecodePolicy) -> Self {
        Self::open_with_stats(policy, Arc::new(GfxStats::new()))
    }

    pub fn open_with_stats(policy: DecodePolicy, stats: Arc<GfxStats>) -> Self {
        #[cfg(feature = "ffmpeg-plugin")]
        {
            use std::sync::Arc as StdArc;

            match crate::plugin::FfmpegPlugin::load_from_default_path() {
                Ok(plugin) => {
                    let plugin = StdArc::new(plugin);
                    let candidates = plugin.candidates();
                    let mut factory = |id: DecoderId| plugin.create_decoder(id);
                    Self::from_candidates(policy, &candidates, stats, &mut factory)
                }
                Err(err) => {
                    let reason = err.degrade_reason();
                    tracing::warn!("加载 FFmpeg 图形组件失败：{err}（{reason}）");
                    let mut pipeline =
                        Self::from_candidates(policy, &[], stats.clone(), &mut |_| None);
                    // from_candidates 在无候选时会记 NoDecoder；这里保留更具体的
                    // 组件缺失/损坏/ABI 原因，便于 UI/日志定位。
                    pipeline.degrade_reason = Some(reason);
                    stats.set_degrade(reason);
                    pipeline
                }
            }
        }
        #[cfg(not(feature = "ffmpeg-plugin"))]
        {
            stats.set_degrade(DegradeReason::NoDecoder);
            Self::from_candidates(policy, &[], stats, &mut |_| None)
        }
    }

    /// 当前能宣告的 AVC 能力。没有可用解码器时两路都是 false。
    pub fn avc_support(&self) -> AvcSupport {
        if self.failed {
            return AvcSupport::disabled();
        }
        let Some(decoder) = &self.primary else {
            return AvcSupport::disabled();
        };
        let caps = decoder.caps();
        AvcSupport {
            avc420: caps.avc420,
            avc444: caps.avc444,
        }
    }

    /// 当前解码器能力（无解码器时全 false）。
    pub fn caps(&self) -> DecoderCaps {
        self.primary.as_ref().map(|d| d.caps()).unwrap_or_default()
    }

    pub fn is_usable(&self) -> bool {
        self.primary.is_some() && !self.failed
    }

    pub fn active_decoder(&self) -> DecoderId {
        self.primary
            .as_ref()
            .map(|d| d.id())
            .unwrap_or(DecoderId::None)
    }

    pub fn state(&self) -> PipelineState {
        if self.failed || self.primary.is_none() {
            PipelineState::Failed
        } else if self.caps().hardware {
            PipelineState::Hardware
        } else {
            PipelineState::Software
        }
    }

    pub fn policy(&self) -> DecodePolicy {
        self.policy
    }

    pub fn degrade_reason(&self) -> Option<DegradeReason> {
        self.degrade_reason
    }

    pub fn stats(&self) -> &Arc<GfxStats> {
        &self.stats
    }

    pub fn snapshot(&self) -> GfxStatsSnapshot {
        self.stats.snapshot()
    }

    /// 解码一帧。
    pub fn decode(&mut self, frame: &EncodedFrame<'_>) -> DecodeOutcome {
        self.stats.record_input();
        if self.primary.is_none() || self.failed {
            self.stats.record_dropped();
            return DecodeOutcome::Unavailable(
                self.degrade_reason.unwrap_or(DegradeReason::NoDecoder),
            );
        }
        // 切换/复位后参考帧已失效：只接受关键帧，否则继续丢。
        if self.awaiting_keyframe && !frame.keyframe {
            self.stats.record_dropped();
            return DecodeOutcome::Dropped(DecodeError::InvalidData(
                "等待关键帧（IDR）".to_string(),
            ));
        }
        let started = Instant::now();
        let result = match self.primary.as_mut() {
            Some(decoder) => decoder.decode(frame),
            None => Err(DecodeError::Unavailable),
        };
        let elapsed = started.elapsed();
        match result {
            Ok(decoded) => {
                self.consecutive_timeouts = 0;
                self.awaiting_keyframe = false;
                self.stats.record_decode(elapsed, decoded.decoder);
                self.stats.record_output();
                DecodeOutcome::Decoded(decoded)
            }
            Err(err) => self.handle_error(err),
        }
    }

    fn handle_error(&mut self, err: DecodeError) -> DecodeOutcome {
        let reason = err.degrade_reason();
        self.stats.record_error(reason);
        if matches!(err, DecodeError::Timeout) {
            self.consecutive_timeouts += 1;
            if self.consecutive_timeouts < TIMEOUT_THRESHOLD {
                self.stats.record_dropped();
                return DecodeOutcome::Dropped(err);
            }
        }
        if self.can_fallback(&err) {
            self.switch_to_fallback(reason);
            return DecodeOutcome::FellBack { reason, error: err };
        }
        // 坏帧只丢；兜底路径也失败则标记不可用（上层保留最后一帧）。
        if matches!(err, DecodeError::InvalidData(_)) {
            self.stats.record_dropped();
            return DecodeOutcome::Dropped(err);
        }
        if self.using_fallback {
            self.failed = true;
        }
        self.degrade_reason = Some(reason);
        self.stats.record_dropped();
        DecodeOutcome::Dropped(err)
    }

    fn can_fallback(&self, err: &DecodeError) -> bool {
        if self.fallback.is_none() || self.using_fallback {
            return false;
        }
        match err {
            DecodeError::InvalidData(_) => false,
            DecodeError::Timeout => self.consecutive_timeouts >= TIMEOUT_THRESHOLD,
            other => other.is_fallback_worthy(),
        }
    }

    fn switch_to_fallback(&mut self, reason: DegradeReason) {
        self.primary = self.fallback.take();
        self.using_fallback = true;
        self.awaiting_keyframe = true;
        self.consecutive_timeouts = 0;
        self.degrade_reason = Some(reason);
        if let Some(decoder) = &mut self.primary {
            decoder.reset();
            self.stats
                .configure(decoder.id(), decoder.backend_name(), decoder.caps());
        }
        self.stats.record_fallback(reason);
        tracing::warn!(
            "图形解码已回落到 {}（原因：{reason}）",
            self.active_decoder().as_str()
        );
    }

    /// 复位（EGFX ResetGraphics / 重新协商）：下一次必须等 IDR。
    pub fn reset(&mut self) {
        if let Some(decoder) = self.primary.as_mut() {
            decoder.reset();
        }
        if let Some(decoder) = self.fallback.as_mut() {
            decoder.reset();
        }
        self.awaiting_keyframe = self.primary.is_some();
        self.consecutive_timeouts = 0;
        if self.failed && self.primary.is_some() {
            self.failed = false;
        }
    }

    /// 冲刷延迟帧（当前只透传给主解码器）。
    pub fn flush(&mut self) -> Vec<DecodedFrame> {
        self.primary
            .as_mut()
            .and_then(|d| d.flush().ok())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoders::null::UnavailableDecoder;
    use crate::types::{DecoderCaps, PixelData, Rect};
    use std::collections::VecDeque;
    use std::time::Duration;

    /// 测试用假解码器：按脚本成功/失败，成功时返回 2×2 RGBA。
    struct FakeDecoder {
        id: DecoderId,
        caps: DecoderCaps,
        script: VecDeque<Result<(), DecodeError>>,
    }

    impl FakeDecoder {
        fn new(id: DecoderId, caps: DecoderCaps, script: Vec<Result<(), DecodeError>>) -> Self {
            Self {
                id,
                caps,
                script: script.into(),
            }
        }
    }

    impl VideoDecoder for FakeDecoder {
        fn id(&self) -> DecoderId {
            self.id
        }

        fn caps(&self) -> DecoderCaps {
            self.caps
        }

        fn decode(&mut self, _frame: &EncodedFrame<'_>) -> Result<DecodedFrame, DecodeError> {
            match self.script.pop_front().unwrap_or(Ok(())) {
                Ok(()) => Ok(DecodedFrame {
                    pixels: PixelData::Rgba8 {
                        data: vec![255u8; 2 * 2 * 4],
                        stride: 8,
                    },
                    width: 2,
                    height: 2,
                    dst: Rect::default(),
                    decoder: self.id,
                    decode_time: Duration::ZERO,
                }),
                Err(e) => Err(e),
            }
        }

        fn reset(&mut self) {}
    }

    fn key_frame() -> EncodedFrame<'static> {
        let data: &'static [u8] = &[0, 0, 1, 0x65, 1];
        EncodedFrame::new(crate::types::Codec::H264, data, true)
    }

    fn delta_frame() -> EncodedFrame<'static> {
        let data: &'static [u8] = &[0, 0, 1, 0x41, 1];
        EncodedFrame::new(crate::types::Codec::H264, data, false)
    }

    #[test]
    fn no_components_keeps_avc_disabled() {
        let stats = Arc::new(GfxStats::new());
        let pipeline =
            VideoPipeline::from_candidates(DecodePolicy::Auto, &[], stats.clone(), &mut |_| None);
        assert!(!pipeline.is_usable());
        assert_eq!(pipeline.avc_support(), AvcSupport::disabled());
        assert_eq!(pipeline.state(), PipelineState::Failed);
        let snap = stats.snapshot();
        assert!(!snap.avc420);
        assert_eq!(snap.degrade_reason.as_deref(), Some("no-decoder"));
    }

    #[test]
    fn gpu_failure_falls_back_to_cpu_and_waits_keyframe() {
        let stats = Arc::new(GfxStats::new());
        let candidates = [
            DecoderCandidate::new(
                DecoderId::FfmpegD3d11Va,
                DecoderCaps::hardware(true, true),
                true,
            ),
            DecoderCandidate::new(
                DecoderId::FfmpegSoftware,
                DecoderCaps::software(true, true),
                true,
            ),
        ];
        let mut pipeline = VideoPipeline::from_candidates(
            DecodePolicy::Auto,
            &candidates,
            stats.clone(),
            &mut |id| {
                let (caps, script) = if id == DecoderId::FfmpegD3d11Va {
                    (
                        DecoderCaps::hardware(true, true),
                        vec![Err(DecodeError::DeviceLost)],
                    )
                } else {
                    (DecoderCaps::software(true, true), vec![Ok(())])
                };
                Some(Box::new(FakeDecoder::new(id, caps, script)))
            },
        );
        assert_eq!(pipeline.state(), PipelineState::Hardware);
        // GPU 解码失败 → 回落，本帧丢弃。
        match pipeline.decode(&key_frame()) {
            DecodeOutcome::FellBack { reason, .. } => {
                assert_eq!(reason, DegradeReason::DeviceLost)
            }
            other => panic!("期望回落，实际 {other:?}"),
        }
        assert_eq!(pipeline.state(), PipelineState::Software);
        assert_eq!(pipeline.active_decoder(), DecoderId::FfmpegSoftware);
        assert_eq!(stats.snapshot().fallback_count, 1);
        // 切换后 delta 帧必须继续丢弃，直到关键帧。
        assert!(matches!(
            pipeline.decode(&delta_frame()),
            DecodeOutcome::Dropped(_)
        ));
        assert!(matches!(
            pipeline.decode(&key_frame()),
            DecodeOutcome::Decoded(_)
        ));
    }

    #[test]
    fn forced_cpu_never_touches_hardware() {
        let stats = Arc::new(GfxStats::new());
        let candidates = [
            DecoderCandidate::new(
                DecoderId::FfmpegD3d11Va,
                DecoderCaps::hardware(true, true),
                true,
            ),
            DecoderCandidate::new(
                DecoderId::FfmpegSoftware,
                DecoderCaps::software(true, true),
                true,
            ),
        ];
        let mut created = Vec::new();
        let pipeline = VideoPipeline::from_candidates(
            DecodePolicy::CpuOnly,
            &candidates,
            stats.clone(),
            &mut |id| {
                created.push(id);
                Some(Box::new(FakeDecoder::new(
                    id,
                    DecoderCaps::software(true, true),
                    vec![],
                )))
            },
        );
        assert_eq!(created, vec![DecoderId::FfmpegSoftware]);
        assert_eq!(pipeline.state(), PipelineState::Software);
        assert!(pipeline.avc_support().avc420);
        assert_eq!(
            stats.snapshot().degrade_reason.as_deref(),
            Some("forced-cpu")
        );
    }

    #[test]
    fn invalid_data_drops_frame_without_switching() {
        let stats = Arc::new(GfxStats::new());
        let candidates = [
            DecoderCandidate::new(
                DecoderId::FfmpegD3d11Va,
                DecoderCaps::hardware(true, true),
                true,
            ),
            DecoderCandidate::new(
                DecoderId::FfmpegSoftware,
                DecoderCaps::software(true, true),
                true,
            ),
        ];
        let mut pipeline = VideoPipeline::from_candidates(
            DecodePolicy::Auto,
            &candidates,
            stats.clone(),
            &mut |id| {
                let script = if id == DecoderId::FfmpegD3d11Va {
                    vec![Err(DecodeError::InvalidData("坏帧".into()))]
                } else {
                    vec![]
                };
                let caps = if id == DecoderId::FfmpegD3d11Va {
                    DecoderCaps::hardware(true, true)
                } else {
                    DecoderCaps::software(true, true)
                };
                Some(Box::new(FakeDecoder::new(id, caps, script)))
            },
        );
        assert!(matches!(
            pipeline.decode(&key_frame()),
            DecodeOutcome::Dropped(_)
        ));
        // 不切换：仍是硬件路径。
        assert_eq!(pipeline.state(), PipelineState::Hardware);
        assert_eq!(stats.snapshot().fallback_count, 0);
    }

    #[test]
    fn timeout_switches_only_after_threshold() {
        let stats = Arc::new(GfxStats::new());
        let candidates = [
            DecoderCandidate::new(
                DecoderId::FfmpegD3d11Va,
                DecoderCaps::hardware(true, true),
                true,
            ),
            DecoderCandidate::new(
                DecoderId::FfmpegSoftware,
                DecoderCaps::software(true, true),
                true,
            ),
        ];
        let mut pipeline = VideoPipeline::from_candidates(
            DecodePolicy::Auto,
            &candidates,
            stats.clone(),
            &mut |id| {
                let script = if id == DecoderId::FfmpegD3d11Va {
                    vec![
                        Err(DecodeError::Timeout),
                        Err(DecodeError::Timeout),
                        Err(DecodeError::Timeout),
                    ]
                } else {
                    vec![]
                };
                let caps = if id == DecoderId::FfmpegD3d11Va {
                    DecoderCaps::hardware(true, true)
                } else {
                    DecoderCaps::software(true, true)
                };
                Some(Box::new(FakeDecoder::new(id, caps, script)))
            },
        );
        // 前两次超时只丢帧。
        assert!(matches!(
            pipeline.decode(&key_frame()),
            DecodeOutcome::Dropped(_)
        ));
        assert!(matches!(
            pipeline.decode(&key_frame()),
            DecodeOutcome::Dropped(_)
        ));
        assert_eq!(pipeline.state(), PipelineState::Hardware);
        // 第三次触发回落。
        assert!(matches!(
            pipeline.decode(&key_frame()),
            DecodeOutcome::FellBack { .. }
        ));
        assert_eq!(pipeline.state(), PipelineState::Software);
    }

    #[test]
    fn fallback_also_failing_marks_pipeline_failed() {
        let stats = Arc::new(GfxStats::new());
        let candidates = [
            DecoderCandidate::new(
                DecoderId::FfmpegD3d11Va,
                DecoderCaps::hardware(true, true),
                true,
            ),
            DecoderCandidate::new(
                DecoderId::FfmpegSoftware,
                DecoderCaps::software(true, true),
                true,
            ),
        ];
        let mut pipeline = VideoPipeline::from_candidates(
            DecodePolicy::Auto,
            &candidates,
            stats.clone(),
            &mut |id| {
                let script = match id {
                    DecoderId::FfmpegD3d11Va => vec![Err(DecodeError::DeviceLost)],
                    _ => vec![Err(DecodeError::DriverError("cpu 也坏了".into()))],
                };
                let caps = if id == DecoderId::FfmpegD3d11Va {
                    DecoderCaps::hardware(true, true)
                } else {
                    DecoderCaps::software(true, true)
                };
                Some(Box::new(FakeDecoder::new(id, caps, script)))
            },
        );
        assert!(matches!(
            pipeline.decode(&key_frame()),
            DecodeOutcome::FellBack { .. }
        ));
        // 兜底路径失败 → 管线不可用（上层保留最后一帧）。
        assert!(matches!(
            pipeline.decode(&key_frame()),
            DecodeOutcome::Dropped(_)
        ));
        assert!(!pipeline.is_usable());
        assert_eq!(pipeline.avc_support(), AvcSupport::disabled());
    }

    #[test]
    fn failed_primary_initialization_falls_back_to_software() {
        let stats = Arc::new(GfxStats::new());
        let candidates = [
            DecoderCandidate::new(
                DecoderId::FfmpegD3d11Va,
                DecoderCaps::hardware(true, true),
                true,
            ),
            DecoderCandidate::new(
                DecoderId::FfmpegSoftware,
                DecoderCaps::software(true, true),
                true,
            ),
        ];
        let pipeline = VideoPipeline::from_candidates(
            DecodePolicy::Auto,
            &candidates,
            stats.clone(),
            &mut |id| {
                if id == DecoderId::FfmpegD3d11Va {
                    None // 硬件设备创建失败
                } else {
                    Some(Box::new(FakeDecoder::new(
                        id,
                        DecoderCaps::software(true, true),
                        vec![],
                    )))
                }
            },
        );
        assert!(pipeline.is_usable());
        assert_eq!(pipeline.active_decoder(), DecoderId::FfmpegSoftware);
        assert_eq!(
            stats.snapshot().degrade_reason.as_deref(),
            Some("decoder-unavailable")
        );
    }

    #[test]
    fn unavailable_decoder_reports_reason() {
        let stats = Arc::new(GfxStats::new());
        let candidates = [DecoderCandidate::new(
            DecoderId::FfmpegSoftware,
            DecoderCaps::software(true, false),
            true,
        )];
        let pipeline =
            VideoPipeline::from_candidates(DecodePolicy::Auto, &candidates, stats, &mut |_| {
                Some(Box::new(UnavailableDecoder::new(
                    DegradeReason::DecoderUnavailable,
                )))
            });
        // 工厂给了 decoder 但 caps 全 false：avc 仍必须关闭。
        assert!(!pipeline.avc_support().any());
    }
}
