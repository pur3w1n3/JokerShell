//! feature `ffmpeg` 关闭时的 stub：保持 cdylib 可编译、ABI 稳定。
//!
//! 主程序看到 `probe` 返回 `STATUS_UNAVAILABLE` 后不会使用这个组件，
//! 会自动退回 CPU/无 AVC 路径。

use std::ffi::c_void;

use jsh_gfx::ffmpeg_abi::{FfmpegConfig, FfmpegFrame, FfmpegProbeResult, STATUS_UNAVAILABLE};

pub fn probe(out: &mut FfmpegProbeResult) -> i32 {
    out.set_backend("stub");
    STATUS_UNAVAILABLE
}

pub fn create(_config: &FfmpegConfig) -> *mut c_void {
    std::ptr::null_mut()
}

pub fn decode(_ctx: *mut c_void, _data: &[u8], _out: &mut FfmpegFrame, _want_yuv: bool) -> i32 {
    STATUS_UNAVAILABLE
}

pub fn destroy(_ctx: *mut c_void) {}
