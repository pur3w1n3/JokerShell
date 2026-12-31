//! YUV 4:2:0 / NV12 → RGBA 的颜色转换。
//!
//! MS-RDPEGFX 的 AVC420/AVC444 使用 **BT.709 full range**（见
//! `docs/07-graphics-acceleration.md` §4.4）。不要用 BT.601 limited，
//! 否则 RDP 画面会整体偏色。这里用 10 位定点整数实现，避免引入额外依赖。

/// BT.709 full range 的定点系数（Q10）：
/// R = Y + 1.5748·Cr；G = Y - 0.1873·Cb - 0.4681·Cr；B = Y + 1.8556·Cb。
const COEF_R_V: i32 = 1613;
const COEF_G_U: i32 = 192;
const COEF_G_V: i32 = 479;
const COEF_B_U: i32 = 1900;
const FIX_SHIFT: i32 = 10;
const FIX_HALF: i32 = 1 << (FIX_SHIFT - 1);
/// 单帧最大像素数硬上限（16M 像素），防止畸形尺寸触发超大分配。
pub const MAX_CONVERT_PIXELS: usize = 16 * 1024 * 1024;

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// 由 Y/Cb/Cr 计算 RGBA（alpha 固定 255）。
#[inline]
pub fn yuv_to_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    let y = i32::from(y);
    let cb = i32::from(u) - 128;
    let cr = i32::from(v) - 128;
    let r = y + ((COEF_R_V * cr + FIX_HALF) >> FIX_SHIFT);
    let g = y - ((COEF_G_U * cb + COEF_G_V * cr + FIX_HALF) >> FIX_SHIFT);
    let b = y + ((COEF_B_U * cb + FIX_HALF) >> FIX_SHIFT);
    [clamp_u8(r), clamp_u8(g), clamp_u8(b), 255]
}

/// 平面 YUV 4:2:0 → 紧凑 RGBA。
///
/// 任一平面短于 `stride × 行数`（或宽高为 0）时返回 `None`，绝不越界读。
#[allow(clippy::too_many_arguments)]
pub fn yuv420_to_rgba_bt709_full(
    width: u16,
    height: u16,
    y: &[u8],
    y_stride: usize,
    u: &[u8],
    v: &[u8],
    uv_stride: usize,
) -> Option<Vec<u8>> {
    let (w, h) = (usize::from(width), usize::from(height));
    if w == 0 || h == 0 {
        return None;
    }
    let pixels = w.checked_mul(h)?;
    if pixels > MAX_CONVERT_PIXELS {
        return None;
    }
    let cw = width.div_ceil(2) as usize;
    let ch = height.div_ceil(2) as usize;
    let y_needed = y_stride.checked_mul(h - 1)?.checked_add(w)?;
    let uv_needed = uv_stride.checked_mul(ch - 1)?.checked_add(cw)?;
    if y.len() < y_needed || u.len() < uv_needed || v.len() < uv_needed {
        return None;
    }
    let out_len = pixels.checked_mul(4)?;
    let mut out = vec![0u8; out_len];
    for row in 0..h {
        let y_row = &y[row * y_stride..row * y_stride + w];
        let c_row = row / 2;
        let u_row = &u[c_row * uv_stride..c_row * uv_stride + cw];
        let v_row = &v[c_row * uv_stride..c_row * uv_stride + cw];
        let dst = &mut out[row * w * 4..(row + 1) * w * 4];
        for col in 0..w {
            let px = yuv_to_rgba(y_row[col], u_row[col / 2], v_row[col / 2]);
            dst[col * 4..col * 4 + 4].copy_from_slice(&px);
        }
    }
    Some(out)
}

/// NV12（Y 平面 + 交错 UV）→ 紧凑 RGBA。
///
/// `stride` 是 Y/UV 共用的行距；UV 平面从 `stride * height` 开始。
pub fn nv12_to_rgba_bt709_full(
    width: u16,
    height: u16,
    data: &[u8],
    stride: usize,
) -> Option<Vec<u8>> {
    let (w, h) = (usize::from(width), usize::from(height));
    if w == 0 || h == 0 {
        return None;
    }
    let pixels = w.checked_mul(h)?;
    if pixels > MAX_CONVERT_PIXELS {
        return None;
    }
    let cw = width.div_ceil(2) as usize;
    let ch = height.div_ceil(2) as usize;
    // 每行至少能放下有效像素：Y 行需要 stride >= w，UV 行需要 stride >= cw*2。
    // 否则下面的行切片会越过缓冲区（来自解码器的畸形 stride 不能 panic）。
    let uv_row = cw.checked_mul(2)?;
    if stride < w || stride < uv_row {
        return None;
    }
    let y_len = stride.checked_mul(h)?;
    let uv_len = stride.checked_mul(ch - 1)?.checked_add(uv_row)?;
    if data.len() < y_len.checked_add(uv_len)? {
        return None;
    }
    let uv_base = y_len;
    let out_len = pixels.checked_mul(4)?;
    let mut out = vec![0u8; out_len];
    for row in 0..h {
        let y_row = &data[row * stride..row * stride + w];
        let c_row = row / 2;
        let uv_row = &data[uv_base + c_row * stride..uv_base + c_row * stride + cw * 2];
        let dst = &mut out[row * w * 4..(row + 1) * w * 4];
        for col in 0..w {
            let c = col / 2;
            let px = yuv_to_rgba(y_row[col], uv_row[c * 2], uv_row[c * 2 + 1]);
            dst[col * 4..col * 4 + 4].copy_from_slice(&px);
        }
    }
    Some(out)
}

/// NV12 拆分结果：(Y 平面, U 平面, V 平面, UV 行距)。
pub type Nv12Planes = (Vec<u8>, Vec<u8>, Vec<u8>, usize);

/// NV12（Y 平面 + 交错 UV）→ 平面 YUV 4:2:0（Y 保持原行距，UV 紧凑）。
///
/// 返回 [`Nv12Planes`]；数据不足时返回 `None`。
pub fn split_nv12(width: u16, height: u16, data: &[u8], stride: usize) -> Option<Nv12Planes> {
    let (w, h) = (usize::from(width), usize::from(height));
    if w == 0 || h == 0 {
        return None;
    }
    let pixels = w.checked_mul(h)?;
    if pixels > MAX_CONVERT_PIXELS {
        return None;
    }
    let cw = width.div_ceil(2) as usize;
    let ch = height.div_ceil(2) as usize;
    let uv_row = cw.checked_mul(2)?;
    if stride < w || stride < uv_row {
        return None;
    }
    let y_len = stride.checked_mul(h)?;
    let uv_len = stride.checked_mul(ch - 1)?.checked_add(uv_row)?;
    if data.len() < y_len.checked_add(uv_len)? {
        return None;
    }
    let y = data[..y_len].to_vec();
    let chroma_len = cw.checked_mul(ch)?;
    let mut u = vec![0u8; chroma_len];
    let mut v = vec![0u8; chroma_len];
    for row in 0..ch {
        for col in 0..cw {
            let src = y_len + row * stride + col * 2;
            u[row * cw + col] = data[src];
            v[row * cw + col] = data[src + 1];
        }
    }
    Some((y, u, v, cw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_chroma_is_gray() {
        assert_eq!(yuv_to_rgba(0, 128, 128), [0, 0, 0, 255]);
        assert_eq!(yuv_to_rgba(128, 128, 128), [128, 128, 128, 255]);
        assert_eq!(yuv_to_rgba(255, 128, 128), [255, 255, 255, 255]);
    }

    #[test]
    fn bt709_primaries_stay_in_range() {
        // BT.709 full range 的近似红/蓝：只需验证符号与范围合理。
        let red = yuv_to_rgba(63, 102, 240);
        assert!(red[0] > 200 && red[1] < 60 && red[2] < 70, "red={red:?}");
        let blue = yuv_to_rgba(32, 240, 118);
        assert!(blue[2] > 200 && blue[0] < 60, "blue={blue:?}");
        assert_eq!(red[3], 255);
    }

    #[test]
    fn yuv420_odd_size_and_bounds() {
        // 3×3：色度平面 2×2。行距故意大于有效宽。
        let y = vec![100u8; 4 * 3];
        let u = vec![128u8; 2 * 2];
        let v = vec![128u8; 2 * 2];
        let rgba = yuv420_to_rgba_bt709_full(3, 3, &y, 4, &u, &v, 2).expect("3x3");
        assert_eq!(rgba.len(), 3 * 3 * 4);
        // 平面过短必须安全返回 None。
        assert!(yuv420_to_rgba_bt709_full(3, 3, &y[..5], 4, &u, &v, 2).is_none());
        assert!(yuv420_to_rgba_bt709_full(0, 3, &y, 4, &u, &v, 2).is_none());
    }

    #[test]
    fn conversions_reject_oversized_dimensions() {
        let empty: &[u8] = &[];
        assert!(yuv420_to_rgba_bt709_full(4096, 4097, empty, 0, empty, empty, 0).is_none());
        assert!(nv12_to_rgba_bt709_full(4096, 4097, empty, 0).is_none());
        assert!(split_nv12(4096, 4097, empty, 0).is_none());
        assert!(split_nv12(u16::MAX, u16::MAX, empty, 0).is_none());
    }

    #[test]
    fn nv12_matches_planar_conversion() {
        // 2×2 的 NV12：Y=100，UV=(128,128) → 与平面路径同色。
        let mut nv12 = vec![100u8; 2 * 2]; // Y 平面（stride=2）
        nv12.extend_from_slice(&[128, 128]); // 一行 UV
        let rgba = nv12_to_rgba_bt709_full(2, 2, &nv12, 2).expect("nv12");
        assert_eq!(rgba.len(), 2 * 2 * 4);
        let expect = yuv_to_rgba(100, 128, 128);
        assert_eq!(&rgba[..4], &expect);
        // UV 平面缺失必须安全返回 None。
        assert!(nv12_to_rgba_bt709_full(2, 2, &nv12[..4], 2).is_none());
        // stride < 宽度：行切片会越过缓冲区，必须拒绝而不是 panic。
        assert!(nv12_to_rgba_bt709_full(65535, 1, &[0u8; 3], 1).is_none());
        assert!(nv12_to_rgba_bt709_full(4, 1, &[0u8; 8], 1).is_none());
        // split_nv12 输出紧凑 UV 平面，可再次喂给平面转换。
        let (y, u, v, uv_stride) = split_nv12(2, 2, &nv12, 2).expect("split");
        assert_eq!(uv_stride, 1);
        let planar = yuv420_to_rgba_bt709_full(2, 2, &y, 2, &u, &v, uv_stride).expect("planar");
        assert_eq!(planar, rgba);
    }
}
