//! `jsh-gfx-ffmpeg` 可选组件的稳定 C ABI。
//!
//! 主程序与插件共享同一份定义（插件依赖 `jsh-gfx` 只取 ABI 类型）。
//! 所有指针只在「本次调用到下一次调用/销毁」之间有效；调用方必须立即拷贝。
//! ABI 变更必须提升 [`FFMPEG_ABI_VERSION`]，加载器会拒绝版本不符的组件。

use core::ffi::c_void;

/// ABI 版本：加载器与插件必须一致。
pub const FFMPEG_ABI_VERSION: u32 = 1;

/// 返回码。
pub const STATUS_OK: i32 = 0;
pub const STATUS_INVALID_ARGUMENT: i32 = -1;
pub const STATUS_UNAVAILABLE: i32 = -2;
pub const STATUS_DECODE_ERROR: i32 = -3;
pub const STATUS_UNSUPPORTED: i32 = -4;

/// probe 标志位。
pub const PROBE_FLAG_H264: u32 = 0x0001;
pub const PROBE_FLAG_HARDWARE: u32 = 0x0002;
pub const PROBE_FLAG_YUV420: u32 = 0x0004;

/// 帧输出格式。
pub const FRAME_FORMAT_RGBA8: u32 = 0;
pub const FRAME_FORMAT_YUV420: u32 = 1;

/// 探测结果（`jsh_gfx_ffmpeg_probe` 填充）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FfmpegProbeResult {
    pub abi_version: u32,
    /// `PROBE_FLAG_*` 位掩码。
    pub flags: u32,
    pub max_width: u32,
    pub max_height: u32,
    /// NUL 结尾 ASCII 后端名（如 `ffmpeg-d3d11va`），不足补 0。
    pub backend: [u8; 32],
}

impl FfmpegProbeResult {
    pub fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }

    /// 后端名（去掉 NUL 与尾部填充）。
    pub fn backend_name(&self) -> String {
        let end = self
            .backend
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(self.backend.len());
        String::from_utf8_lossy(&self.backend[..end])
            .trim()
            .to_string()
    }

    /// 把 C 字符串写进定长 backend 字段（截断）。
    pub fn set_backend(&mut self, name: &str) {
        self.backend = [0; 32];
        let bytes = name.as_bytes();
        let n = bytes.len().min(self.backend.len() - 1);
        self.backend[..n].copy_from_slice(&bytes[..n]);
    }
}

/// 创建参数。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfmpegConfig {
    pub abi_version: u32,
    /// 0 = 强制软件；1 = 优先硬件（失败由插件内部回落或返回错误）。
    pub hardware: u32,
    /// 解码线程数（0 = 自动）。
    pub threads: u32,
}

impl Default for FfmpegConfig {
    fn default() -> Self {
        Self {
            abi_version: FFMPEG_ABI_VERSION,
            hardware: 0,
            threads: 0,
        }
    }
}

/// 解码输出。
///
/// - `format == FRAME_FORMAT_RGBA8`：看 `data/data_len/stride`；
/// - `format == FRAME_FORMAT_YUV420`：看 `y/u/v` 三组指针、长度与 stride。
///
/// 所有指针归解码上下文所有，下一次 decode/destroy 后失效。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfmpegFrame {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub data: *mut u8,
    pub data_len: usize,
    pub stride: usize,
    pub y: *mut u8,
    pub y_len: usize,
    pub y_stride: usize,
    pub u: *mut u8,
    pub u_len: usize,
    pub u_stride: usize,
    pub v: *mut u8,
    pub v_len: usize,
    pub v_stride: usize,
}

impl Default for FfmpegFrame {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            format: FRAME_FORMAT_RGBA8,
            data: std::ptr::null_mut(),
            data_len: 0,
            stride: 0,
            y: std::ptr::null_mut(),
            y_len: 0,
            y_stride: 0,
            u: std::ptr::null_mut(),
            u_len: 0,
            u_stride: 0,
            v: std::ptr::null_mut(),
            v_len: 0,
            v_stride: 0,
        }
    }
}

/// 导出函数签名。
pub type FfmpegAbiVersionFn = unsafe extern "C" fn() -> u32;
pub type FfmpegProbeFn = unsafe extern "C" fn(*mut FfmpegProbeResult) -> i32;
pub type FfmpegCreateFn = unsafe extern "C" fn(*const FfmpegConfig) -> *mut c_void;
pub type FfmpegDecodeFn =
    unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut FfmpegFrame) -> i32;
pub type FfmpegDestroyFn = unsafe extern "C" fn(*mut c_void);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_field_roundtrip_and_truncation() {
        let mut r = FfmpegProbeResult::default();
        assert_eq!(r.backend_name(), "");
        r.set_backend("ffmpeg-d3d11va");
        assert_eq!(r.backend_name(), "ffmpeg-d3d11va");
        // 超长名字被截断但仍是合法 ASCII、仍以 NUL 结尾。
        r.set_backend("0123456789012345678901234567890123456789");
        assert_eq!(r.backend_name().len(), 31);
        assert_eq!(r.backend[31], 0);
    }

    #[test]
    fn probe_flags() {
        let r = FfmpegProbeResult {
            flags: PROBE_FLAG_H264 | PROBE_FLAG_YUV420,
            ..Default::default()
        };
        assert!(r.has(PROBE_FLAG_H264));
        assert!(!r.has(PROBE_FLAG_HARDWARE));
        assert!(r.has(PROBE_FLAG_YUV420));
    }
}
