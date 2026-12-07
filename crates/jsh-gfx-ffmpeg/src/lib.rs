//! 可选 FFmpeg 图形组件（cdylib）。
//!
//! 导出 [`jsh_gfx::ffmpeg_abi`] 定义的稳定 C ABI：
//! `jsh_gfx_ffmpeg_abi_version` / `probe` / `create` / `decode` /
//! `decode_yuv420` / `destroy`。
//!
//! - **feature `ffmpeg` 关闭**（本机无 FFmpeg 开发库时的默认）：导出 stub，
//!   `probe` 返回 `STATUS_UNAVAILABLE`，主程序自动走 CPU/无 AVC 路径；
//! - **feature `ffmpeg` 开启**：链接 libavcodec/libavutil，按平台尝试
//!   D3D11VA / VideoToolbox / VA-API，失败自动退回软件解码。
//!
//! 组件始终输出 YUV 4:2:0 平面：RGBA 由主程序按 MS-RDPEGFX 的 BT.709
//! full range 转换，避免在 shim 里重复实现颜色矩阵。许可与构建见
//! `plugins/ffmpeg/README.md`。

use std::ffi::c_void;

use jsh_gfx::ffmpeg_abi::{
    FfmpegConfig, FfmpegFrame, FfmpegProbeResult, FFMPEG_ABI_VERSION, STATUS_INVALID_ARGUMENT,
};

#[cfg(feature = "ffmpeg")]
mod backend;
#[cfg(feature = "ffmpeg")]
use backend as imp;

#[cfg(not(feature = "ffmpeg"))]
mod stub;
#[cfg(not(feature = "ffmpeg"))]
use stub as imp;

/// ABI 版本（加载器先查这个，再查 probe）。
#[no_mangle]
pub extern "C" fn jsh_gfx_ffmpeg_abi_version() -> u32 {
    FFMPEG_ABI_VERSION
}

/// 能力探测：填充 `out`，返回 `STATUS_OK` 或 `STATUS_UNAVAILABLE`。
///
/// # Safety
/// `out` 必须为 null 或指向可写的 [`FfmpegProbeResult`]。
#[no_mangle]
pub unsafe extern "C" fn jsh_gfx_ffmpeg_probe(out: *mut FfmpegProbeResult) -> i32 {
    if out.is_null() {
        return STATUS_INVALID_ARGUMENT;
    }
    // SAFETY: 调用方保证 out 有效且可写；只在本次调用内使用。
    let out = unsafe { &mut *out };
    *out = FfmpegProbeResult {
        abi_version: FFMPEG_ABI_VERSION,
        ..Default::default()
    };
    imp::probe(out)
}

/// 创建解码上下文；失败返回 null。
///
/// # Safety
/// `config` 必须为 null 或指向有效的 [`FfmpegConfig`]。
#[no_mangle]
pub unsafe extern "C" fn jsh_gfx_ffmpeg_create(config: *const FfmpegConfig) -> *mut c_void {
    if config.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: 非空指针由调用方保证有效；只读。
    let config = unsafe { &*config };
    if config.abi_version != FFMPEG_ABI_VERSION {
        return std::ptr::null_mut();
    }
    imp::create(config)
}

/// 解码一帧为 RGBA（当前 shim 统一输出 YUV420，由主程序转换）。
///
/// # Safety
/// `ctx` 必须来自 [`jsh_gfx_ffmpeg_create`]；`data/len` 必须是有效输入；
/// `out` 必须指向可写的 [`FfmpegFrame`]。
#[no_mangle]
pub unsafe extern "C" fn jsh_gfx_ffmpeg_decode(
    ctx: *mut c_void,
    data: *const u8,
    len: usize,
    out: *mut FfmpegFrame,
) -> i32 {
    // SAFETY: 参数契约由 ABI 文档约束。
    unsafe { decode_common(ctx, data, len, out, false) }
}

/// 解码一帧为 YUV 4:2:0 平面（AVC444 两路重组用）。
///
/// # Safety
/// 同 [`jsh_gfx_ffmpeg_decode`]。
#[no_mangle]
pub unsafe extern "C" fn jsh_gfx_ffmpeg_decode_yuv420(
    ctx: *mut c_void,
    data: *const u8,
    len: usize,
    out: *mut FfmpegFrame,
) -> i32 {
    // SAFETY: 参数契约由 ABI 文档约束。
    unsafe { decode_common(ctx, data, len, out, true) }
}

unsafe fn decode_common(
    ctx: *mut c_void,
    data: *const u8,
    len: usize,
    out: *mut FfmpegFrame,
    want_yuv: bool,
) -> i32 {
    if ctx.is_null() || out.is_null() || (data.is_null() && len != 0) {
        return STATUS_INVALID_ARGUMENT;
    }
    // SAFETY: data/len 由调用方保证有效；len == 0 时不构造切片。
    let input: &[u8] = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data, len) }
    };
    // SAFETY: out 非空且由调用方保证可写。
    let out = unsafe { &mut *out };
    imp::decode(ctx, input, out, want_yuv)
}

/// 销毁解码上下文（null 安全，只调用一次）。
///
/// # Safety
/// `ctx` 必须来自 [`jsh_gfx_ffmpeg_create`] 且尚未销毁。
#[no_mangle]
pub unsafe extern "C" fn jsh_gfx_ffmpeg_destroy(ctx: *mut c_void) {
    if !ctx.is_null() {
        // 指针有效性由调用方按 ABI 契约保证；destroy 内部按 Box::from_raw 处理。
        imp::destroy(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsh_gfx::ffmpeg_abi::{PROBE_FLAG_H264, STATUS_UNAVAILABLE};

    #[test]
    fn abi_version_is_exported() {
        assert_eq!(jsh_gfx_ffmpeg_abi_version(), FFMPEG_ABI_VERSION);
    }

    #[test]
    fn stub_probe_reports_unavailable_without_ffmpeg() {
        let mut probe = FfmpegProbeResult::default();
        // SAFETY: probe 是本地可写变量。
        let status = unsafe { jsh_gfx_ffmpeg_probe(&mut probe) };
        assert_eq!(probe.abi_version, FFMPEG_ABI_VERSION);
        if cfg!(feature = "ffmpeg") {
            // 有 FFmpeg 时由后端决定；至少不应 panic。
            let _ = status;
        } else {
            assert_eq!(status, STATUS_UNAVAILABLE);
            assert!(!probe.has(PROBE_FLAG_H264));
        }
    }

    #[test]
    fn null_arguments_are_rejected() {
        // SAFETY: 按契约传入 null 应被拒绝而不是解引用。
        unsafe {
            assert_eq!(
                jsh_gfx_ffmpeg_create(std::ptr::null()),
                std::ptr::null_mut()
            );
            assert_eq!(
                jsh_gfx_ffmpeg_probe(std::ptr::null_mut()),
                STATUS_INVALID_ARGUMENT
            );
            assert_eq!(
                jsh_gfx_ffmpeg_decode(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut()
                ),
                STATUS_INVALID_ARGUMENT
            );
            jsh_gfx_ffmpeg_destroy(std::ptr::null_mut());
        }
    }
}
