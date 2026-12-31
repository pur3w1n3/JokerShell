//! 可选 FFmpeg 图形组件的运行时加载。
//!
//! 组件布局（绿色版/安装包一致）：
//!
//! ```text
//! plugins/ffmpeg/
//!   manifest.json                 # ABI 版本 + 每平台 sha256
//!   windows-x86_64/jsh_gfx_ffmpeg.dll
//!   macos-aarch64/libjsh_gfx_ffmpeg.dylib
//!   linux-x86_64/libjsh_gfx_ffmpeg.so
//! ```
//!
//! 加载顺序：`JSH_GFX_FFMPEG_DIR`（开发覆盖）→ 可执行文件旁的 `plugins/ffmpeg`。
//! 任何失败（缺失/哈希不符/ABI 不符/符号缺失）都只记录日志并退回 CPU，
//! **绝不让主程序启动失败**。

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use libloading::{Library, Symbol};
use sha2::{Digest, Sha256};

use crate::decoders::VideoDecoder;
use crate::ffmpeg_abi::{
    FfmpegAbiVersionFn, FfmpegConfig, FfmpegCreateFn, FfmpegDecodeFn, FfmpegDestroyFn, FfmpegFrame,
    FfmpegProbeFn, FfmpegProbeResult, FFMPEG_ABI_VERSION, FRAME_FORMAT_YUV420, PROBE_FLAG_H264,
    PROBE_FLAG_HARDWARE, PROBE_FLAG_YUV420, STATUS_OK, STATUS_UNAVAILABLE, STATUS_UNSUPPORTED,
};
use crate::probe::DecoderCandidate;
use crate::types::{
    DecodeError, DecodedFrame, DecoderCaps, DecoderId, DegradeReason, EncodedFrame, PixelData,
};

/// 组件 DLL/动态库文件名（按平台）。
pub fn library_file_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "jsh_gfx_ffmpeg.dll"
    } else if cfg!(target_os = "macos") {
        "libjsh_gfx_ffmpeg.dylib"
    } else {
        "libjsh_gfx_ffmpeg.so"
    }
}

/// 平台子目录名，例如 `windows-x86_64`。
pub fn platform_dir() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// 组件根目录（`plugins/ffmpeg`）。
pub fn plugin_root() -> PathBuf {
    if let Ok(dir) = std::env::var("JSH_GFX_FFMPEG_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let base = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    base.join("plugins").join("ffmpeg")
}

/// 当前平台的动态库路径。
pub fn default_library_path() -> PathBuf {
    plugin_root().join(platform_dir()).join(library_file_name())
}

/// 硬件解码后端 id（按平台命名，实际由组件 probe 决定是否可用）。
pub fn hardware_decoder_id() -> DecoderId {
    if cfg!(target_os = "windows") {
        DecoderId::FfmpegD3d11Va
    } else if cfg!(target_os = "macos") {
        DecoderId::FfmpegVideoToolbox
    } else {
        DecoderId::FfmpegVaApi
    }
}

/// 组件加载错误（映射为 UI/日志可读的降级原因）。
#[derive(Debug)]
pub enum PluginError {
    /// `JSH_GFX_FFMPEG_DISABLE=1`。
    Disabled,
    Missing {
        path: PathBuf,
    },
    ManifestMissing {
        path: PathBuf,
    },
    /// 没有清单哈希且未显式允许未校验组件。
    Unverified {
        path: PathBuf,
    },
    HashMismatch {
        expected: String,
        actual: String,
    },
    Load(String),
    Symbol(String),
    AbiMismatch {
        expected: u32,
        actual: u32,
    },
    Probe(i32),
}

impl PluginError {
    pub fn degrade_reason(&self) -> DegradeReason {
        match self {
            PluginError::Missing { .. } | PluginError::ManifestMissing { .. } => {
                DegradeReason::PluginMissing
            }
            PluginError::Unverified { .. } | PluginError::HashMismatch { .. } => {
                DegradeReason::PluginInvalid
            }
            PluginError::AbiMismatch { .. } => DegradeReason::PluginAbiMismatch,
            PluginError::Disabled => DegradeReason::NoDecoder,
            PluginError::Load(_) | PluginError::Symbol(_) | PluginError::Probe(_) => {
                DegradeReason::ProbeFailed
            }
        }
    }
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PluginError::Disabled => write!(f, "图形组件已被 JSH_GFX_FFMPEG_DISABLE 禁用"),
            PluginError::Missing { path } => write!(f, "图形组件不存在: {}", path.display()),
            PluginError::ManifestMissing { path } => {
                write!(f, "图形组件清单不存在: {}", path.display())
            }
            PluginError::Unverified { path } => {
                write!(f, "拒绝加载未校验的图形组件: {}", path.display())
            }
            PluginError::HashMismatch { expected, actual } => {
                write!(f, "图形组件哈希不符: 期望 {expected}，实际 {actual}")
            }
            PluginError::Load(e) => write!(f, "图形组件加载失败: {e}"),
            PluginError::Symbol(e) => write!(f, "图形组件缺少导出符号: {e}"),
            PluginError::AbiMismatch { expected, actual } => {
                write!(f, "图形组件 ABI 不符: 期望 {expected}，实际 {actual}")
            }
            PluginError::Probe(code) => write!(f, "图形组件能力探测失败（{code}）"),
        }
    }
}

impl std::error::Error for PluginError {}

/// `manifest.json`：ABI 版本 + 各平台组件哈希。
#[derive(Debug, Default)]
pub struct PluginManifest {
    pub abi_version: u32,
    pub components: std::collections::BTreeMap<String, ComponentManifest>,
}

#[derive(Debug, Clone, Default)]
pub struct ComponentManifest {
    pub sha256: String,
    pub backend: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawManifest {
    abi_version: u32,
    #[serde(default)]
    components: std::collections::BTreeMap<String, RawComponent>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawComponent {
    sha256: String,
    #[serde(default)]
    backend: Option<String>,
}

fn parse_manifest(text: &str) -> Result<PluginManifest, PluginError> {
    let raw: RawManifest =
        serde_json::from_str(text).map_err(|e| PluginError::Load(e.to_string()))?;
    Ok(PluginManifest {
        abi_version: raw.abi_version,
        components: raw
            .components
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    ComponentManifest {
                        sha256: v.sha256,
                        backend: v.backend,
                    },
                )
            })
            .collect(),
    })
}

/// 读取组件清单；不存在时返回 `None`。
fn load_manifest(root: &Path) -> Result<Option<PluginManifest>, PluginError> {
    let path = root.join("manifest.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PluginError::Load(format!("{}: {e}", path.display()))),
    };
    parse_manifest(&text).map(Some)
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

/// 已加载组件的元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegPluginInfo {
    pub abi_version: u32,
    pub h264: bool,
    pub hardware: bool,
    pub yuv420: bool,
    pub max_width: u16,
    pub max_height: u16,
    pub backend: String,
}

/// 已加载的 FFmpeg 图形组件（函数表 + 库句柄）。
pub struct FfmpegPlugin {
    create: FfmpegCreateFn,
    decode: FfmpegDecodeFn,
    decode_yuv420: FfmpegDecodeFn,
    destroy: FfmpegDestroyFn,
    info: FfmpegPluginInfo,
    // 函数指针只是地址，不依赖 Library 生命周期；Library 最后声明，
    // 保证其它字段先于库卸载而 drop。
    _lib: Library,
}

impl std::fmt::Debug for FfmpegPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegPlugin")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl FfmpegPlugin {
    /// 从默认位置加载并校验。
    pub fn load_from_default_path() -> Result<Self, PluginError> {
        if std::env::var("JSH_GFX_FFMPEG_DISABLE")
            .map(|v| v == "1")
            .unwrap_or(false)
        {
            return Err(PluginError::Disabled);
        }
        let root = plugin_root();
        let path = root.join(platform_dir()).join(library_file_name());
        let expected = match load_manifest(&root) {
            Ok(Some(manifest)) => manifest
                .components
                .get(&platform_dir())
                .map(|c| c.sha256.clone()),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("读取图形组件清单失败: {e}");
                None
            }
        };
        Self::load(&path, expected.as_deref())
    }

    /// 加载指定动态库；`expected_sha256` 为 `None` 时必须显式允许未校验（开发模式）。
    pub fn load(path: &Path, expected_sha256: Option<&str>) -> Result<Self, PluginError> {
        let bytes = std::fs::read(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PluginError::Missing {
                    path: path.to_path_buf(),
                }
            } else {
                PluginError::Load(format!("{}: {e}", path.display()))
            }
        })?;
        match expected_sha256 {
            Some(expected) => {
                let actual = sha256_hex(&bytes);
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(PluginError::HashMismatch {
                        expected: expected.to_string(),
                        actual,
                    });
                }
            }
            None => {
                let allow = std::env::var("JSH_GFX_FFMPEG_ALLOW_UNVERIFIED")
                    .map(|v| v == "1")
                    .unwrap_or(false);
                if !allow {
                    return Err(PluginError::Unverified {
                        path: path.to_path_buf(),
                    });
                }
            }
        }

        // SAFETY: 路径已存在；Library 拥有句柄，加载失败的动态库不会被使用。
        let lib = unsafe { Library::new(path) }
            .map_err(|e| PluginError::Load(format!("{}: {e}", path.display())))?;

        // SAFETY: 符号名与 ABI 由 jsh-gfx-ffmpeg 保证；取出的是函数指针。
        let abi: Symbol<FfmpegAbiVersionFn> = unsafe { lib.get(b"jsh_gfx_ffmpeg_abi_version\0") }
            .map_err(|e| PluginError::Symbol(e.to_string()))?;
        // SAFETY: ABI 版本函数无参数，返回 u32。
        let actual_abi = unsafe { abi() };
        if actual_abi != FFMPEG_ABI_VERSION {
            return Err(PluginError::AbiMismatch {
                expected: FFMPEG_ABI_VERSION,
                actual: actual_abi,
            });
        }

        // SAFETY: 同上，符号签名与 ffmpeg_abi.rs 的定义一致。
        let probe: Symbol<FfmpegProbeFn> = unsafe { lib.get(b"jsh_gfx_ffmpeg_probe\0") }
            .map_err(|e| PluginError::Symbol(e.to_string()))?;
        // SAFETY: 同上。
        let create: Symbol<FfmpegCreateFn> = unsafe { lib.get(b"jsh_gfx_ffmpeg_create\0") }
            .map_err(|e| PluginError::Symbol(e.to_string()))?;
        // SAFETY: 同上。
        let decode: Symbol<FfmpegDecodeFn> = unsafe { lib.get(b"jsh_gfx_ffmpeg_decode\0") }
            .map_err(|e| PluginError::Symbol(e.to_string()))?;
        // SAFETY: 同上。
        let decode_yuv420: Symbol<FfmpegDecodeFn> =
            unsafe { lib.get(b"jsh_gfx_ffmpeg_decode_yuv420\0") }
                .map_err(|e| PluginError::Symbol(e.to_string()))?;
        // SAFETY: 同上。
        let destroy: Symbol<FfmpegDestroyFn> = unsafe { lib.get(b"jsh_gfx_ffmpeg_destroy\0") }
            .map_err(|e| PluginError::Symbol(e.to_string()))?;

        let mut result = FfmpegProbeResult::default();
        // SAFETY: result 是有效的可写指针，插件按 ABI 填充。
        let status = unsafe { probe(&mut result) };
        if status != STATUS_OK {
            return Err(PluginError::Probe(status));
        }
        if result.abi_version != FFMPEG_ABI_VERSION {
            return Err(PluginError::AbiMismatch {
                expected: FFMPEG_ABI_VERSION,
                actual: result.abi_version,
            });
        }
        let info = FfmpegPluginInfo {
            abi_version: result.abi_version,
            h264: result.has(PROBE_FLAG_H264),
            hardware: result.has(PROBE_FLAG_HARDWARE),
            yuv420: result.has(PROBE_FLAG_YUV420),
            max_width: u16::try_from(result.max_width).unwrap_or(u16::MAX),
            max_height: u16::try_from(result.max_height).unwrap_or(u16::MAX),
            backend: result.backend_name(),
        };
        tracing::info!(
            "FFmpeg 图形组件已加载: backend={} h264={} hw={} yuv420={} max={}x{}",
            info.backend,
            info.h264,
            info.hardware,
            info.yuv420,
            info.max_width,
            info.max_height
        );
        Ok(Self {
            create: *create,
            decode: *decode,
            decode_yuv420: *decode_yuv420,
            destroy: *destroy,
            info,
            _lib: lib,
        })
    }

    pub fn info(&self) -> &FfmpegPluginInfo {
        &self.info
    }

    /// 该组件能提供的解码器候选（软件始终有；硬件看 probe）。
    pub fn candidates(&self) -> Vec<DecoderCandidate> {
        let mut out = Vec::new();
        if !self.info.h264 {
            return out;
        }
        out.push(DecoderCandidate::new(
            DecoderId::FfmpegSoftware,
            self.caps(false),
            true,
        ));
        if self.info.hardware {
            out.push(DecoderCandidate::new(
                hardware_decoder_id(),
                self.caps(true),
                true,
            ));
        }
        out
    }

    pub fn caps(&self, hardware: bool) -> DecoderCaps {
        DecoderCaps {
            hardware,
            avc420: self.info.h264,
            avc444: self.info.yuv420,
            max_width: self.info.max_width,
            max_height: self.info.max_height,
        }
    }

    /// 创建一个解码上下文；失败时返回 `None`（管线继续走其它候选）。
    pub fn create_decoder(self: &Arc<Self>, id: DecoderId) -> Option<Box<dyn VideoDecoder>> {
        let hardware = id == hardware_decoder_id();
        let config = FfmpegConfig {
            abi_version: FFMPEG_ABI_VERSION,
            hardware: u32::from(hardware),
            threads: 0,
        };
        // SAFETY: config 是有效的只读指针；返回的上下文由我们独占。
        let ctx = unsafe { (self.create)(&config) };
        if ctx.is_null() {
            tracing::warn!("创建 FFmpeg 解码上下文失败: id={}", id.as_str());
            return None;
        }
        Some(Box::new(FfmpegPluginDecoder {
            plugin: Arc::clone(self),
            ctx,
            id,
            caps: self.caps(hardware),
        }))
    }
}

/// 通过动态组件实现的 `VideoDecoder`。
struct FfmpegPluginDecoder {
    plugin: Arc<FfmpegPlugin>,
    ctx: *mut c_void,
    id: DecoderId,
    caps: DecoderCaps,
}

// SAFETY: 上下文由本结构独占持有，VideoDecoder 只在单线程中使用；
// 移动到另一个线程不会产生并发访问。
unsafe impl Send for FfmpegPluginDecoder {}

impl Drop for FfmpegPluginDecoder {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            // SAFETY: ctx 由 create 返回且尚未销毁。
            unsafe { (self.plugin.destroy)(self.ctx) };
            self.ctx = std::ptr::null_mut();
        }
    }
}

fn map_status(status: i32) -> DecodeError {
    match status {
        STATUS_UNAVAILABLE => DecodeError::Unavailable,
        STATUS_UNSUPPORTED => DecodeError::UnsupportedProfile,
        STATUS_OK => DecodeError::DriverError("插件返回成功但没有输出帧".into()),
        other => DecodeError::DriverError(format!("FFmpeg 解码失败（{other}）")),
    }
}

/// 单帧最大像素数硬上限（16M 像素，约 4096×4096）。
const MAX_DECODE_PIXELS: u64 = 16 * 1024 * 1024;
/// RGBA 输出缓冲硬上限（16M 像素 × 4 字节）。
const MAX_RGBA_BYTES: usize = 64 * 1024 * 1024;
/// 单个 YUV 平面输出缓冲硬上限。
const MAX_YUV_PLANE_BYTES: usize = 32 * 1024 * 1024;

/// 校验外部组件返回的帧尺寸：不得超出声明 caps 与硬像素上限。
fn validate_decoded_dims(
    width: u32,
    height: u32,
    caps: &DecoderCaps,
) -> Result<(u16, u16), DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::UnsupportedProfile);
    }
    let w = u16::try_from(width).map_err(|_| DecodeError::UnsupportedProfile)?;
    let h = u16::try_from(height).map_err(|_| DecodeError::UnsupportedProfile)?;
    if w > caps.max_width || h > caps.max_height {
        return Err(DecodeError::UnsupportedProfile);
    }
    let pixels = u64::from(w)
        .checked_mul(u64::from(h))
        .ok_or(DecodeError::UnsupportedProfile)?;
    if pixels > MAX_DECODE_PIXELS {
        return Err(DecodeError::UnsupportedProfile);
    }
    Ok((w, h))
}

/// 拷贝插件输出缓冲；指针为空或长度为 0 时返回空 Vec。
///
/// # Safety
/// `ptr/len` 必须来自刚返回的 `FfmpegFrame`，且在下一次调用前有效。
unsafe fn copy_out(ptr: *const u8, len: usize) -> Vec<u8> {
    if ptr.is_null() || len == 0 {
        return Vec::new();
    }
    // SAFETY: 由调用方保证区间有效且未被并发修改。
    unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
}

impl FfmpegPluginDecoder {
    fn decode_impl(
        &mut self,
        frame: &EncodedFrame<'_>,
        want_yuv: bool,
    ) -> Result<DecodedFrame, DecodeError> {
        if want_yuv && !self.caps.avc444 {
            return Err(DecodeError::UnsupportedProfile);
        }
        let started = Instant::now();
        let mut out = FfmpegFrame::default();
        let f = if want_yuv {
            self.plugin.decode_yuv420
        } else {
            self.plugin.decode
        };
        // SAFETY: ctx 有效；frame.data 是调用方持有的切片；out 是可写输出结构。
        let status = unsafe {
            f(
                self.ctx,
                frame.data.as_ptr(),
                frame.data.len(),
                &mut out as *mut FfmpegFrame,
            )
        };
        if status != STATUS_OK {
            return Err(map_status(status));
        }
        let (width, height) = validate_decoded_dims(out.width, out.height, &self.caps)?;
        if out.y_len > MAX_YUV_PLANE_BYTES
            || out.u_len > MAX_YUV_PLANE_BYTES
            || out.v_len > MAX_YUV_PLANE_BYTES
        {
            return Err(DecodeError::UnsupportedProfile);
        }
        let pixels = if want_yuv {
            if out.format != FRAME_FORMAT_YUV420 {
                return Err(DecodeError::UnsupportedProfile);
            }
            // SAFETY: 插件在本次调用返回后、下一次调用前保证指针有效。
            let (y, u, v) = unsafe {
                (
                    copy_out(out.y, out.y_len),
                    copy_out(out.u, out.u_len),
                    copy_out(out.v, out.v_len),
                )
            };
            PixelData::Yuv420 {
                y,
                u,
                v,
                y_stride: out.y_stride,
                uv_stride: out.u_stride,
            }
        } else if out.format == FRAME_FORMAT_YUV420 {
            // 插件选择了 YUV 输出：统一在这里用 BT.709 full 转 RGBA。
            // SAFETY: 同上。
            let (y, u, v) = unsafe {
                (
                    copy_out(out.y, out.y_len),
                    copy_out(out.u, out.u_len),
                    copy_out(out.v, out.v_len),
                )
            };
            let rgba = crate::yuv::yuv420_to_rgba_bt709_full(
                width,
                height,
                &y,
                out.y_stride,
                &u,
                &v,
                out.u_stride,
            )
            .ok_or_else(|| DecodeError::InvalidData("插件返回的 YUV 平面不完整".into()))?;
            PixelData::Rgba8 {
                data: rgba,
                stride: usize::from(width) * 4,
            }
        } else if out.format == crate::ffmpeg_abi::FRAME_FORMAT_RGBA8 {
            if out.data_len > MAX_RGBA_BYTES || out.stride > MAX_RGBA_BYTES {
                return Err(DecodeError::UnsupportedProfile);
            }
            // SAFETY: 同上。
            let data = unsafe { copy_out(out.data, out.data_len) };
            if data.is_empty() {
                return Err(DecodeError::InvalidData("插件返回空帧".into()));
            }
            PixelData::Rgba8 {
                data,
                stride: out.stride,
            }
        } else {
            return Err(DecodeError::UnsupportedProfile);
        };
        Ok(DecodedFrame {
            pixels,
            width,
            height,
            dst: frame.dst,
            decoder: self.id,
            decode_time: started.elapsed(),
        })
    }
}

impl VideoDecoder for FfmpegPluginDecoder {
    fn id(&self) -> DecoderId {
        self.id
    }

    fn caps(&self) -> DecoderCaps {
        self.caps
    }

    fn decode(&mut self, frame: &EncodedFrame<'_>) -> Result<DecodedFrame, DecodeError> {
        self.decode_impl(frame, false)
    }

    fn decode_yuv420(&mut self, frame: &EncodedFrame<'_>) -> Result<DecodedFrame, DecodeError> {
        self.decode_impl(frame, true)
    }

    fn supports_yuv420(&self) -> bool {
        self.caps.avc444
    }

    fn reset(&mut self) {
        // FFmpeg 解码器在下一个 SPS/IDR 到来时会自行重建；这里不重建上下文，
        // 避免在会话线程里做昂贵的设备初始化。管线仍会丢弃到关键帧。
    }

    fn backend_name(&self) -> &str {
        &self.plugin.info.backend
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_layout_names() {
        let dir = platform_dir();
        assert!(dir.starts_with(std::env::consts::OS));
        assert!(dir.ends_with(std::env::consts::ARCH));
        let name = library_file_name();
        assert!(name.contains("jsh_gfx_ffmpeg"));
        assert!(default_library_path().ends_with(name));
    }

    #[test]
    fn decoded_dims_are_checked_against_caps_and_hard_limit() {
        let caps = DecoderCaps::software(true, true);
        assert!(validate_decoded_dims(1280, 720, &caps).is_ok());
        assert_eq!(
            validate_decoded_dims(0, 720, &caps),
            Err(DecodeError::UnsupportedProfile)
        );
        assert_eq!(
            validate_decoded_dims(1280, 0, &caps),
            Err(DecodeError::UnsupportedProfile)
        );
        assert_eq!(
            validate_decoded_dims(u32::from(caps.max_width) + 1, 720, &caps),
            Err(DecodeError::UnsupportedProfile)
        );
        assert_eq!(
            validate_decoded_dims(1280, u32::from(caps.max_height) + 1, &caps),
            Err(DecodeError::UnsupportedProfile)
        );
        assert_eq!(
            validate_decoded_dims(65536, 1, &caps),
            Err(DecodeError::UnsupportedProfile)
        );
        // 即使 caps 被伪造得很大，硬像素上限仍然生效。
        let huge = DecoderCaps {
            max_width: u16::MAX,
            max_height: u16::MAX,
            ..caps
        };
        assert_eq!(
            validate_decoded_dims(8192, 4096, &huge),
            Err(DecodeError::UnsupportedProfile)
        );
    }

    #[test]
    fn manifest_parsing() {
        let text = r#"{
            "abiVersion": 1,
            "components": {
                "windows-x86_64": { "sha256": "abc", "backend": "ffmpeg-d3d11va" }
            }
        }"#;
        let manifest = parse_manifest(text).expect("parse");
        assert_eq!(manifest.abi_version, 1);
        let comp = manifest
            .components
            .get("windows-x86_64")
            .expect("component");
        assert_eq!(comp.sha256, "abc");
        assert_eq!(comp.backend.as_deref(), Some("ffmpeg-d3d11va"));
        assert!(parse_manifest("not json").is_err());
    }

    #[test]
    fn error_reasons_are_stable() {
        assert_eq!(
            PluginError::Missing {
                path: PathBuf::from("x")
            }
            .degrade_reason(),
            DegradeReason::PluginMissing
        );
        assert_eq!(
            PluginError::AbiMismatch {
                expected: 1,
                actual: 2
            }
            .degrade_reason(),
            DegradeReason::PluginAbiMismatch
        );
        assert_eq!(
            PluginError::HashMismatch {
                expected: "a".into(),
                actual: "b".into()
            }
            .degrade_reason(),
            DegradeReason::PluginInvalid
        );
    }

    #[test]
    fn sha256_hex_is_lowercase_and_stable() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    /// 手工集成检查：先 `cargo build -p jsh-gfx-ffmpeg`，把产物放到
    /// `target/debug/plugins/ffmpeg/<platform>/`，再设置 `JSH_GFX_FFMPEG_DIR` 运行：
    /// `cargo test -p jsh-gfx stub_component_load_reaches_probe -- --ignored --nocapture`
    ///
    /// stub 组件的 probe 返回 `STATUS_UNAVAILABLE`：只要能走到 `Probe`，就说明
    /// 动态库加载、ABI 版本与全部导出符号都正确。
    #[test]
    #[ignore = "需要先构建 jsh-gfx-ffmpeg 组件并设置 JSH_GFX_FFMPEG_DIR"]
    fn stub_component_load_reaches_probe() {
        let root = std::env::var("JSH_GFX_FFMPEG_DIR").expect("设置 JSH_GFX_FFMPEG_DIR");
        let path = Path::new(&root)
            .join(platform_dir())
            .join(library_file_name());
        let bytes = std::fs::read(&path).expect("读取组件");
        let hash = sha256_hex(&bytes);
        match FfmpegPlugin::load(&path, Some(&hash)) {
            Err(PluginError::Probe(status)) => {
                assert_eq!(status, crate::ffmpeg_abi::STATUS_UNAVAILABLE)
            }
            other => panic!("期望 probe 返回不可用，实际 {other:?}"),
        }
    }
}
