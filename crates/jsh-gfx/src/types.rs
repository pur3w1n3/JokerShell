//! 管线公共类型：编码帧、解码能力、像素数据、错误与降级原因。

use std::fmt;
use std::time::{Duration, Instant};

/// 支持的视频编码。P1 只有 H.264（RDP EGFX AVC / 未来 VNC encoding 50）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
}

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
        }
    }
}

/// 目标区域（RDP surface rect / VNC rect）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// 像素个数（u32 足够：RDP 上限 8192×8192）。
    pub fn area(self) -> u32 {
        u32::from(self.width) * u32::from(self.height)
    }
}

/// 一帧编码数据。生命周期借用自协议层缓冲区，解码器不得保存。
pub struct EncodedFrame<'a> {
    pub codec: Codec,
    pub data: &'a [u8],
    /// 目标区域（RDP surface rect / VNC rect）。
    pub dst: Rect,
    /// 会话内唯一的 surface/rect 标识；H.264 解码器按它维护上下文。
    pub surface: u32,
    /// 采集/接收时间，用于统计。
    pub received_at: Instant,
    /// 是否关键帧（Annex B 中 SPS/IDR）；切换解码器后必须等到关键帧。
    pub keyframe: bool,
}

impl<'a> EncodedFrame<'a> {
    /// 构造一帧；`dst` 未知时用默认 Rect（解码器只关心码流本身）。
    pub fn new(codec: Codec, data: &'a [u8], keyframe: bool) -> Self {
        Self {
            codec,
            data,
            dst: Rect::default(),
            surface: 0,
            received_at: Instant::now(),
            keyframe,
        }
    }
}

/// 解码后端标识（日志/诊断展示）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecoderId {
    /// 没有可用解码器（AVC 必须保持关闭）。
    #[default]
    None,
    FfmpegSoftware,
    FfmpegD3d11Va,
    FfmpegVideoToolbox,
    FfmpegVaApi,
}

impl DecoderId {
    pub fn as_str(self) -> &'static str {
        match self {
            DecoderId::None => "none",
            DecoderId::FfmpegSoftware => "ffmpeg-software",
            DecoderId::FfmpegD3d11Va => "ffmpeg-d3d11va",
            DecoderId::FfmpegVideoToolbox => "ffmpeg-videotoolbox",
            DecoderId::FfmpegVaApi => "ffmpeg-vaapi",
        }
    }

    /// 面向 UI 的粗分类：gpu / cpu / none。
    pub fn path_name(self) -> &'static str {
        match self {
            DecoderId::None => "none",
            DecoderId::FfmpegSoftware => "cpu",
            DecoderId::FfmpegD3d11Va | DecoderId::FfmpegVideoToolbox | DecoderId::FfmpegVaApi => {
                "gpu"
            }
        }
    }
}

/// 解码器能力。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecoderCaps {
    /// 是否使用 GPU/固定功能解码器。
    pub hardware: bool,
    /// 能解 AVC420（单路 H.264）。
    pub avc420: bool,
    /// 能返回 YUV 4:2:0 平面（AVC444 两路重组的前提）。
    pub avc444: bool,
    pub max_width: u16,
    pub max_height: u16,
}

impl DecoderCaps {
    /// 只有硬件解码器才配上的能力集合，便于测试构造。
    pub fn hardware(avc420: bool, avc444: bool) -> Self {
        Self {
            hardware: true,
            avc420,
            avc444,
            max_width: 4096,
            max_height: 2304,
        }
    }

    pub fn software(avc420: bool, avc444: bool) -> Self {
        Self {
            hardware: false,
            avc420,
            avc444,
            max_width: 4096,
            max_height: 2304,
        }
    }
}

/// AVC 能力汇总：决定 EGFX 能宣告哪些能力集。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AvcSupport {
    pub avc420: bool,
    pub avc444: bool,
}

impl AvcSupport {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn any(self) -> bool {
        self.avc420 || self.avc444
    }
}

/// 解码结果。CPU 路径返回紧凑行；GPU 路径在 P1 也下载成 CPU 帧（P3 才做零拷贝）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PixelData {
    Rgba8 {
        data: Vec<u8>,
        /// 行距（字节）。紧凑行 = width * 4。
        stride: usize,
    },
    Yuv420 {
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        y_stride: usize,
        uv_stride: usize,
    },
    /// 硬件解码常见的 NV12 下载格式（Y 平面 + 交错 UV）。
    Nv12 { data: Vec<u8>, stride: usize },
}

impl PixelData {
    /// 像素数据的大致字节数（诊断/背压用）。
    pub fn len(&self) -> usize {
        match self {
            PixelData::Rgba8 { data, .. } | PixelData::Nv12 { data, .. } => data.len(),
            PixelData::Yuv420 { y, u, v, .. } => y.len() + u.len() + v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 一帧解码结果。
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub pixels: PixelData,
    pub width: u16,
    pub height: u16,
    pub dst: Rect,
    pub decoder: DecoderId,
    pub decode_time: Duration,
}

impl DecodedFrame {
    /// 统一转成紧凑 RGBA（BT.709 full range，MS-RDPEGFX AVC 的颜色约定）。
    ///
    /// 已是 RGBA 且行距紧凑时直接返回原缓冲；有行距时按行裁剪。
    pub fn to_rgba_bt709_full(self) -> Option<(Vec<u8>, u16, u16)> {
        let (width, height) = (self.width, self.height);
        let data = match self.pixels {
            PixelData::Rgba8 { data, stride } => {
                let row = usize::from(width) * 4;
                if stride == row {
                    data
                } else {
                    let mut out = Vec::with_capacity(row * usize::from(height));
                    for r in 0..usize::from(height) {
                        let start = r * stride;
                        out.extend_from_slice(data.get(start..start + row)?);
                    }
                    out
                }
            }
            PixelData::Yuv420 {
                y,
                u,
                v,
                y_stride,
                uv_stride,
            } => crate::yuv::yuv420_to_rgba_bt709_full(
                width, height, &y, y_stride, &u, &v, uv_stride,
            )?,
            PixelData::Nv12 { data, stride } => {
                crate::yuv::nv12_to_rgba_bt709_full(width, height, &data, stride)?
            }
        };
        Some((data, width, height))
    }
}

/// 解码错误。分类决定「丢帧」还是「降级」。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// 解码器不可用（组件缺失/初始化失败）。
    Unavailable,
    /// profile/分辨率超出解码器能力。
    UnsupportedProfile,
    /// GPU 设备丢失（驱动更新/休眠恢复）。
    DeviceLost,
    /// 驱动/解码库内部错误。
    DriverError(String),
    /// 码流损坏或参数非法：换解码器也没用，只丢帧。
    InvalidData(String),
    /// 解码超时（GPU 挂起）。
    Timeout,
    OutOfMemory,
}

impl DecodeError {
    /// 是否值得切到兜底解码器。
    ///
    /// `InvalidData` 只丢帧；`Timeout` 由管线按「连续 N 次」判定，单次不算。
    pub fn is_fallback_worthy(&self) -> bool {
        match self {
            DecodeError::Unavailable
            | DecodeError::UnsupportedProfile
            | DecodeError::DeviceLost
            | DecodeError::DriverError(_)
            | DecodeError::OutOfMemory => true,
            DecodeError::InvalidData(_) | DecodeError::Timeout => false,
        }
    }

    /// 错误对应的降级原因。
    pub fn degrade_reason(&self) -> DegradeReason {
        match self {
            DecodeError::Unavailable => DegradeReason::DecoderUnavailable,
            DecodeError::UnsupportedProfile => DegradeReason::UnsupportedProfile,
            DecodeError::DeviceLost => DegradeReason::DeviceLost,
            DecodeError::DriverError(_) => DegradeReason::DecodeError,
            DecodeError::InvalidData(_) => DegradeReason::InvalidData,
            DecodeError::Timeout => DegradeReason::RepeatedTimeout,
            DecodeError::OutOfMemory => DegradeReason::OutOfMemory,
        }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Unavailable => write!(f, "解码器不可用"),
            DecodeError::UnsupportedProfile => write!(f, "不支持的 H.264 profile/分辨率"),
            DecodeError::DeviceLost => write!(f, "GPU 设备丢失"),
            DecodeError::DriverError(e) => write!(f, "驱动/解码库错误: {e}"),
            DecodeError::InvalidData(e) => write!(f, "码流无效: {e}"),
            DecodeError::Timeout => write!(f, "解码超时"),
            DecodeError::OutOfMemory => write!(f, "解码内存不足"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// 降级原因枚举：供日志与 UI 展示「为什么不用 GPU」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DegradeReason {
    /// 用户在设置里选择「仅 CPU」。
    ForcedCpu,
    /// 没有任何解码组件（AVC 保持关闭）。
    NoDecoder,
    /// 有解码组件但没有硬件后端。
    NoHardwareDecoder,
    /// 硬件失败且没有 CPU 兜底。
    NoSoftwareFallback,
    /// `plugins/ffmpeg/<platform>/` 组件缺失。
    PluginMissing,
    /// 组件哈希不符或文件损坏。
    PluginInvalid,
    /// 组件 ABI 版本不符。
    PluginAbiMismatch,
    /// 能力探测失败（驱动/设备不可用）。
    ProbeFailed,
    /// 解码器初始化失败。
    DecoderUnavailable,
    /// 运行中解码错误后回落。
    DecodeError,
    DeviceLost,
    UnsupportedProfile,
    /// 连续超时达到阈值。
    RepeatedTimeout,
    OutOfMemory,
    /// 码流损坏：只丢帧，不切换。
    InvalidData,
}

impl DegradeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DegradeReason::ForcedCpu => "forced-cpu",
            DegradeReason::NoDecoder => "no-decoder",
            DegradeReason::NoHardwareDecoder => "no-hardware-decoder",
            DegradeReason::NoSoftwareFallback => "no-software-fallback",
            DegradeReason::PluginMissing => "plugin-missing",
            DegradeReason::PluginInvalid => "plugin-invalid",
            DegradeReason::PluginAbiMismatch => "plugin-abi-mismatch",
            DegradeReason::ProbeFailed => "probe-failed",
            DegradeReason::DecoderUnavailable => "decoder-unavailable",
            DegradeReason::DecodeError => "decode-error",
            DegradeReason::DeviceLost => "device-lost",
            DegradeReason::UnsupportedProfile => "unsupported-profile",
            DegradeReason::RepeatedTimeout => "repeated-timeout",
            DegradeReason::OutOfMemory => "out-of-memory",
            DegradeReason::InvalidData => "invalid-data",
        }
    }

    /// 中文短说明（UI 提示用）。
    pub fn label(self) -> &'static str {
        match self {
            DegradeReason::ForcedCpu => "已按设置强制使用 CPU 解码",
            DegradeReason::NoDecoder => "未找到 H.264 解码组件",
            DegradeReason::NoHardwareDecoder => "没有可用的 GPU 解码器",
            DegradeReason::NoSoftwareFallback => "GPU 解码失败且无 CPU 兜底",
            DegradeReason::PluginMissing => "FFmpeg 组件缺失",
            DegradeReason::PluginInvalid => "FFmpeg 组件损坏或哈希不符",
            DegradeReason::PluginAbiMismatch => "FFmpeg 组件 ABI 版本不符",
            DegradeReason::ProbeFailed => "解码能力探测失败",
            DegradeReason::DecoderUnavailable => "解码器初始化失败",
            DegradeReason::DecodeError => "解码出错，已回落",
            DegradeReason::DeviceLost => "GPU 设备丢失，已回落",
            DegradeReason::UnsupportedProfile => "码流 profile 不受支持，已回落",
            DegradeReason::RepeatedTimeout => "连续解码超时，已回落",
            DegradeReason::OutOfMemory => "解码内存不足，已回落",
            DegradeReason::InvalidData => "码流损坏，已丢弃该帧",
        }
    }
}

impl fmt::Display for DegradeReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}（{}）", self.as_str(), self.label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_path_names() {
        assert_eq!(DecoderId::None.path_name(), "none");
        assert_eq!(DecoderId::FfmpegSoftware.path_name(), "cpu");
        assert_eq!(DecoderId::FfmpegD3d11Va.path_name(), "gpu");
        assert_eq!(DecoderId::FfmpegVideoToolbox.path_name(), "gpu");
        assert_eq!(DecoderId::FfmpegVaApi.path_name(), "gpu");
    }

    #[test]
    fn fallback_worthy_classification() {
        assert!(DecodeError::DeviceLost.is_fallback_worthy());
        assert!(DecodeError::UnsupportedProfile.is_fallback_worthy());
        assert!(DecodeError::DriverError("x".into()).is_fallback_worthy());
        assert!(!DecodeError::InvalidData("bad".into()).is_fallback_worthy());
        assert!(!DecodeError::Timeout.is_fallback_worthy());
    }

    #[test]
    fn rgba_stride_is_repacked() {
        // 2×2、行距 12：每行只取前 8 字节。
        let frame = DecodedFrame {
            pixels: PixelData::Rgba8 {
                data: vec![
                    1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 99, 99, 9, 10, 11, 12, 13, 14, 15, 16, 99, 99,
                    99, 99,
                ],
                stride: 12,
            },
            width: 2,
            height: 2,
            dst: Rect::default(),
            decoder: DecoderId::FfmpegSoftware,
            decode_time: Duration::ZERO,
        };
        let (data, w, h) = frame.to_rgba_bt709_full().expect("repack");
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            data,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
    }
}
