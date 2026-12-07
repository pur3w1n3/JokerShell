//! Graphics-path microbenchmark (research only, not part of the product).
//!
//! Measures the CPU-side pieces that dominate the current RDP/VNC frame path:
//!   * YUV 4:2:0 -> RGBA (the conversion IronRDP performs after H.264 decode)
//!   * AVC444 main+aux recombination + RGBA conversion
//!   * BGRX -> RGBA per-pixel vs u32 swizzle (VNC Framebuffer::put_rect)
//!   * RDP dirty-rect packing: full-stride slice vs tightly packed rows
//!   * plain 1080p RGBA copy (one memcpy)
//!
//! Build/run:
//!   rustc -O scripts/research/bench_gfx_convert.rs -o target/bench_gfx_convert.exe
//!   target/bench_gfx_convert.exe
//!
//! These numbers are for one core and exclude decode. They are intentionally
//! scalar (no explicit SIMD) to mirror the stock IronRDP code.

use std::hint::black_box;
use std::time::Instant;

const W: usize = 1920;
const H: usize = 1080;

fn bench<F: FnMut()>(name: &str, bytes_per_iter: usize, iters: usize, mut f: F) {
    // Warmup.
    for _ in 0..2 {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        f();
        samples.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = samples[samples.len() / 2];
    let p95 = samples[(samples.len() as f64 * 0.95) as usize - 1];
    let gbs = (bytes_per_iter as f64 / 1e9) / (median / 1000.0);
    println!(
        "{name:<34} median={median:7.3} ms  p95={p95:7.3} ms  {gbs:6.2} GB/s"
    );
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

fn yuv420_to_rgba(y: &[u8], u: &[u8], v: &[u8], w: usize, h: usize, out: &mut [u8]) {
    for row in 0..h {
        let yrow = &y[row * w..(row + 1) * w];
        let urow = &u[(row / 2) * (w / 2)..(row / 2 + 1) * (w / 2)];
        let vrow = &v[(row / 2) * (w / 2)..(row / 2 + 1) * (w / 2)];
        for col in 0..w {
            let yy = 256 * i32::from(yrow[col]);
            let uu = i32::from(urow[col / 2]) - 128;
            let vv = i32::from(vrow[col / 2]) - 128;
            let o = (row * w + col) * 4;
            out[o] = clamp_u8((yy + 403 * vv) >> 8);
            out[o + 1] = clamp_u8((yy - 48 * uu - 120 * vv) >> 8);
            out[o + 2] = clamp_u8((yy + 475 * uu) >> 8);
            out[o + 3] = 0xFF;
        }
    }
}

/// AVC444 as implemented by MS-RDPEGFX: main view has 4:2:0 luma + averaged chroma,
/// auxiliary view carries the missing chroma samples. This is a simplified scalar
/// version of `Yuv444Frame::apply_main_view` + `apply_auxiliary_view` + `to_rgba`.
fn avc444_to_rgba(
    my: &[u8],
    mu: &[u8],
    mv: &[u8],
    ay: &[u8],
    au: &[u8],
    av: &[u8],
    w: usize,
    h: usize,
    out: &mut [u8],
) {
    let cw = w / 2;
    for row in 0..h {
        for col in 0..w {
            let yy = i32::from(my[row * w + col]);
            // Even/even: reverse filter using the three neighbours; other pixels take
            // the averaged chroma directly. This mirrors the spec closely enough for
            // a cost estimate.
            let (uu, vv): (i32, i32) = if row % 2 == 0 && col % 2 == 0 {
                let r0 = (row / 2).min(h / 2 - 1);
                let r1 = (row / 2 + 1).min(h / 2 - 1);
                let c0 = (col / 2).min(cw - 1);
                let c1 = (col / 2 + 1).min(cw - 1);
                let a = i32::from(mu[r0 * cw + c0]);
                let b = i32::from(mu[r0 * cw + c1]);
                let c = i32::from(mu[r1 * cw + c0]);
                let d = i32::from(mu[r1 * cw + c1]);
                let va = i32::from(mv[r0 * cw + c0]);
                let vb = i32::from(mv[r0 * cw + c1]);
                let vc = i32::from(mv[r1 * cw + c0]);
                let vd = i32::from(mv[r1 * cw + c1]);
                (
                    i32::from(clamp_u8(4 * a - b - c - d)),
                    i32::from(clamp_u8(4 * va - vb - vc - vd)),
                )
            } else if row % 2 == 1 {
                // Odd rows come from the auxiliary luma (V1 layout), roughly half U/half V.
                let aux = i32::from(ay[row * w + col]);
                (aux, i32::from(au[(row / 2) * cw + col / 2]))
            } else {
                (
                    i32::from(mu[(row / 2) * cw + col / 2]),
                    i32::from(av[(row / 2) * cw + col / 2]),
                )
            };
            let uu = uu - 128;
            let vv = vv - 128;
            let o = (row * w + col) * 4;
            out[o] = clamp_u8((256 * yy + 403 * vv) >> 8);
            out[o + 1] = clamp_u8((256 * yy - 48 * uu - 120 * vv) >> 8);
            out[o + 2] = clamp_u8((256 * yy + 475 * uu) >> 8);
            out[o + 3] = 0xFF;
        }
    }
}

fn bgrx_to_rgba_per_pixel(src: &[u8], dst: &mut [u8]) {
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 0xFF;
    }
}

fn bgrx_to_rgba_u32(src: &[u8], dst: &mut [u8]) {
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
        // BGRX (0xXXRRGGBB little-endian) -> RGBA (0xFFBBGGRR).
        let r = (v & 0x00FF_0000) >> 16;
        let g = v & 0x0000_FF00;
        let b = (v & 0x0000_00FF) << 16;
        d.copy_from_slice(&(0xFF00_0000 | r | g | b).to_le_bytes());
    }
}

fn pack_rect(src: &[u8], stride: usize, w: usize, h: usize, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(w * h * 4);
    for row in 0..h {
        let start = row * stride;
        out.extend_from_slice(&src[start..start + w * 4]);
    }
}

fn main() {
    println!("resolution: {W}x{H}, one core, scalar code\n");

    let y = vec![128u8; W * H];
    let u = vec![128u8; (W / 2) * (H / 2)];
    let v = vec![128u8; (W / 2) * (H / 2)];
    let mut rgba = vec![0u8; W * H * 4];
    bench("YUV420 -> RGBA (1080p)", W * H * 4, 20, || {
        yuv420_to_rgba(&y, &u, &v, W, H, &mut rgba);
        black_box(&rgba);
    });

    // Two 4:2:0 views: 1080p main + 1080p auxiliary.
    let ay = vec![128u8; W * H];
    let au = vec![128u8; (W / 2) * (H / 2)];
    let av = vec![128u8; (W / 2) * (H / 2)];
    let mut rgba2 = vec![0u8; W * H * 4];
    bench("AVC444 combine + RGBA (1080p)", W * H * 4, 20, || {
        avc444_to_rgba(&y, &u, &v, &ay, &au, &av, W, H, &mut rgba2);
        black_box(&rgba2);
    });

    let bgrx = vec![0x40u8; W * H * 4];
    let mut out = vec![0u8; W * H * 4];
    bench("BGRX -> RGBA per-pixel (1080p)", W * H * 4, 20, || {
        bgrx_to_rgba_per_pixel(&bgrx, &mut out);
        black_box(&out);
    });
    bench("BGRX -> RGBA u32 swizzle (1080p)", W * H * 4, 20, || {
        bgrx_to_rgba_u32(&bgrx, &mut out);
        black_box(&out);
    });

    // RDP currently hands out a full-stride slice for a dirty rect. Compare the bytes
    // that must cross the IPC boundary with a tightly packed rect.
    for (w, h) in [(200usize, 100usize), (800, 600), (1920, 1080)] {
        let stride = W * 4;
        let full = (h - 1) * stride + w * 4;
        let tight = w * h * 4;
        println!(
            "RDP rect {w}x{h}: full-stride slice={:.1} KiB, tight={:.1} KiB, ratio={:.2}x",
            full as f64 / 1024.0,
            tight as f64 / 1024.0,
            full as f64 / tight as f64
        );
    }

    let src = vec![0u8; W * H * 4];
    let mut packed = Vec::with_capacity(W * H * 4);
    bench("pack 800x600 rect from full frame", 800 * 600 * 4, 50, || {
        pack_rect(&src, W * 4, 800, 600, &mut packed);
        black_box(&packed);
    });
    bench("memcpy 1080p RGBA (8.29 MiB)", W * H * 4, 50, || {
        out.copy_from_slice(&src);
        black_box(&out);
    });
}
