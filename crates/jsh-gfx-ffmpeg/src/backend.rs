//! FFmpeg 后端（feature `ffmpeg`，需要 FFmpeg 开发库）。
//!
//! **本机没有 FFmpeg 开发库，此路径未在本机编译/运行验证。**
//! 构建方式见 `plugins/ffmpeg/README.md` 与三平台脚本。
//!
//! 设计取舍：
//! - 只做 H.264 解码，不做 demux/网络/滤镜；
//! - 硬件路径用 `AVHWDeviceType`（D3D11VA / VideoToolbox / VAAPI），
//!   解码后 `av_hwframe_transfer_data` 下载成 NV12/YUV420P；
//! - 始终输出 YUV 4:2:0 平面，RGBA 与 BT.709 full range 由主程序完成；
//! - 输出缓冲保存在解码上下文里，下一次 decode/destroy 前有效（ABI 约定）。

use std::ffi::c_void;
use std::ptr;

use ffmpeg_sys_next as ff;

use jsh_gfx::ffmpeg_abi::{
    FfmpegConfig, FfmpegFrame, FfmpegProbeResult, FRAME_FORMAT_YUV420, PROBE_FLAG_H264,
    PROBE_FLAG_HARDWARE, PROBE_FLAG_YUV420, STATUS_DECODE_ERROR, STATUS_OK, STATUS_UNSUPPORTED,
};

/// 本组件声明的最大输出尺寸（probe 同步上报）。
const MAX_FRAME_WIDTH: usize = 4096;
const MAX_FRAME_HEIGHT: usize = 2304;
const MAX_FRAME_PIXELS: usize = MAX_FRAME_WIDTH * MAX_FRAME_HEIGHT;
/// 行距硬上限（每像素最多 4 字节 + 对齐余量）。
const MAX_STRIDE: usize = MAX_FRAME_WIDTH * 4;
const MAX_PLANE_BYTES: usize = MAX_FRAME_PIXELS * 2;

/// 单实例解码上下文。
struct DecoderCtx {
    codec: *mut ff::AVCodecContext,
    /// 最近一帧的平面缓冲：`FfmpegFrame` 的指针指向这里。
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    y_stride: usize,
    uv_stride: usize,
    width: u32,
    height: u32,
}

fn backend_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "ffmpeg-d3d11va"
    } else if cfg!(target_os = "macos") {
        "ffmpeg-videotoolbox"
    } else if cfg!(target_os = "linux") {
        "ffmpeg-vaapi"
    } else {
        "ffmpeg-software"
    }
}

fn hw_device_type() -> Option<ff::AVHWDeviceType> {
    if cfg!(target_os = "windows") {
        Some(ff::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA)
    } else if cfg!(target_os = "macos") {
        Some(ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX)
    } else if cfg!(target_os = "linux") {
        Some(ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI)
    } else {
        None
    }
}

/// 创建并返回硬件设备引用（成功时由调用方负责 `av_buffer_unref`）。
unsafe fn create_hw_device(kind: ff::AVHWDeviceType) -> Option<*mut ff::AVBufferRef> {
    let mut device: *mut ff::AVBufferRef = ptr::null_mut();
    // SAFETY: device 是有效输出指针；device/opts 传 null 表示默认设备。
    let status =
        unsafe { ff::av_hwdevice_ctx_create(&mut device, kind, ptr::null(), ptr::null_mut(), 0) };
    if status < 0 || device.is_null() {
        None
    } else {
        Some(device)
    }
}

pub fn probe(out: &mut FfmpegProbeResult) -> i32 {
    out.set_backend(backend_name());
    let mut flags = PROBE_FLAG_H264 | PROBE_FLAG_YUV420;
    if let Some(kind) = hw_device_type() {
        // 真正能建出设备才宣告硬件能力，避免能力协商与实际不符。
        // SAFETY: create_hw_device 内部已按 FFmpeg API 使用指针。
        if let Some(mut device) = unsafe { create_hw_device(kind) } {
            flags |= PROBE_FLAG_HARDWARE;
            // SAFETY: device 来自 av_hwdevice_ctx_create 且尚未释放。
            unsafe { ff::av_buffer_unref(&mut device) };
        }
    }
    out.flags = flags;
    out.max_width = MAX_FRAME_WIDTH as u32;
    out.max_height = MAX_FRAME_HEIGHT as u32;
    STATUS_OK
}

pub fn create(config: &FfmpegConfig) -> *mut c_void {
    // SAFETY: FFmpeg 调用集中在 create_decoder，内部逐项检查返回值。
    match unsafe { create_decoder(config) } {
        Ok(ctx) => ctx.cast::<c_void>(),
        Err(()) => ptr::null_mut(),
    }
}

unsafe fn create_decoder(config: &FfmpegConfig) -> Result<*mut DecoderCtx, ()> {
    // SAFETY: 标准 FFmpeg 初始化流程；每个指针在使用前检查非空。
    unsafe {
        let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_H264);
        if codec.is_null() {
            return Err(());
        }
        let codec_ctx = ff::avcodec_alloc_context3(codec);
        if codec_ctx.is_null() {
            return Err(());
        }
        (*codec_ctx).thread_count = i32::try_from(config.threads).unwrap_or(0);
        if config.hardware != 0 {
            if let Some(device) = hw_device_type().and_then(|kind| create_hw_device(kind)) {
                (*codec_ctx).hw_device_ctx = device;
            }
        }
        let status = ff::avcodec_open2(codec_ctx, codec, ptr::null_mut());
        if status < 0 {
            let mut codec_ctx = codec_ctx;
            ff::avcodec_free_context(&mut codec_ctx);
            return Err(());
        }
        Ok(Box::into_raw(Box::new(DecoderCtx {
            codec: codec_ctx,
            y: Vec::new(),
            u: Vec::new(),
            v: Vec::new(),
            y_stride: 0,
            uv_stride: 0,
            width: 0,
            height: 0,
        })))
    }
}

pub fn decode(ctx: *mut c_void, data: &[u8], out: &mut FfmpegFrame, _want_yuv: bool) -> i32 {
    if ctx.is_null() || data.is_empty() {
        return STATUS_DECODE_ERROR;
    }
    // SAFETY: create 返回的指针类型固定；调用方保证生命周期。
    let decoder = unsafe { &mut *ctx.cast::<DecoderCtx>() };
    // SAFETY: decode_frame 只使用有效的解码上下文与输入切片。
    match unsafe { decode_frame(decoder, data, out) } {
        Ok(()) => STATUS_OK,
        Err(status) => status,
    }
}

unsafe fn decode_frame(
    decoder: &mut DecoderCtx,
    data: &[u8],
    out: &mut FfmpegFrame,
) -> Result<(), i32> {
    let annex_b = normalize_to_annex_b(data);
    // SAFETY: FFmpeg 对象由本函数创建并逐个释放；所有指针使用前检查。
    unsafe {
        let packet = ff::av_packet_alloc();
        if packet.is_null() {
            return Err(STATUS_DECODE_ERROR);
        }
        let mut packet = packet;
        let len = i32::try_from(annex_b.len()).map_err(|_| STATUS_DECODE_ERROR)?;
        if ff::av_new_packet(packet, len) < 0 {
            ff::av_packet_free(&mut packet);
            return Err(STATUS_DECODE_ERROR);
        }
        ptr::copy_nonoverlapping(annex_b.as_ptr(), (*packet).data, annex_b.len());
        let send = ff::avcodec_send_packet(decoder.codec, packet);
        ff::av_packet_free(&mut packet);
        if send < 0 {
            return Err(STATUS_DECODE_ERROR);
        }

        let frame = ff::av_frame_alloc();
        if frame.is_null() {
            return Err(STATUS_DECODE_ERROR);
        }
        let mut frame = frame;
        let receive = ff::avcodec_receive_frame(decoder.codec, frame);
        if receive < 0 {
            ff::av_frame_free(&mut frame);
            return Err(STATUS_DECODE_ERROR);
        }

        let mut sw = frame;
        if is_hw_format((*frame).format) {
            let sw_frame = ff::av_frame_alloc();
            if sw_frame.is_null() {
                ff::av_frame_free(&mut frame);
                return Err(STATUS_DECODE_ERROR);
            }
            let mut sw_frame = sw_frame;
            let transfer = ff::av_hwframe_transfer_data(sw_frame, frame, 0);
            ff::av_frame_free(&mut frame);
            if transfer < 0 {
                ff::av_frame_free(&mut sw_frame);
                return Err(STATUS_DECODE_ERROR);
            }
            sw = sw_frame;
        }

        let result = copy_planes(decoder, sw, out);
        ff::av_frame_free(&mut sw);
        result
    }
}

fn is_hw_format(format: i32) -> bool {
    format == ff::AVPixelFormat::AV_PIX_FMT_D3D11 as i32
        || format == ff::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as i32
        || format == ff::AVPixelFormat::AV_PIX_FMT_VAAPI as i32
}

/// 把 AVFrame 的平面拷进 `DecoderCtx` 的稳定缓冲，并填充 `out` 指针。
unsafe fn copy_planes(
    decoder: &mut DecoderCtx,
    frame: *const ff::AVFrame,
    out: &mut FfmpegFrame,
) -> Result<(), i32> {
    // SAFETY: frame 是刚由 avcodec_receive_frame/transfer 得到的有效帧。
    unsafe {
        let width = usize::try_from((*frame).width).map_err(|_| STATUS_DECODE_ERROR)?;
        let height = usize::try_from((*frame).height).map_err(|_| STATUS_DECODE_ERROR)?;
        if width == 0 || height == 0 {
            return Err(STATUS_DECODE_ERROR);
        }
        // 码流 SPS 可声明任意尺寸：在分配任何平面缓冲前先按声明上限拒绝。
        if width > MAX_FRAME_WIDTH || height > MAX_FRAME_HEIGHT {
            return Err(STATUS_UNSUPPORTED);
        }
        if width
            .checked_mul(height)
            .map_or(true, |pixels| pixels > MAX_FRAME_PIXELS)
        {
            return Err(STATUS_UNSUPPORTED);
        }
        let format = (*frame).format;
        if format == ff::AVPixelFormat::AV_PIX_FMT_YUV420P as i32 {
            let (y, y_stride) = copy_plane(frame, 0, height)?;
            let (u, uv_stride) = copy_plane(frame, 1, height.div_ceil(2))?;
            let (v, v_stride) = copy_plane(frame, 2, height.div_ceil(2))?;
            if uv_stride != v_stride {
                return Err(STATUS_DECODE_ERROR);
            }
            decoder.y = y;
            decoder.u = u;
            decoder.v = v;
            decoder.y_stride = y_stride;
            decoder.uv_stride = uv_stride;
        } else if format == ff::AVPixelFormat::AV_PIX_FMT_NV12 as i32 {
            let (y, y_stride) = copy_plane(frame, 0, height)?;
            let uv_ptr = (*frame).data[1];
            let uv_linesize = (*frame).linesize[1];
            if uv_ptr.is_null() || uv_linesize <= 0 {
                return Err(STATUS_DECODE_ERROR);
            }
            let uv_stride = usize::try_from(uv_linesize).map_err(|_| STATUS_DECODE_ERROR)?;
            let chroma_w = width.div_ceil(2);
            let chroma_h = height.div_ceil(2);
            if uv_stride == 0 || uv_stride > MAX_STRIDE || uv_stride < chroma_w * 2 {
                return Err(STATUS_DECODE_ERROR);
            }
            let uv_len = uv_stride
                .checked_mul(chroma_h)
                .ok_or(STATUS_DECODE_ERROR)?;
            if uv_len > MAX_PLANE_BYTES {
                return Err(STATUS_UNSUPPORTED);
            }
            let mut u = vec![0u8; uv_len];
            let mut v = vec![0u8; uv_len];
            for row in 0..chroma_h {
                for col in 0..chroma_w {
                    let src = uv_ptr.add(row * uv_stride + col * 2);
                    u[row * uv_stride + col] = *src;
                    v[row * uv_stride + col] = *src.add(1);
                }
            }
            decoder.y = y;
            decoder.u = u;
            decoder.v = v;
            decoder.y_stride = y_stride;
            decoder.uv_stride = uv_stride;
        } else {
            return Err(STATUS_UNSUPPORTED);
        }
        decoder.width = u32::try_from(width).map_err(|_| STATUS_DECODE_ERROR)?;
        decoder.height = u32::try_from(height).map_err(|_| STATUS_DECODE_ERROR)?;

        out.width = decoder.width;
        out.height = decoder.height;
        out.format = FRAME_FORMAT_YUV420;
        out.y = decoder.y.as_mut_ptr();
        out.y_len = decoder.y.len();
        out.y_stride = decoder.y_stride;
        out.u = decoder.u.as_mut_ptr();
        out.u_len = decoder.u.len();
        out.u_stride = decoder.uv_stride;
        out.v = decoder.v.as_mut_ptr();
        out.v_len = decoder.v.len();
        out.v_stride = decoder.uv_stride;
        Ok(())
    }
}

/// 拷贝一个平面：整行拷贝 `stride × rows`，保证后续按 stride 读取安全。
unsafe fn copy_plane(
    frame: *const ff::AVFrame,
    plane: usize,
    rows: usize,
) -> Result<(Vec<u8>, usize), i32> {
    // SAFETY: frame 有效；data/linesize 由 FFmpeg 填充。
    unsafe {
        let ptr = (*frame).data[plane];
        let linesize = (*frame).linesize[plane];
        if ptr.is_null() || linesize <= 0 {
            return Err(STATUS_DECODE_ERROR);
        }
        let stride = usize::try_from(linesize).map_err(|_| STATUS_DECODE_ERROR)?;
        if stride == 0 || stride > MAX_STRIDE || rows > MAX_FRAME_HEIGHT {
            return Err(STATUS_UNSUPPORTED);
        }
        let len = stride.checked_mul(rows).ok_or(STATUS_DECODE_ERROR)?;
        if len > MAX_PLANE_BYTES {
            return Err(STATUS_UNSUPPORTED);
        }
        let mut buf = vec![0u8; len];
        ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), len);
        Ok((buf, stride))
    }
}

/// Annex B 原样返回；AVCC（4 字节大端长度前缀）转 Annex B。
fn normalize_to_annex_b(data: &[u8]) -> Vec<u8> {
    if data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]) {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut offset = 0usize;
    while offset + 4 <= data.len() {
        let len = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        offset += 4;
        if len == 0 || offset + len > data.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[offset..offset + len]);
        offset += len;
    }
    if out.is_empty() {
        data.to_vec()
    } else {
        out
    }
}

pub fn destroy(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: 指针来自 create 的 Box::into_raw，且 ABI 约定只销毁一次。
    let mut decoder = unsafe { Box::from_raw(ctx.cast::<DecoderCtx>()) };
    if !decoder.codec.is_null() {
        // SAFETY: codec 来自 avcodec_alloc_context3，尚未释放。
        unsafe { ff::avcodec_free_context(&mut decoder.codec) };
    }
}
