//! ZRLE / Tight 编码的纯解码逻辑（无 I/O，可单测）。
//!
//! 依据 RFB 规范「ZRLE Encoding」「Tight Encoding」章节，并对照 TigerVNC
//! 的 ZRLEDecoder / TightDecoder 的行为。客户端固定请求
//! 32bpp / 24-depth / little-endian / 8-8-8 BGRX 像素格式，因此：
//! - ZRLE 的 CPIXEL 是像素最低 3 字节，wire 内存序为 `[B, G, R]`；
//! - Tight 的 TPIXEL 恒为 `[R, G, B]`（与端序无关）。
//!
//! 两者都还原成 `Framebuffer::put_rect` 期望的 BGRX 四字节像素。
//!
//! RFB 规定 zlib 解压流在整个连接上复用（每个矩形的数据是同一个 zlib 流
//! 经 Z_SYNC_FLUSH 分隔的一段），所以 [`ZlibStream`] 必须由 VncClient 持有，
//! 跨矩形复用，不能每个矩形新建。

use flate2::{Decompress, FlushDecompress, Status};
use jsh_core::{DomainError, Result};

const ZRLE_TILE: usize = 64;
const CPIXEL_LEN: usize = 3;
const TPIXEL_LEN: usize = 3;
const BPP: usize = 4;

/// 并行解码的最小矩形（字节）：小矩形开线程反而更慢。
const ZRLE_PAR_MIN_BYTES: usize = 128 * 1024;
/// 并行上限：VNC 解码不是唯一任务，线程过多会和 UI/RDP 争 CPU。
const ZRLE_PAR_MAX_THREADS: usize = 4;

/// 打包调色板模式下每个像素的位数（MSB 优先，行尾按字节对齐）。
fn palette_bits(pal_size: usize) -> u8 {
    if pal_size > 16 {
        8
    } else if pal_size > 4 {
        4
    } else if pal_size > 2 {
        2
    } else {
        1
    }
}

// ─── 跨矩形复用的 zlib 解压流 ─────────────────────────────────────────────

/// 一个持续存在的 zlib 解压器。每个 RFB 压缩矩形只携带整个 zlib 流的一段
/// （Z_SYNC_FLUSH 分隔），因此必须跨矩形保持状态。
pub struct ZlibStream {
    dec: Decompress,
}

impl ZlibStream {
    pub fn new() -> Self {
        Self {
            dec: Decompress::new(true),
        }
    }

    /// 按服务器 compression-control 的 reset 位重置该流。
    pub fn reset(&mut self) {
        self.dec.reset(true);
    }

    /// 解压一个 Z_SYNC_FLUSH 分隔的压缩块，返回它对应的解压输出。
    ///
    /// `max_out` 是允许的解压输出上限：压缩块来自网络，可能是 zlib 炸弹
    /// （几 KB 输入膨胀成几 GB 输出），必须按调用方已知的矩形数据量设防。
    pub fn inflate_chunk(&mut self, compressed: &[u8], max_out: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut scratch = [0u8; 8192];
        let mut in_pos = 0usize;
        let mut stream_end = false;

        // 一直排空到「无进展」为止：输入读完不代表输出已取完——zlib 内部缓冲
        // 在输出大于 scratch 时仍会滞留数据，必须再用空输入调用一次才能取净。
        loop {
            let before_in = self.dec.total_in() as usize;
            let before_out = self.dec.total_out() as usize;
            let status = self
                .dec
                .decompress(&compressed[in_pos..], &mut scratch, FlushDecompress::Sync)
                .map_err(|e| DomainError::protocol("vnc", format!("zlib 解压失败: {e}")))?;
            let consumed = self.dec.total_in() as usize - before_in;
            // 以本次调用前后的 total_out 差为准，不受上一块残留输出的影响。
            let written = self.dec.total_out() as usize - before_out;
            if written > scratch.len() {
                return Err(DomainError::protocol("vnc", "zlib 解压输出计数异常"));
            }
            if out.len().saturating_add(written) > max_out {
                return Err(DomainError::protocol(
                    "vnc",
                    format!("zlib 解压输出超过上限 {max_out} 字节（疑似压缩炸弹）"),
                ));
            }
            out.extend_from_slice(&scratch[..written]);
            in_pos += consumed;

            if status == Status::StreamEnd {
                // 少数服务器为每个矩形建立独立 zlib 流；检测到此情况后重置，
                // 使下一个压缩块能从新的 zlib 头开始解码（兼容两种实现）。
                stream_end = true;
                break;
            }
            if consumed == 0 && written == 0 {
                if in_pos >= compressed.len() {
                    break; // 输入耗尽且没有更多可输出的数据：本块完成。
                }
                return Err(DomainError::protocol(
                    "vnc",
                    "zlib 解压停滞（压缩数据不足）",
                ));
            }
        }
        if stream_end {
            self.reset();
        }
        Ok(out)
    }
}

impl Default for ZlibStream {
    fn default() -> Self {
        Self::new()
    }
}

// ─── ZRLE ────────────────────────────────────────────────────────────────

fn next_u8(data: &[u8], pos: &mut usize) -> Result<u8> {
    let b = *data
        .get(*pos)
        .ok_or_else(|| DomainError::protocol("vnc", "ZRLE/Tight 数据提前结束"))?;
    *pos += 1;
    Ok(b)
}

/// 读取 CPIXEL（小端 32bpp 最低 3 字节 = [B, G, R]），补齐为 BGRX。
fn read_cpixel(data: &[u8], pos: &mut usize) -> Result<[u8; BPP]> {
    if data.len().saturating_sub(*pos) < CPIXEL_LEN {
        return Err(DomainError::protocol("vnc", "ZRLE CPIXEL 数据不足"));
    }
    let b = &data[*pos..*pos + CPIXEL_LEN];
    *pos += CPIXEL_LEN;
    Ok([b[0], b[1], b[2], 0])
}

/// ZRLE 行程长度：把所有字节累加，遇到非 255 字节结束，最后再 +1。
fn read_run_len(data: &[u8], pos: &mut usize) -> Result<usize> {
    let mut len = 1usize;
    loop {
        let b = next_u8(data, pos)? as usize;
        len = len
            .checked_add(b)
            .ok_or_else(|| DomainError::protocol("vnc", "ZRLE 行程长度溢出"))?;
        if b != 255 {
            return Ok(len);
        }
    }
}

/// 解码单个 64x64（边缘更小）tile 的解压数据，返回 (tile BGRX 像素, 消费字节数)。
fn decode_zrle_tile(data: &[u8], tw: usize, th: usize) -> Result<(Vec<u8>, usize)> {
    let mut pos = 0usize;
    let mode = next_u8(data, &mut pos)?;
    let rle = mode & 0x80 != 0;
    let pal_size = (mode & 0x7f) as usize;

    // 调色板紧随 subencoding 字节；solid tile (palette=1) 也走这条路径。
    let mut palette = Vec::with_capacity(pal_size);
    for _ in 0..pal_size {
        palette.push(read_cpixel(data, &mut pos)?);
    }

    let mut tile = vec![0u8; tw * th * BPP];
    if pal_size == 1 {
        for px in tile.chunks_exact_mut(BPP) {
            px.copy_from_slice(&palette[0]);
        }
        return Ok((tile, pos));
    }

    if !rle {
        if pal_size == 0 {
            // subencoding 0：原始像素。
            for px in tile.chunks_exact_mut(BPP) {
                let c = read_cpixel(data, &mut pos)?;
                px.copy_from_slice(&c);
            }
        } else {
            // subencoding 2..127：打包调色板索引，MSB 对应最左像素，每行按字节对齐。
            let bits = palette_bits(pal_size);
            for y in 0..th {
                let mut byte = 0u8;
                let mut remaining = 0u8;
                for x in 0..tw {
                    if remaining == 0 {
                        byte = next_u8(data, &mut pos)?;
                        remaining = 8;
                    }
                    remaining -= bits;
                    // bits 可为 8：用 u16 掩码避免 `1u8 << 8` 溢出/panic。
                    let mask = (1u16 << bits) - 1;
                    let idx = ((u16::from(byte) >> remaining) & mask) as usize;
                    let color = palette.get(idx).ok_or_else(|| {
                        DomainError::protocol("vnc", format!("ZRLE 调色板索引 {idx} 越界"))
                    })?;
                    let off = (y * tw + x) * BPP;
                    tile[off..off + BPP].copy_from_slice(color);
                }
            }
        }
    } else {
        // RLE：行程可跨行，线性填满整个 tile。
        let total = tw * th;
        let mut filled = 0usize;
        while filled < total {
            let (color, run) = if pal_size == 0 {
                // subencoding 128：plain RLE，CPIXEL + 行程。
                let c = read_cpixel(data, &mut pos)?;
                (c, read_run_len(data, &mut pos)?)
            } else {
                // subencoding 130..255：palette RLE，索引最高位置 1 时跟行程。
                let idx = next_u8(data, &mut pos)?;
                let run = if idx & 0x80 != 0 {
                    read_run_len(data, &mut pos)?
                } else {
                    1
                };
                let c = *palette.get((idx & 0x7f) as usize).ok_or_else(|| {
                    DomainError::protocol("vnc", format!("ZRLE 调色板索引 {} 越界", idx & 0x7f))
                })?;
                (c, run)
            };
            let next_filled = filled.checked_add(run);
            if run == 0 || !matches!(next_filled, Some(n) if n <= total) {
                return Err(DomainError::protocol("vnc", "ZRLE 行程超出 tile 边界"));
            }
            for _ in 0..run {
                let off = filled * BPP;
                tile[off..off + BPP].copy_from_slice(&color);
                filled += 1;
            }
        }
    }
    Ok((tile, pos))
}

/// 只推进游标、不解码像素：用于并行前确定每条 tile 行带的数据起点。
///
/// 必须与 `decode_zrle_tile` 的解析流程逐字节一致（同一组 read_cpixel/read_run_len
/// 辅助函数），否则并行解码会从错误的偏移开始。像素数据本身的合法性由第二遍
/// 真正的 decode 检查，这里只保证不越界。
fn skip_zrle_tile(data: &[u8], pos: &mut usize, tw: usize, th: usize) -> Result<()> {
    let mode = next_u8(data, pos)?;
    let rle = mode & 0x80 != 0;
    let pal_size = (mode & 0x7f) as usize;

    for _ in 0..pal_size {
        let _ = read_cpixel(data, pos)?;
    }
    if pal_size == 1 {
        return Ok(());
    }

    if !rle {
        if pal_size == 0 {
            for _ in 0..tw * th {
                let _ = read_cpixel(data, pos)?;
            }
        } else {
            let row_bytes = (tw * usize::from(palette_bits(pal_size))).div_ceil(8);
            let need = row_bytes
                .checked_mul(th)
                .ok_or_else(|| DomainError::protocol("vnc", "ZRLE tile 尺寸溢出"))?;
            if data.len().saturating_sub(*pos) < need {
                return Err(DomainError::protocol("vnc", "ZRLE/Tight 数据提前结束"));
            }
            *pos += need;
        }
    } else {
        let total = tw * th;
        let mut filled = 0usize;
        while filled < total {
            let run = if pal_size == 0 {
                let _ = read_cpixel(data, pos)?;
                read_run_len(data, pos)?
            } else {
                let idx = next_u8(data, pos)?;
                if idx & 0x80 != 0 {
                    read_run_len(data, pos)?
                } else {
                    1
                }
            };
            let next = filled
                .checked_add(run)
                .ok_or_else(|| DomainError::protocol("vnc", "ZRLE 行程长度溢出"))?;
            if run == 0 || next > total {
                return Err(DomainError::protocol("vnc", "ZRLE 行程超出 tile 边界"));
            }
            filled = next;
        }
    }
    Ok(())
}

/// 解码一段连续的 tile 行带（`out` 是这些行在整帧中的连续切片）。
fn decode_zrle_bands(
    data: &[u8],
    width: usize,
    band_heights: &[usize],
    out: &mut [u8],
) -> Result<()> {
    let mut pos = 0usize;
    let mut out_pos = 0usize;
    for &band_h in band_heights {
        for tx in (0..width).step_by(ZRLE_TILE) {
            let tw = ZRLE_TILE.min(width - tx);
            let rest = data
                .get(pos..)
                .ok_or_else(|| DomainError::protocol("vnc", "ZRLE tile 数据不足"))?;
            let (tile, used) = decode_zrle_tile(rest, tw, band_h)?;
            for row in 0..band_h {
                let dst = out_pos + (row * width + tx) * BPP;
                let src = row * tw * BPP;
                out[dst..dst + tw * BPP].copy_from_slice(&tile[src..src + tw * BPP]);
            }
            pos += used;
        }
        out_pos += band_h * width * BPP;
    }
    Ok(())
}

/// 解码整个 ZRLE 矩形的解压数据；返回 BGRX 像素，长度 = width*height*4。
///
/// 大矩形按 tile 行带并行（最多 4 线程）：第一遍顺序解析出每条行带的数据起点，
/// 第二遍各线程解码互不重叠的行带（数据与输出都是连续切片，无需锁/unsafe）。
pub fn decode_zrle_tiles(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
    let total = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(BPP))
        .ok_or_else(|| DomainError::protocol("vnc", "ZRLE 矩形尺寸溢出"))?;
    let mut out = vec![0u8; total];

    // 第一遍：解析每条 tile 行带的起始偏移与行高。
    let mut starts: Vec<(usize, usize)> = Vec::new(); // (data_start, band_height)
    let mut pos = 0usize;
    for ty in (0..height).step_by(ZRLE_TILE) {
        let band_h = ZRLE_TILE.min(height - ty);
        starts.push((pos, band_h));
        for tx in (0..width).step_by(ZRLE_TILE) {
            let tw = ZRLE_TILE.min(width - tx);
            skip_zrle_tile(data, &mut pos, tw, band_h)?;
        }
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(ZRLE_PAR_MAX_THREADS)
        .min(starts.len());
    if threads < 2 || total < ZRLE_PAR_MIN_BYTES {
        let heights: Vec<usize> = starts.iter().map(|(_, h)| *h).collect();
        decode_zrle_bands(data, width, &heights, &mut out)?;
        return Ok(out);
    }

    // 按行带数均分成 threads 组：每组在数据与输出上都是连续区间。
    let per = starts.len().div_ceil(threads);
    let mut out_rest: &mut [u8] = &mut out;
    let mut groups: Vec<(usize, usize, Vec<usize>, &mut [u8])> = Vec::new();
    for chunk_start in (0..starts.len()).step_by(per) {
        let chunk_end = (chunk_start + per).min(starts.len());
        let data_start = starts[chunk_start].0;
        let data_end = starts.get(chunk_end).map(|(s, _)| *s).unwrap_or(data.len());
        let heights: Vec<usize> = starts[chunk_start..chunk_end]
            .iter()
            .map(|(_, h)| *h)
            .collect();
        let out_len: usize = heights.iter().map(|h| h * width * BPP).sum();
        let (head, tail) = out_rest.split_at_mut(out_len);
        out_rest = tail;
        groups.push((data_start, data_end, heights, head));
    }

    let mut errors: Vec<Option<DomainError>> = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = groups
            .into_iter()
            .map(|(start, end, heights, out)| {
                scope.spawn(move || decode_zrle_bands(&data[start..end], width, &heights, out))
            })
            .collect();
        for handle in handles {
            errors.push(match handle.join() {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e),
                Err(_) => Some(DomainError::protocol("vnc", "ZRLE 并行解码线程崩溃")),
            });
        }
    });
    if let Some(e) = errors.into_iter().flatten().next() {
        return Err(e);
    }
    Ok(out)
}

// ─── RRE ────────────────────────────────────────────────────────────────

/// RRE 编码（encoding 2）：一个背景像素 + N 个子矩形。
///
/// 客户端固定请求 32bpp BGRX，因此 PIXEL 恒为 4 字节；子矩形坐标为相对本矩形的
/// x/y/宽/高（U16 BE）。返回 BGRX 像素，长度 = width*height*4。
pub fn decode_rre(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| DomainError::protocol("vnc", "RRE 矩形尺寸溢出"))?;
    if data.len() < BPP + 2 {
        return Err(DomainError::protocol(
            "vnc",
            "RRE 数据缺少背景色或子矩形数量",
        ));
    }
    let mut out = vec![
        0u8;
        pixels
            .checked_mul(BPP)
            .ok_or_else(|| DomainError::protocol("vnc", "RRE 矩形尺寸溢出"))?
    ];
    let bg = &data[0..BPP];
    for px in out.chunks_exact_mut(BPP) {
        px.copy_from_slice(bg);
    }

    let count = u16::from_be_bytes([data[4], data[5]]) as usize;
    let mut pos = 6usize;
    for _ in 0..count {
        if data.len().saturating_sub(pos) < BPP + 8 {
            return Err(DomainError::protocol("vnc", "RRE 子矩形数据提前结束"));
        }
        let color = &data[pos..pos + BPP];
        let u16at = |i: usize| u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        let sx = u16at(pos + 4);
        let sy = u16at(pos + 6);
        let sw = u16at(pos + 8);
        let sh = u16at(pos + 10);
        pos += BPP + 8;

        // 子矩形可能越界（服务器 bug/恶意数据）：裁剪到矩形内，不越界写入。
        if sw == 0 || sh == 0 || sx >= width || sy >= height {
            continue;
        }
        let cw = sw.min(width - sx);
        let ch = sh.min(height - sy);
        for row in 0..ch {
            let dst = ((sy + row) * width + sx) * BPP;
            for col in 0..cw {
                let off = dst + col * BPP;
                out[off..off + BPP].copy_from_slice(color);
            }
        }
    }
    Ok(out)
}

// ─── Tight ───────────────────────────────────────────────────────────────

/// Tight BasicCompression 的过滤器。JPEG 子编码不支持，在 client.rs 明确报错。
#[derive(Debug, Clone)]
pub enum TightFilter {
    /// filter-id 0：TPIXEL 原样。
    Copy,
    /// filter-id 2：逐分量梯度预测，解码时反预测。
    Gradient,
    /// filter-id 1：调色板（2..256 色），2 色用 1 bit，其余用 1 byte/像素。
    Palette { colors: Vec<[u8; BPP]> },
}

/// 读取 TPIXEL（恒为 [R, G, B]）并转成 BGRX。
fn read_tpixel(data: &[u8], pos: &mut usize) -> Result<[u8; BPP]> {
    if data.len().saturating_sub(*pos) < TPIXEL_LEN {
        return Err(DomainError::protocol("vnc", "Tight TPIXEL 数据不足"));
    }
    let r = data[*pos];
    let g = data[*pos + 1];
    let b = data[*pos + 2];
    *pos += TPIXEL_LEN;
    Ok([b, g, r, 0])
}

/// FillCompression：一个 TPIXEL 填满整个矩形。
pub fn decode_tight_fill(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
    let mut pos = 0usize;
    let color = read_tpixel(data, &mut pos)?;
    let mut out = vec![
        0u8;
        width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(BPP))
            .ok_or_else(|| DomainError::protocol("vnc", "Tight 矩形尺寸溢出"))?
    ];
    for px in out.chunks_exact_mut(BPP) {
        px.copy_from_slice(&color);
    }
    Ok(out)
}

/// 解码 Tight BasicCompression 过滤后的像素数据（已解压或不足 12 字节时原始），
/// 返回 BGRX 像素。
pub fn decode_tight_pixels(
    data: &[u8],
    width: usize,
    height: usize,
    filter: TightFilter,
) -> Result<Vec<u8>> {
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| DomainError::protocol("vnc", "Tight 矩形尺寸溢出"))?;
    let mut out = vec![
        0u8;
        pixels
            .checked_mul(BPP)
            .ok_or_else(|| DomainError::protocol("vnc", "Tight 矩形尺寸溢出"))?
    ];

    match filter {
        TightFilter::Copy => {
            let need = pixels
                .checked_mul(TPIXEL_LEN)
                .ok_or_else(|| DomainError::protocol("vnc", "Tight 矩形尺寸溢出"))?;
            if data.len() < need {
                return Err(DomainError::protocol("vnc", "Tight CopyFilter 数据不足"));
            }
            let mut pos = 0usize;
            for i in 0..pixels {
                let c = read_tpixel(data, &mut pos)?;
                out[i * BPP..(i + 1) * BPP].copy_from_slice(&c);
            }
        }
        TightFilter::Palette { colors } => {
            if colors.is_empty() || colors.len() > 256 {
                return Err(DomainError::protocol("vnc", "Tight 调色板尺寸非法"));
            }
            if colors.len() <= 2 {
                if colors.len() == 1 {
                    // 单色调色板：Tight 规范下无像素位数据，所有像素直接取唯一颜色。
                    let c = &colors[0];
                    for i in 0..pixels {
                        out[i * BPP..(i + 1) * BPP].copy_from_slice(c);
                    }
                } else {
                    let row_bytes = width.div_ceil(8);
                    let need = row_bytes
                        .checked_mul(height)
                        .ok_or_else(|| DomainError::protocol("vnc", "Tight 矩形尺寸溢出"))?;
                    if data.len() < need {
                        return Err(DomainError::protocol("vnc", "Tight 调色板位数据不足"));
                    }
                    for y in 0..height {
                        for x in 0..width {
                            let byte = data[y * row_bytes + x / 8];
                            let idx = ((byte >> (7 - (x % 8))) & 1) as usize;
                            let c = colors.get(idx).ok_or_else(|| {
                                DomainError::protocol("vnc", "Tight 调色板索引越界")
                            })?;
                            let off = (y * width + x) * BPP;
                            out[off..off + BPP].copy_from_slice(c);
                        }
                    }
                }
            } else {
                if data.len() < pixels {
                    return Err(DomainError::protocol("vnc", "Tight 调色板索引数据不足"));
                }
                for i in 0..pixels {
                    let idx = data[i] as usize;
                    let c = colors.get(idx).ok_or_else(|| {
                        DomainError::protocol("vnc", format!("Tight 调色板索引 {idx} 越界"))
                    })?;
                    out[i * BPP..(i + 1) * BPP].copy_from_slice(c);
                }
            }
        }
        TightFilter::Gradient => {
            let need = pixels
                .checked_mul(TPIXEL_LEN)
                .ok_or_else(|| DomainError::protocol("vnc", "Tight 矩形尺寸溢出"))?;
            if data.len() < need {
                return Err(DomainError::protocol(
                    "vnc",
                    "Tight GradientFilter 数据不足",
                ));
            }
            let row_len = width
                .checked_mul(TPIXEL_LEN)
                .ok_or_else(|| DomainError::protocol("vnc", "Tight 矩形尺寸溢出"))?;
            let mut prev_row = vec![0u8; row_len];
            let mut this_row = vec![0u8; row_len];
            // 上一像素的重建 RGB（每行的 x=0 会重新赋值）。
            let mut prev_pixel = [0u8; TPIXEL_LEN];
            for y in 0..height {
                for x in 0..width {
                    let src = (y * width + x) * TPIXEL_LEN;
                    if x == 0 {
                        for c in 0..TPIXEL_LEN {
                            prev_pixel[c] = data[src + c].wrapping_add(prev_row[c]);
                            this_row[c] = prev_pixel[c];
                        }
                    } else {
                        for c in 0..TPIXEL_LEN {
                            let est = prev_row[x * TPIXEL_LEN + c] as i32 + prev_pixel[c] as i32
                                - prev_row[(x - 1) * TPIXEL_LEN + c] as i32;
                            let est = est.clamp(0, 255) as u8;
                            prev_pixel[c] = data[src + c].wrapping_add(est);
                            this_row[x * TPIXEL_LEN + c] = prev_pixel[c];
                        }
                    }
                    let off = (y * width + x) * BPP;
                    out[off] = prev_pixel[2];
                    out[off + 1] = prev_pixel[1];
                    out[off + 2] = prev_pixel[0];
                    out[off + 3] = 0;
                }
                prev_row.copy_from_slice(&this_row);
            }
        }
    }
    Ok(out)
}

/// 从 JPEG 字节流解析 SOF 段的 (宽, 高)，不解码像素。
///
/// 先解析尺寸再解码，避免恶意 JPEG 用超大分辨率消耗解码内存；同时确保
/// 服务器实际发送的 JPEG 尺寸与 RFB 矩形声明的尺寸完全一致。
fn jpeg_sof_dimensions(jpeg: &[u8]) -> std::result::Result<(usize, usize), String> {
    if jpeg.len() < 2 || jpeg[0] != 0xff || jpeg[1] != 0xd8 {
        return Err("缺少 JPEG SOI 头".to_string());
    }
    let mut pos = 2usize;
    while pos < jpeg.len() {
        if jpeg[pos] != 0xff {
            return Err(format!("JPEG 段标记非法（偏移 {pos}）"));
        }
        while pos < jpeg.len() && jpeg[pos] == 0xff {
            pos += 1;
        }
        if pos >= jpeg.len() {
            break;
        }
        let marker = jpeg[pos];
        pos += 1;
        match marker {
            0xd8 | 0x01 | 0xd0..=0xd7 => continue,
            0xd9 => break,
            _ => {}
        }
        // SOS 在 SOF 前出现：没有尺寸信息。
        if marker == 0xda {
            break;
        }
        if pos + 2 > jpeg.len() {
            return Err("JPEG 段长度截断".to_string());
        }
        let seg_len = u16::from_be_bytes([jpeg[pos], jpeg[pos + 1]]) as usize;
        if seg_len < 2 {
            return Err("JPEG 段长度非法".to_string());
        }
        let payload_start = pos + 2;
        let payload_end = pos
            .checked_add(seg_len)
            .ok_or_else(|| "JPEG 段长度溢出".to_string())?;
        if payload_end > jpeg.len() {
            return Err("JPEG 段数据截断".to_string());
        }
        let is_sof = matches!(
            marker,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
        );
        if is_sof {
            if seg_len < 7 {
                return Err("JPEG SOF 段过短".to_string());
            }
            let jh = u16::from_be_bytes([jpeg[payload_start + 1], jpeg[payload_start + 2]])
                as usize;
            let jw = u16::from_be_bytes([jpeg[payload_start + 3], jpeg[payload_start + 4]])
                as usize;
            if jw == 0 || jh == 0 {
                return Err("JPEG 尺寸为 0".to_string());
            }
            return Ok((jw, jh));
        }
        pos = payload_end;
    }
    Err("JPEG 缺少 SOF 尺寸段".to_string())
}

/// Tight JpegCompression（subencoding 9）：JPEG 压缩数据 → BGRX 像素。
///
/// JPEG 由 zune-jpeg（SIMD）解成 RGB24；与 TPIXEL 一样是 `[R,G,B]` 顺序，
/// 因此写出帧缓冲时交换 R/B 得到 `[B,G,R,X]`。
/// JPEG 不经过任何一条 tight zlib 流，也不使用过滤器。
pub fn decode_tight_jpeg(jpeg: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    // JPEG 解码前的硬上限：防止伪造的 HEADER 触发巨额像素分配/解码。
    const MAX_TIGHT_JPEG_PIXELS: usize = 16 * 1024 * 1024;
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| DomainError::protocol("vnc", "Tight JPEG 矩形尺寸溢出"))?;
    if pixels > MAX_TIGHT_JPEG_PIXELS {
        return Err(DomainError::protocol(
            "vnc",
            format!("Tight JPEG 矩形 {width}x{height} 超过像素上限 {MAX_TIGHT_JPEG_PIXELS}"),
        ));
    }
    // 先解析 SOF 尺寸并要求与矩形完全相等，再进入解码器。
    let (jw, jh) = jpeg_sof_dimensions(jpeg)
        .map_err(|e| DomainError::protocol("vnc", format!("Tight JPEG 解码失败: {e}")))?;
    if jw != width || jh != height {
        return Err(DomainError::protocol(
            "vnc",
            format!("Tight JPEG 尺寸 {jw}x{jh} 与矩形 {width}x{height} 不一致"),
        ));
    }
    // JpegDecoder 的 reader 需要 Read + Seek：用 Cursor 包一层零拷贝切片。
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(jpeg));
    let rgb = decoder
        .decode()
        .map_err(|e| DomainError::protocol("vnc", format!("Tight JPEG 解码失败: {e}")))?;
    let info = decoder
        .info()
        .ok_or_else(|| DomainError::protocol("vnc", format!("Tight JPEG 解码失败: 缺少图像头信息")))?;
    // 默认输出 colorspace 为 RGB（3 字节/像素）；其他格式按长度拒绝，避免错位读取。
    let dw = info.width as usize;
    let dh = info.height as usize;
    if dw != width || dh != height {
        return Err(DomainError::protocol(
            "vnc",
            format!("Tight JPEG 解码尺寸 {dw}x{dh} 与矩形 {width}x{height} 不一致"),
        ));
    }
    let stride = jw
        .checked_mul(3)
        .ok_or_else(|| DomainError::protocol("vnc", "Tight JPEG 行跨距溢出"))?;
    let needed = stride
        .checked_mul(jh)
        .ok_or_else(|| DomainError::protocol("vnc", "Tight JPEG 尺寸溢出"))?;
    if rgb.len() < needed {
        return Err(DomainError::protocol(
            "vnc",
            format!(
                "Tight JPEG 解码输出 {} 字节，少于 {jw}x{jh} RGB24 所需的 {needed} 字节",
                rgb.len()
            ),
        ));
    }
    let mut out = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(BPP))
        .map(|n| vec![0u8; n])
        .ok_or_else(|| DomainError::protocol("vnc", "Tight JPEG 矩形尺寸溢出"))?;
    // 行级转换：RGB24 → BGRX，避免逐像素重复算行偏移。
    for y in 0..height {
        let src_row = &rgb[y * stride..y * stride + width * 3];
        let dst_row = &mut out[y * width * BPP..(y + 1) * width * BPP];
        for (s, d) in src_row.chunks_exact(3).zip(dst_row.chunks_exact_mut(BPP)) {
            d[0] = s[2]; // B <- R
            d[1] = s[1];
            d[2] = s[0]; // R <- B
            d[3] = 0;
        }
    }
    Ok(out)
}

/// Tight BasicCompression 在过滤后、压缩前的数据大小；< 12 时服务器直接发送原数据。
pub fn tight_data_size(width: usize, height: usize, palette_colors: Option<usize>) -> usize {
    let row = match palette_colors {
        Some(n) if n <= 2 => width.div_ceil(8),
        Some(_) => width,
        None => width.saturating_mul(TPIXEL_LEN),
    };
    row.saturating_mul(height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    /// 用 zlib 压缩两段数据（各自以 Z_SYNC_FLUSH 结束），模拟 RFB 服务器。
    fn two_sync_chunks(a: &[u8], b: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut comp = Compress::new(Compression::default(), true);
        // compress_vec 只写入 Vec 的剩余容量，不自动扩容。
        let mut out_a = Vec::with_capacity(64);
        let mut out_b = Vec::with_capacity(64);
        comp.compress_vec(a, &mut out_a, FlushCompress::Sync)
            .unwrap();
        comp.compress_vec(b, &mut out_b, FlushCompress::Sync)
            .unwrap();
        (out_a, out_b)
    }

    #[test]
    fn zlib_stream_survives_multiple_rectangles() {
        let (a, b) = two_sync_chunks(b"hello", b"world!!");
        let mut stream = ZlibStream::new();
        assert_eq!(stream.inflate_chunk(&a, 1 << 20).unwrap(), b"hello");
        assert_eq!(stream.inflate_chunk(&b, 1 << 20).unwrap(), b"world!!");
    }

    #[test]
    fn zlib_stream_reset_starts_new_zlib_header() {
        let mut comp = Compress::new(Compression::default(), true);
        let mut a = Vec::with_capacity(64);
        comp.compress_vec(b"first", &mut a, FlushCompress::Finish)
            .unwrap();
        let mut comp2 = Compress::new(Compression::default(), true);
        let mut b = Vec::with_capacity(64);
        comp2
            .compress_vec(b"second", &mut b, FlushCompress::Finish)
            .unwrap();
        let mut stream = ZlibStream::new();
        assert_eq!(stream.inflate_chunk(&a, 1 << 20).unwrap(), b"first");
        stream.reset();
        assert_eq!(stream.inflate_chunk(&b, 1 << 20).unwrap(), b"second");
    }

    /// 压缩炸弹：几 KB 的压缩数据能膨胀到几 MB，解压上限必须在小内存处报错。
    #[test]
    fn inflate_rejects_output_beyond_limit() {
        let input = vec![0u8; 4 * 1024 * 1024];
        let mut comp = Compress::new(Compression::default(), true);
        let mut compressed = Vec::with_capacity(64 * 1024);
        comp.compress_vec(&input, &mut compressed, FlushCompress::Sync)
            .unwrap();
        assert!(
            compressed.len() < 64 * 1024,
            "4 MiB 零数据应压缩到很小: {}",
            compressed.len()
        );

        let mut stream = ZlibStream::new();
        let err = stream.inflate_chunk(&compressed, 1024).unwrap_err();
        assert!(err.to_string().contains("上限"), "{err}");

        // 上限足够时同一份数据可以完整解出。
        let mut stream = ZlibStream::new();
        let out = stream.inflate_chunk(&compressed, input.len()).unwrap();
        assert_eq!(out.len(), input.len());
        assert!(out.iter().all(|b| *b == 0));
    }

    /// 尺寸乘法必须走 checked：超大 w×h 应返回错误而不是溢出 panic / 巨额分配。
    #[test]
    fn oversized_dimensions_are_rejected_without_panic() {
        let huge = usize::MAX / 2;
        // pixels = 2 × huge 不溢出，但 pixels × 4 溢出。
        assert!(decode_rre(&[0u8; 6], 2, huge).is_err());
        // Tight：像素数据长度与输出缓冲都要检查。
        assert!(decode_tight_pixels(&[], 2, huge, TightFilter::Copy).is_err());
        assert!(decode_tight_pixels(
            &[],
            2,
            huge,
            TightFilter::Palette {
                colors: vec![[0, 0, 0, 0], [1, 1, 1, 0], [2, 2, 2, 0]]
            }
        )
        .is_err());
        // 行跨距 × 高度用饱和乘法，不得溢出回绕。
        assert_eq!(tight_data_size(usize::MAX, 2, None), usize::MAX);
    }

    #[test]
    fn zrle_solid_tile() {
        // subencoding=1（单色）+ CPIXEL [B=0,G=0,R=255] → 红色。
        let data = [1u8, 0, 0, 255];
        let px = decode_zrle_tiles(&data, 2, 2).unwrap();
        assert_eq!(px.len(), 16);
        assert_eq!(&px[0..4], &[0, 0, 255, 0]);
        assert_eq!(&px[12..16], &[0, 0, 255, 0]);
    }

    #[test]
    fn zrle_raw_tile() {
        // subencoding=0：4 个 CPIXEL，依次为红/绿/蓝/白。
        let data = [
            0u8, 0, 0, 255, // 红
            0, 255, 0, // 绿
            255, 0, 0, // 蓝
            255, 255, 255, // 白
        ];
        let px = decode_zrle_tiles(&data, 2, 2).unwrap();
        assert_eq!(&px[0..4], &[0, 0, 255, 0]);
        assert_eq!(&px[4..8], &[0, 255, 0, 0]);
        assert_eq!(&px[8..12], &[255, 0, 0, 0]);
        assert_eq!(&px[12..16], &[255, 255, 255, 0]);
    }

    #[test]
    fn zrle_packed_palette_tile() {
        // subencoding=2：2 色调色板 [红, 绿]；每行 1 bit/像素、按字节对齐，
        // 两行都填索引 1,0（MSB 优先）→ 两个 0b10_000000。
        let data = [2u8, 0, 0, 255, 0, 255, 0, 0b1000_0000, 0b1000_0000];
        let px = decode_zrle_tiles(&data, 2, 2).unwrap();
        assert_eq!(&px[0..4], &[0, 255, 0, 0]);
        assert_eq!(&px[4..8], &[0, 0, 255, 0]);
        assert_eq!(&px[8..12], &[0, 255, 0, 0]);
        assert_eq!(&px[12..16], &[0, 0, 255, 0]);
    }

    #[test]
    fn zrle_plain_rle_and_palette_rle() {
        // subencoding=128：CPIXEL 红 + 行程 [3] → 长度 4。
        let plain = [128u8, 0, 0, 255, 3];
        let px = decode_zrle_tiles(&plain, 2, 2).unwrap();
        assert_eq!(&px[0..4], &[0, 0, 255, 0]);
        assert_eq!(&px[12..16], &[0, 0, 255, 0]);

        // subencoding=130：2 色 [红,绿]；0x80+[1] → 2 红，0x01 → 1 绿，0x81+[0] → 1 绿。
        let palette_rle = [
            130u8, 0, 0, 255, /* red */ 0, 255, 0, /* green */ 0x80, 1, 0x01, 0x81, 0,
        ];
        let px = decode_zrle_tiles(&palette_rle, 2, 2).unwrap();
        assert_eq!(&px[0..4], &[0, 0, 255, 0]);
        assert_eq!(&px[4..8], &[0, 0, 255, 0]);
        assert_eq!(&px[8..12], &[0, 255, 0, 0]);
        assert_eq!(&px[12..16], &[0, 255, 0, 0]);
    }

    #[test]
    fn zrle_rejects_bad_palette_index() {
        // 3 色（2 bit/像素）调色板，打包索引 3 越界。
        let data = [
            3u8,
            0,
            0,
            255,
            0,
            255,
            0,
            255,
            0,
            0,           // 3 个 CPIXEL
            0b1100_0000, // 索引 3
        ];
        assert!(decode_zrle_tiles(&data, 2, 1).is_err());
    }

    #[test]
    fn zrle_parallel_bands_match_expected_fill() {
        // 256×128 = 128 KiB，正好达到并行阈值；8 个 64×64 tile 全为纯色。
        let (w, h) = (256usize, 128usize);
        let mut data = Vec::new();
        for i in 0..((w / 64) * (h / 64)) {
            // subencoding=1（纯色）+ CPIXEL [B=i, G=0, R=0]。
            data.extend_from_slice(&[1, i as u8, 0, 0]);
        }
        let px = decode_zrle_tiles(&data, w, h).unwrap();
        assert_eq!(px.len(), w * h * 4);
        assert_eq!(&px[0..4], &[0, 0, 0, 0], "第 0 个 tile 纯色 B=0");
        assert_eq!(&px[64 * 4..64 * 4 + 4], &[1, 0, 0, 0], "第 1 个 tile B=1");
        // 第 2 条 tile 行带（y=64）的第一个 tile 序号是 4。
        let off = 64 * w * 4;
        assert_eq!(&px[off..off + 4], &[4, 0, 0, 0]);
        // 截断数据必须报错，而不是静默输出半帧。
        assert!(decode_zrle_tiles(&data[..data.len() - 2], w, h).is_err());
    }

    #[test]
    fn rre_background_and_subrects() {
        // 4x2，背景蓝，2 个子矩形：红 1x1 @(1,0)、绿 4x4 @(3,1)（第二个越界被裁剪）。
        let mut data = Vec::new();
        data.extend_from_slice(&[255, 0, 0, 0]); // BGRX 蓝
        data.extend_from_slice(&2u16.to_be_bytes());
        data.extend_from_slice(&[0, 0, 255, 0]); // 红
        for v in [1u16, 0, 1, 1] {
            data.extend_from_slice(&v.to_be_bytes());
        }
        data.extend_from_slice(&[0, 255, 0, 0]); // 绿
        for v in [3u16, 1, 4, 4] {
            data.extend_from_slice(&v.to_be_bytes());
        }
        let px = decode_rre(&data, 4, 2).unwrap();
        assert_eq!(px.len(), 4 * 2 * 4);
        assert_eq!(&px[0..4], &[255, 0, 0, 0], "背景蓝");
        assert_eq!(&px[4..8], &[0, 0, 255, 0], "子矩形红");
        assert_eq!(&px[8..12], &[255, 0, 0, 0], "未被覆盖处仍是背景");
        assert_eq!(&px[16..20], &[255, 0, 0, 0], "第二行左侧仍是背景");
        assert_eq!(&px[28..32], &[0, 255, 0, 0], "越界子矩形只写裁剪后的 1x1");
        // 截断与空数据必须明确报错。
        assert!(decode_rre(&data[..5], 4, 2).is_err());
        assert!(decode_rre(&data[..data.len() - 3], 4, 2).is_err());
    }

    #[test]
    fn tight_fill_and_copy_filter() {
        let fill = [255u8, 0, 0]; // TPIXEL 红
        let px = decode_tight_fill(&fill, 2, 1).unwrap();
        assert_eq!(&px[0..4], &[0, 0, 255, 0]);
        assert_eq!(&px[4..8], &[0, 0, 255, 0]);

        let copy = [255u8, 0, 0, 0, 255, 0]; // 红, 绿
        let px = decode_tight_pixels(&copy, 2, 1, TightFilter::Copy).unwrap();
        assert_eq!(&px[0..4], &[0, 0, 255, 0]);
        assert_eq!(&px[4..8], &[0, 255, 0, 0]);
    }

    #[test]
    fn tight_palette_filter() {
        // 2 色：TPIXEL 红/绿，1 bit/像素，MSB 优先。
        let colors = vec![[0, 0, 255, 0], [0, 255, 0, 0]];
        let px =
            decode_tight_pixels(&[0b0100_0000], 2, 1, TightFilter::Palette { colors }).unwrap();
        assert_eq!(&px[0..4], &[0, 0, 255, 0]);
        assert_eq!(&px[4..8], &[0, 255, 0, 0]);
        assert_eq!(tight_data_size(2, 1, Some(2)), 1);
        assert_eq!(tight_data_size(2, 1, None), 6);
    }

    #[test]
    fn tight_palette_single_color_does_not_panic() {
        // 回归：1 色调色板旧实现走 2 色位图分支，索引 1 会 colors[1] 越界 panic。
        let colors = vec![[0, 0, 255, 0]];
        let px = decode_tight_pixels(&[], 3, 2, TightFilter::Palette { colors }).unwrap();
        assert_eq!(px.len(), 3 * 2 * 4);
        for chunk in px.chunks_exact(4) {
            assert_eq!(chunk, &[0, 0, 255, 0]);
        }
        // 即使多给了 bit 数据也不应越界 panic，仍按单色填充。
        let colors = vec![[0, 255, 0, 0]];
        let px = decode_tight_pixels(&[0xff, 0xff], 2, 2, TightFilter::Palette { colors }).unwrap();
        assert!(px.chunks_exact(4).all(|c| c == [0, 255, 0, 0]));
    }

    #[test]
    fn tight_gradient_filter() {
        // 第 0 像素增量 R=255 → 红；第 1 像素增量 0，预测仍为 255 → 还是红。
        let data = [255u8, 0, 0, 0, 0, 0];
        let px = decode_tight_pixels(&data, 2, 1, TightFilter::Gradient).unwrap();
        assert_eq!(&px[0..4], &[0, 0, 255, 0]);
        assert_eq!(&px[4..8], &[0, 0, 255, 0]);
    }

    /// 测试内嵌 fixture 用的极简 base64 解码器（避免为测试引入额外依赖）。
    fn b64_decode(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let (mut acc, mut bits) = (0u32, 0u32);
        for ch in s.bytes() {
            let v = match ch {
                b'A'..=b'Z' => ch - b'A',
                b'a'..=b'z' => ch - b'a' + 26,
                b'0'..=b'9' => ch - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => break,
                _ => continue,
            } as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1u32 << bits) - 1;
            }
        }
        out
    }

    #[test]
    fn tight_jpeg_decodes_rgb_to_bgrx() {
        // Pillow 生成的 1x1 纯红 JPEG（quality=95, subsampling=0）。
        const RED_1X1_JPEG: &str = "\
/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAIBAQEBAQIBAQECAgICAgQDAgICAgUEBAMEBgUGBgYFBgYGBwkIBgcJBwYGCAsICQoKCgoKBggLDAsKDAkKCgr/2wBDAQICAgICAgUDAwUKBwYHCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgr/wAARCAABAAEDAREAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD4vr+Uz/fw/9k=";
        let jpeg = b64_decode(RED_1X1_JPEG);
        assert_eq!(jpeg.len(), 632);
        assert_eq!(&jpeg[..2], &[0xff, 0xd8], "JPEG SOI 标记");
        // JPEG 解码结果 RGB [~255,0,0] → 帧缓冲 BGRX [~0,0,~255,0]。
        // JPEG 是有损压缩，红通道可能是 254 而不是 255，因此用容差断言。
        let px = decode_tight_jpeg(&jpeg, 1, 1).unwrap();
        assert_eq!(px.len(), 4);
        assert!(px[2] >= 250, "红通道应接近 255: {px:?}");
        assert!(px[0] <= 5 && px[1] <= 5, "绿/蓝通道应接近 0: {px:?}");
        assert_eq!(px[3], 0);
        // 尺寸不匹配与截断数据必须明确报错。
        assert!(decode_tight_jpeg(&jpeg, 2, 1).is_err());
        assert!(decode_tight_jpeg(&[0xff, 0xd8], 1, 1).is_err());
        assert_eq!(jpeg_sof_dimensions(&jpeg).unwrap(), (1, 1));

        // 伪造 SOF 声明 3x2：必须在解码前按尺寸不匹配拒绝。
        let fake_sof = [
            0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x02, 0x00, 0x03, 0x01, 0x01,
            0x11, 0x00, 0xff, 0xd9,
        ];
        assert_eq!(jpeg_sof_dimensions(&fake_sof).unwrap(), (3, 2));
        let err = decode_tight_jpeg(&fake_sof, 1, 1).unwrap_err().to_string();
        assert!(err.contains("不一致"), "{err}");
        // 超大矩形在解析 JPEG 前就被像素上限拦截。
        assert!(decode_tight_jpeg(&fake_sof, 100_000, 100_000).is_err());
    }

    #[test]
    fn zrle_palette_8bit_indices_do_not_overflow() {
        // 17 色 → bits=8；旧实现 `1u8 << 8` 会 panic/溢出。
        let mut data = vec![17u8]; // mode: 非 RLE，palette=17
        for i in 0..17u8 {
            data.extend_from_slice(&[i, 0, 0]); // CPIXEL [B=i, G=0, R=0]
        }
        data.extend_from_slice(&[16, 5]); // 2x1 像素索引
        let px = decode_zrle_tiles(&data, 2, 1).unwrap();
        assert_eq!(&px[0..4], &[16, 0, 0, 0]);
        assert_eq!(&px[4..8], &[5, 0, 0, 0]);
    }
}
