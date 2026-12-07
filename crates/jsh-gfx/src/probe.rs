//! 解码器能力探测与选择矩阵。
//!
//! 探测本身（D3D11VA / VideoToolbox / VA-API）由平台后端在打开解码器时完成；
//! 这里接收「候选 + 能力」，按用户策略选出主解码器与兜底解码器。
//! 没有候选时明确返回 `NoDecoder`：调用方必须保持 AVC 能力关闭。

use crate::pipeline::DecodePolicy;
use crate::types::{DecoderCaps, DecoderId, DegradeReason};

/// 一个可参与选择的解码器候选。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoderCandidate {
    pub id: DecoderId,
    pub caps: DecoderCaps,
    /// 探测/初始化是否成功。
    pub available: bool,
}

impl DecoderCandidate {
    pub fn new(id: DecoderId, caps: DecoderCaps, available: bool) -> Self {
        Self {
            id,
            caps,
            available,
        }
    }
}

/// 选择结果：主/兜底解码器与降级原因（成功时也可能带原因，例如强制 CPU）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub primary: Option<DecoderId>,
    pub fallback: Option<DecoderId>,
    pub reason: Option<DegradeReason>,
}

impl Selection {
    pub fn is_empty(&self) -> bool {
        self.primary.is_none()
    }
}

/// 按策略从候选里选解码器。
///
/// - `Auto` / `GpuPreferred`：硬件优先，CPU 兜底；
/// - `CpuOnly`：只用软件，记录 `ForcedCpu`；
/// - `ForceHardware`：只用硬件（调试），没有就失败，不静默回落。
pub fn select_decoder(candidates: &[DecoderCandidate], policy: DecodePolicy) -> Selection {
    let usable: Vec<&DecoderCandidate> = candidates
        .iter()
        .filter(|c| c.available && c.caps.avc420)
        .collect();
    let hardware = usable.iter().find(|c| c.caps.hardware).map(|c| c.id);
    let software = usable.iter().find(|c| !c.caps.hardware).map(|c| c.id);

    match policy {
        DecodePolicy::CpuOnly => Selection {
            primary: software,
            fallback: None,
            reason: Some(if software.is_some() {
                DegradeReason::ForcedCpu
            } else {
                DegradeReason::NoDecoder
            }),
        },
        DecodePolicy::ForceHardware => Selection {
            primary: hardware,
            fallback: None,
            reason: hardware
                .is_none()
                .then_some(DegradeReason::NoHardwareDecoder),
        },
        DecodePolicy::Auto | DecodePolicy::GpuPreferred => {
            let primary = hardware.or(software);
            Selection {
                primary,
                // 只有硬件主路径才需要 CPU 兜底；已经用软件时没有第二层。
                fallback: hardware.and(software),
                reason: match (primary, hardware) {
                    (None, _) => Some(DegradeReason::NoDecoder),
                    (Some(_), None) => Some(DegradeReason::NoHardwareDecoder),
                    (Some(_), Some(_)) => None,
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hw() -> DecoderCandidate {
        DecoderCandidate::new(
            DecoderId::FfmpegD3d11Va,
            DecoderCaps::hardware(true, true),
            true,
        )
    }

    fn sw() -> DecoderCandidate {
        DecoderCandidate::new(
            DecoderId::FfmpegSoftware,
            DecoderCaps::software(true, true),
            true,
        )
    }

    #[test]
    fn auto_prefers_hardware_with_cpu_fallback() {
        let sel = select_decoder(&[sw(), hw()], DecodePolicy::Auto);
        assert_eq!(sel.primary, Some(DecoderId::FfmpegD3d11Va));
        assert_eq!(sel.fallback, Some(DecoderId::FfmpegSoftware));
        assert_eq!(sel.reason, None);
    }

    #[test]
    fn auto_without_hardware_uses_software_and_reports_reason() {
        let sel = select_decoder(&[sw()], DecodePolicy::Auto);
        assert_eq!(sel.primary, Some(DecoderId::FfmpegSoftware));
        assert_eq!(sel.fallback, None);
        assert_eq!(sel.reason, Some(DegradeReason::NoHardwareDecoder));
    }

    #[test]
    fn forced_cpu_never_picks_hardware() {
        let sel = select_decoder(&[hw(), sw()], DecodePolicy::CpuOnly);
        assert_eq!(sel.primary, Some(DecoderId::FfmpegSoftware));
        assert_eq!(sel.fallback, None);
        assert_eq!(sel.reason, Some(DegradeReason::ForcedCpu));
    }

    #[test]
    fn forced_cpu_without_software_is_unavailable() {
        let sel = select_decoder(&[hw()], DecodePolicy::CpuOnly);
        assert!(sel.is_empty());
        assert_eq!(sel.reason, Some(DegradeReason::NoDecoder));
    }

    #[test]
    fn force_hardware_does_not_silently_fall_back() {
        let sel = select_decoder(&[sw()], DecodePolicy::ForceHardware);
        assert!(sel.is_empty());
        assert_eq!(sel.reason, Some(DegradeReason::NoHardwareDecoder));
        let sel = select_decoder(&[hw()], DecodePolicy::ForceHardware);
        assert_eq!(sel.primary, Some(DecoderId::FfmpegD3d11Va));
        assert_eq!(sel.fallback, None);
    }

    #[test]
    fn unavailable_or_non_avc_candidates_are_ignored() {
        let mut broken = hw();
        broken.available = false;
        let mut no_avc = sw();
        no_avc.caps.avc420 = false;
        let sel = select_decoder(&[broken, no_avc], DecodePolicy::Auto);
        assert!(sel.is_empty());
        assert_eq!(sel.reason, Some(DegradeReason::NoDecoder));
    }

    #[test]
    fn no_components_keeps_avc_disabled() {
        for policy in [
            DecodePolicy::Auto,
            DecodePolicy::GpuPreferred,
            DecodePolicy::CpuOnly,
            DecodePolicy::ForceHardware,
        ] {
            let sel = select_decoder(&[], policy);
            assert!(sel.is_empty(), "policy={policy:?}");
            assert!(sel.reason.is_some());
        }
    }
}
