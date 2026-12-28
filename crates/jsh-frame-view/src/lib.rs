//! Native RDP/VNC frame surface for JokerShell.
//!
//! This crate is deliberately UI-framework free. It consumes the binary `JGF1`
//! packets produced by the existing JokerShell graphics pipeline and maintains
//! a top-down RGBA8 framebuffer. The Slint frontend can upload the returned
//! dirty rectangles into an image/bitmap or copy the whole buffer after a
//! layout change.
//!
//! The important difference from a naive "queue every rect" implementation is
//! that pending updates are never silently discarded. If too many rectangles
//! are pending we collapse them into one bounding rectangle (and, if needed,
//! request a full frame from the remote peer).

/// Length of the fixed JGF1 header in bytes.
pub const HEADER_LEN: usize = 40;
pub const MAGIC: &[u8; 4] = b"JGF1";
pub const VERSION: u16 = 1;
pub const KIND_RECT_RGBA: u16 = 0;
pub const FORMAT_RGBA8: u16 = 0;
pub const FLAG_FULL_REFRESH: u16 = 0x0001;

/// Maximum number of individually tracked dirty rectangles before they are
/// coalesced. Coalescing never drops pixels from the framebuffer; it only
/// enlarges the area the UI uploads next frame.
pub const MAX_DIRTY_RECTS: usize = 64;

/// Upper bound for a single RGBA8 framebuffer (8192 × 8192 = 256 MiB).
/// Matches the RDP DisplayControl resolution limit while preventing a corrupt
/// or malicious JGF1 header from forcing an unbounded allocation.
pub const MAX_FRAMEBUFFER_PIXELS: usize = 8192 * 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: u16,
    pub top: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const fn new(left: u16, top: u16, width: u16, height: u16) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub fn right(&self) -> u32 {
        self.left as u32 + self.width as u32
    }

    pub fn bottom(&self) -> u32 {
        self.top as u32 + self.height as u32
    }

    pub fn union(&self, other: &Rect) -> Rect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        let left = self.left.min(other.left);
        let top = self.top.min(other.top);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Rect::new(
            left,
            top,
            (right - left as u32).min(u16::MAX as u32) as u16,
            (bottom - top as u32).min(u16::MAX as u32) as u16,
        )
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && (self.left as u32) < other.right()
            && (other.left as u32) < self.right()
            && (self.top as u32) < other.bottom()
            && (other.top as u32) < self.bottom()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub sid: u32,
    pub seq: u32,
    pub rect: Rect,
    pub fb_width: u16,
    pub fb_height: u16,
    pub stride: u32,
    pub format: u16,
    pub flags: u16,
    pub at_ms_lo: u32,
}

impl FrameHeader {
    pub fn full_refresh(&self) -> bool {
        self.flags & FLAG_FULL_REFRESH != 0
    }
}

/// A validated, borrowed JGF1 packet.
#[derive(Debug, Clone, Copy)]
pub struct ParsedFrame<'a> {
    pub header: FrameHeader,
    /// Tightly packed RGBA rows (`rect.width * 4` bytes per row).
    pub pixels: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    TooShort {
        len: usize,
    },
    BadMagic,
    UnsupportedVersion(u16),
    UnsupportedKind(u16),
    UnsupportedFormat(u16),
    StrideTooSmall {
        stride: u32,
        width: u16,
    },
    PayloadLengthMismatch {
        expected: usize,
        actual: usize,
    },
    RectOutsideFramebuffer {
        rect: Rect,
        fb_width: u16,
        fb_height: u16,
    },
    FramebufferTooLarge {
        width: u16,
        height: u16,
    },
    EmptyFramebuffer,
    EmptyRect,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::TooShort { len } => {
                write!(f, "frame packet too short: {len} < {HEADER_LEN}")
            }
            FrameError::BadMagic => write!(f, "bad JGF1 magic"),
            FrameError::UnsupportedVersion(v) => write!(f, "unsupported frame version {v}"),
            FrameError::UnsupportedKind(v) => write!(f, "unsupported frame kind {v}"),
            FrameError::UnsupportedFormat(v) => write!(f, "unsupported pixel format {v}"),
            FrameError::StrideTooSmall { stride, width } => {
                write!(
                    f,
                    "stride {stride} smaller than row bytes {}",
                    *width as u32 * 4
                )
            }
            FrameError::PayloadLengthMismatch { expected, actual } => {
                write!(
                    f,
                    "pixel payload mismatch: expected {expected}, got {actual}"
                )
            }
            FrameError::RectOutsideFramebuffer {
                rect,
                fb_width,
                fb_height,
            } => write!(
                f,
                "rect {:?} outside {}x{} framebuffer",
                rect, fb_width, fb_height
            ),
            FrameError::FramebufferTooLarge { width, height } => {
                write!(
                    f,
                    "framebuffer {width}x{height} exceeds the {} pixel limit",
                    MAX_FRAMEBUFFER_PIXELS
                )
            }
            FrameError::EmptyFramebuffer => write!(f, "framebuffer has zero size"),
            FrameError::EmptyRect => write!(f, "rect has zero width or height"),
        }
    }
}

impl std::error::Error for FrameError {}

fn u16_at(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn u32_at(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

/// Parse and validate a binary JGF1 packet. Mirrors `parseGfxFrame` in the
/// Tauri frontend and adds framebuffer bounds checks needed by a CPU surface.
pub fn parse_packet(buf: &[u8]) -> Result<ParsedFrame<'_>, FrameError> {
    if buf.len() < HEADER_LEN {
        return Err(FrameError::TooShort { len: buf.len() });
    }
    if &buf[0..4] != MAGIC {
        return Err(FrameError::BadMagic);
    }
    let version = u16_at(buf, 4);
    if version != VERSION {
        return Err(FrameError::UnsupportedVersion(version));
    }
    let kind = u16_at(buf, 6);
    if kind != KIND_RECT_RGBA {
        return Err(FrameError::UnsupportedKind(kind));
    }
    let format = u16_at(buf, 32);
    if format != FORMAT_RGBA8 {
        return Err(FrameError::UnsupportedFormat(format));
    }
    let header = FrameHeader {
        sid: u32_at(buf, 8),
        seq: u32_at(buf, 12),
        rect: Rect::new(
            u16_at(buf, 16),
            u16_at(buf, 18),
            u16_at(buf, 20),
            u16_at(buf, 22),
        ),
        fb_width: u16_at(buf, 24),
        fb_height: u16_at(buf, 26),
        stride: u32_at(buf, 28),
        format,
        flags: u16_at(buf, 34),
        at_ms_lo: u32_at(buf, 36),
    };
    if header.fb_width == 0 || header.fb_height == 0 {
        return Err(FrameError::EmptyFramebuffer);
    }
    if u64::from(header.fb_width) * u64::from(header.fb_height) > MAX_FRAMEBUFFER_PIXELS as u64 {
        return Err(FrameError::FramebufferTooLarge {
            width: header.fb_width,
            height: header.fb_height,
        });
    }
    if header.rect.is_empty() {
        return Err(FrameError::EmptyRect);
    }
    let row_bytes = header.rect.width as u32 * 4;
    if header.stride < row_bytes {
        return Err(FrameError::StrideTooSmall {
            stride: header.stride,
            width: header.rect.width,
        });
    }
    // Validate bounds before any framebuffer allocation/copy. u32 arithmetic
    // avoids u16 overflow for rects touching the right/bottom edge.
    if header.rect.right() > header.fb_width as u32
        || header.rect.bottom() > header.fb_height as u32
    {
        return Err(FrameError::RectOutsideFramebuffer {
            rect: header.rect,
            fb_width: header.fb_width,
            fb_height: header.fb_height,
        });
    }
    let expected = header.stride as usize * header.rect.height as usize;
    let payload = &buf[HEADER_LEN..];
    if payload.len() != expected {
        return Err(FrameError::PayloadLengthMismatch {
            expected,
            actual: payload.len(),
        });
    }
    Ok(ParsedFrame {
        header,
        pixels: payload,
    })
}

/// Encode a JGF1 packet (useful for unit tests, replay and fake servers).
#[allow(clippy::too_many_arguments)]
pub fn encode_packet(
    sid: u32,
    seq: u32,
    rect: Rect,
    fb_width: u16,
    fb_height: u16,
    stride: u32,
    pixels: &[u8],
    flags: u16,
    at_ms_lo: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + pixels.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&KIND_RECT_RGBA.to_le_bytes());
    out.extend_from_slice(&sid.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&rect.left.to_le_bytes());
    out.extend_from_slice(&rect.top.to_le_bytes());
    out.extend_from_slice(&rect.width.to_le_bytes());
    out.extend_from_slice(&rect.height.to_le_bytes());
    out.extend_from_slice(&fb_width.to_le_bytes());
    out.extend_from_slice(&fb_height.to_le_bytes());
    out.extend_from_slice(&stride.to_le_bytes());
    out.extend_from_slice(&FORMAT_RGBA8.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&at_ms_lo.to_le_bytes());
    out.extend_from_slice(pixels);
    out
}

/// Result of applying one packet to the CPU framebuffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Bounding rectangle changed since the previous flush/drain. `None` means
    /// the UI does not need to upload anything (e.g. duplicate/empty update).
    pub dirty: Option<Rect>,
    /// True when the peer should be asked for a complete frame (sequence gap
    /// or resolved queue overflow).
    pub request_full_frame: bool,
    /// True when the framebuffer dimensions changed.
    pub resized: bool,
}

/// CPU-side RGBA8 frame surface with bounded dirty tracking.
#[derive(Debug, Default)]
pub struct FrameSurface {
    width: u16,
    height: u16,
    pixels: Vec<u8>,
    sid: u32,
    last_seq: Option<u32>,
    dirty: Vec<Rect>,
    coalesced: bool,
    need_full_frame: bool,
}

impl FrameSurface {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    pub fn session_id(&self) -> u32 {
        self.sid
    }

    /// Top-down, tightly packed RGBA8 framebuffer.
    pub fn rgba(&self) -> &[u8] {
        &self.pixels
    }

    /// Drop the current image (for example when the view is hidden). Keeps
    /// sequence tracking so re-showing still notices missed packets and asks
    /// for a full frame instead of displaying a partial image.
    pub fn release_image(&mut self) {
        self.pixels.clear();
        self.width = 0;
        self.height = 0;
        self.dirty.clear();
        self.coalesced = false;
        self.need_full_frame = true;
    }

    /// True when the next packet for `sid` should be preceded by a full-frame
    /// request from the caller.
    pub fn needs_full_frame(&self, sid: u32) -> bool {
        self.need_full_frame
            || self.width == 0
            || self.height == 0
            || self.pixels.is_empty()
            || (self.sid != sid && !self.pixels.is_empty())
    }

    /// Parse and apply a JGF1 packet. Invalid packets change no state and are
    /// reported to the caller, which should request a full frame.
    pub fn apply_packet(&mut self, packet: &[u8]) -> Result<ApplyOutcome, FrameError> {
        let parsed = parse_packet(packet)?;
        Ok(self.apply_parsed(&parsed))
    }

    pub fn apply_parsed(&mut self, frame: &ParsedFrame<'_>) -> ApplyOutcome {
        let h = &frame.header;
        let mut resized = false;
        let mut request_full_frame = false;

        // A packet for another session cannot be drawn on this surface.
        if self.sid != h.sid && !self.pixels.is_empty() {
            // Treat it like a layout reset; the caller will request a full
            // frame for the new session.
            self.sid = h.sid;
            self.last_seq = None;
            self.width = 0;
            self.height = 0;
            self.pixels.clear();
            self.dirty.clear();
            self.coalesced = false;
            resized = true;
            request_full_frame = true;
        } else {
            self.sid = h.sid;
        }

        if self.width != h.fb_width || self.height != h.fb_height {
            self.width = h.fb_width;
            self.height = h.fb_height;
            self.pixels = vec![0u8; self.width as usize * self.height as usize * 4];
            self.dirty.clear();
            self.coalesced = false;
            resized = true;
            // Dimensions changed: old queued coordinates are meaningless.
            // Any packet after a resize still paints its rectangle, but the
            // rest is unknown until the peer sends a full refresh.
            request_full_frame = true;
        }

        if let Some(last) = self.last_seq {
            let expected = last.wrapping_add(1);
            if h.seq != expected && h.seq != last {
                request_full_frame = true;
            }
        } else if h.seq != 0 && self.pixels.iter().all(|b| *b == 0) {
            // Starting mid-stream without frame 0 means earlier pixels may be
            // missing.
            request_full_frame = true;
        }
        self.last_seq = Some(h.seq);

        if h.full_refresh() {
            // Full refresh explicitly covers the old texture; clear pending
            // rects so stale content is not uploaded over the new image.
            self.dirty.clear();
            self.coalesced = false;
            self.pixels.fill(0);
        }

        self.blit(frame);
        let rect = h.rect;
        if self.coalesced {
            // Once collapsed, keep growing the single bounding rect so later
            // updates outside the previous bounds are still uploaded.
            if let Some(first) = self.dirty.first_mut() {
                *first = first.union(&rect);
            }
        } else {
            self.dirty.push(rect);
            if self.dirty.len() > MAX_DIRTY_RECTS {
                self.coalesce_dirty();
                // Collapsing a large number of rects into one bounding box is
                // safe, but requesting a full frame reduces bandwidth jitter.
                request_full_frame = true;
            }
        }

        if request_full_frame {
            self.need_full_frame = true;
        }

        ApplyOutcome {
            dirty: Some(rect),
            request_full_frame,
            resized,
        }
    }

    fn blit(&mut self, frame: &ParsedFrame<'_>) {
        let h = &frame.header;
        let left = h.rect.left as usize;
        let top = h.rect.top as usize;
        let width = h.rect.width as usize;
        let height = h.rect.height as usize;
        let fb_width = self.width as usize;
        let stride = h.stride as usize;
        let row_bytes = width * 4;
        for row in 0..height {
            let src_start = row * stride;
            let dst_start = ((top + row) * fb_width + left) * 4;
            self.pixels[dst_start..dst_start + row_bytes]
                .copy_from_slice(&frame.pixels[src_start..src_start + row_bytes]);
        }
    }

    fn coalesce_dirty(&mut self) {
        let mut iter = self.dirty.drain(..);
        let Some(mut merged) = iter.next() else {
            return;
        };
        for rect in iter {
            merged = merged.union(&rect);
        }
        self.dirty.push(merged);
        self.coalesced = true;
    }

    /// Return and clear pending dirty rectangles. If the queue was coalesced
    /// the result is one bounding rectangle; otherwise it is the ordered list.
    pub fn take_dirty(&mut self) -> Vec<Rect> {
        let rects = std::mem::take(&mut self.dirty);
        self.coalesced = false;
        rects
    }

    /// Highest queued dirty region as a single bounding rect.
    pub fn dirty_bounds(&self) -> Option<Rect> {
        let mut iter = self.dirty.iter();
        let mut acc = *iter.next()?;
        for rect in iter {
            acc = acc.union(rect);
        }
        Some(acc)
    }

    /// Called by the caller after it has sent a full-frame request to the peer.
    pub fn mark_full_frame_requested(&mut self) {
        self.need_full_frame = false;
    }

    /// Copy tightly packed RGBA pixels of a dirty rect out of the framebuffer.
    /// This is what a Slint backend uses to update an image region.
    pub fn copy_region(&self, rect: Rect) -> Option<Vec<u8>> {
        if rect.is_empty()
            || rect.right() > self.width as u32
            || rect.bottom() > self.height as u32
            || self.pixels.len() < self.width as usize * self.height as usize * 4
        {
            return None;
        }
        let row_bytes = rect.width as usize * 4;
        let stride = self.width as usize * 4;
        let mut out = vec![0u8; row_bytes * rect.height as usize];
        for row in 0..rect.height as usize {
            let src = ((rect.top as usize + row) * stride) + rect.left as usize * 4;
            let dst = row * row_bytes;
            out[dst..dst + row_bytes].copy_from_slice(&self.pixels[src..src + row_bytes]);
        }
        Some(out)
    }
}

/// Result of mapping a display-space point into framebuffer coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayTransform {
    /// Logical (or physical, consistently supplied) size of the viewport.
    pub view_width: u32,
    pub view_height: u32,
    pub fb_width: u16,
    pub fb_height: u16,
    /// Rendered framebuffer image rectangle inside the viewport, in view units.
    pub image_left: i32,
    pub image_top: i32,
    pub image_width: u32,
    pub image_height: u32,
}

impl DisplayTransform {
    /// Aspect-fit (letterbox) the remote framebuffer into the local viewport.
    pub fn fit(view_width: u32, view_height: u32, fb_width: u16, fb_height: u16) -> Self {
        if view_width == 0 || view_height == 0 || fb_width == 0 || fb_height == 0 {
            return Self {
                view_width,
                view_height,
                fb_width,
                fb_height,
                image_left: 0,
                image_top: 0,
                image_width: 0,
                image_height: 0,
            };
        }
        let vw = view_width as u64;
        let vh = view_height as u64;
        let fw = fb_width as u64;
        let fh = fb_height as u64;
        // Integer-preserving comparison avoids f64 rounding differences.
        let (iw, ih) = if vw * fh <= vh * fw {
            (view_width, ((vw * fh) / fw).max(1) as u32)
        } else {
            (((vh * fw) / fh).max(1) as u32, view_height)
        };
        let left = (view_width as i64 - iw as i64) / 2;
        let top = (view_height as i64 - ih as i64) / 2;
        Self {
            view_width,
            view_height,
            fb_width,
            fb_height,
            image_left: left as i32,
            image_top: top as i32,
            image_width: iw,
            image_height: ih,
        }
    }

    /// Map a view coordinate to remote pixels. Points in the letterbox area
    /// return `None`.
    pub fn view_to_fb(&self, x: i32, y: i32) -> Option<(u16, u16)> {
        if self.image_width == 0 || self.image_height == 0 {
            return None;
        }
        let rel_x = x - self.image_left;
        let rel_y = y - self.image_top;
        if rel_x < 0
            || rel_y < 0
            || rel_x >= self.image_width as i32
            || rel_y >= self.image_height as i32
        {
            return None;
        }
        let fx = (rel_x as u64 * self.fb_width as u64 / self.image_width as u64)
            .min(self.fb_width as u64 - 1) as u16;
        let fy = (rel_y as u64 * self.fb_height as u64 / self.image_height as u64)
            .min(self.fb_height as u64 - 1) as u16;
        Some((fx, fy))
    }

    /// Map remote pixels back to the centre of the corresponding view pixel.
    pub fn fb_to_view(&self, fx: u16, fy: u16) -> Option<(i32, i32)> {
        if self.image_width == 0
            || self.image_height == 0
            || fx >= self.fb_width
            || fy >= self.fb_height
        {
            return None;
        }
        let x = self.image_left
            + (((fx as u64 * 2 + 1) * self.image_width as u64) / (self.fb_width as u64 * 2)) as i32;
        let y = self.image_top
            + (((fy as u64 * 2 + 1) * self.image_height as u64) / (self.fb_height as u64 * 2))
                as i32;
        Some((x, y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(sid: u32, seq: u32, rect: Rect, fb: (u16, u16), flags: u16, rgba: &[u8]) -> Vec<u8> {
        encode_packet(
            sid,
            seq,
            rect,
            fb.0,
            fb.1,
            rect.width as u32 * 4,
            rgba,
            flags,
            0,
        )
    }

    #[test]
    fn header_layout_matches_existing_gfx_hub() {
        let pixels = vec![9u8; 4 * 2 * 2];
        let p = encode_packet(
            42,
            7,
            Rect::new(1, 2, 2, 2),
            16,
            8,
            8,
            &pixels,
            FLAG_FULL_REFRESH,
            0x1234_5678,
        );
        assert_eq!(p.len(), HEADER_LEN + 16);
        assert_eq!(&p[0..4], b"JGF1");
        assert_eq!(u16_at(&p, 4), 1);
        assert_eq!(u32_at(&p, 8), 42);
        assert_eq!(u32_at(&p, 12), 7);
        assert_eq!(u16_at(&p, 16), 1);
        assert_eq!(u16_at(&p, 18), 2);
        assert_eq!(u16_at(&p, 20), 2);
        assert_eq!(u16_at(&p, 22), 2);
        assert_eq!(u32_at(&p, 28), 8);
        assert_eq!(u32_at(&p, 36), 0x1234_5678);
        let parsed = parse_packet(&p).unwrap();
        assert!(parsed.header.full_refresh());
        assert_eq!(parsed.pixels, &pixels[..]);
    }

    #[test]
    fn applies_rectangles_into_correct_framebuffer_positions() {
        let mut surface = FrameSurface::new();
        let red = [255u8, 0, 0, 255].repeat(4);
        let out = surface
            .apply_packet(&packet(1, 0, Rect::new(0, 0, 4, 1), (4, 2), 0, &red))
            .unwrap();
        assert_eq!(out.dirty, Some(Rect::new(0, 0, 4, 1)));
        assert!(out.resized);
        let blue = [0u8, 0, 255, 255].repeat(2);
        let out = surface
            .apply_packet(&packet(1, 1, Rect::new(1, 1, 2, 1), (4, 2), 0, &blue))
            .unwrap();
        assert_eq!(out.dirty, Some(Rect::new(1, 1, 2, 1)));
        let px = surface.rgba();
        assert_eq!(&px[0..4], &[255, 0, 0, 255]);
        assert_eq!(&px[(4 + 1) * 4..(4 + 1) * 4 + 4], &[0, 0, 255, 255]);
        assert_eq!(&px[(4 + 2) * 4..(4 + 2) * 4 + 4], &[0, 0, 255, 255]);
        assert_eq!(&px[(4 + 3) * 4..(4 + 3) * 4 + 4], &[0, 0, 0, 0]);
        let region = surface.copy_region(Rect::new(1, 1, 2, 1)).unwrap();
        assert_eq!(region, blue);
    }

    #[test]
    fn rejects_invalid_packets_without_changing_state() {
        let mut surface = FrameSurface::new();
        let good = packet(1, 0, Rect::new(0, 0, 2, 2), (4, 4), 0, &[1u8; 16]);
        surface.apply_packet(&good).unwrap();
        let before = surface.rgba().to_vec();
        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        assert_eq!(surface.apply_packet(&bad_magic), Err(FrameError::BadMagic));
        let bad_bounds = packet(1, 1, Rect::new(3, 0, 2, 2), (4, 4), 0, &[2u8; 16]);
        assert!(matches!(
            surface.apply_packet(&bad_bounds),
            Err(FrameError::RectOutsideFramebuffer { .. })
        ));
        let bad_len = packet(1, 1, Rect::new(0, 0, 2, 2), (4, 4), 0, &[2u8; 12]);
        assert!(matches!(
            surface.apply_packet(&bad_len),
            Err(FrameError::PayloadLengthMismatch { .. })
        ));
        assert_eq!(surface.rgba(), &before[..]);
        assert!(parse_packet(&good[..HEADER_LEN - 1]).is_err());
    }

    #[test]
    fn resize_resets_surface_and_requests_full_frame() {
        let mut surface = FrameSurface::new();
        let out = surface
            .apply_packet(&packet(1, 0, Rect::new(0, 0, 2, 2), (4, 4), 0, &[5u8; 16]))
            .unwrap();
        assert!(out.resized);
        let out = surface
            .apply_packet(&packet(1, 1, Rect::new(0, 0, 1, 1), (5, 3), 0, &[7u8; 4]))
            .unwrap();
        assert!(out.resized);
        assert!(out.request_full_frame);
        assert_eq!((surface.width(), surface.height()), (5, 3));
        assert_eq!(&surface.rgba()[0..4], &[7, 7, 7, 7]);
        assert_eq!(surface.rgba().len(), 5 * 3 * 4);
        assert_eq!(surface.take_dirty(), vec![Rect::new(0, 0, 1, 1)]);
        assert!(surface.take_dirty().is_empty());
    }

    #[test]
    fn sequence_gap_requests_full_frame_and_duplicate_seq_is_tolerated() {
        let mut surface = FrameSurface::new();
        surface
            .apply_packet(&packet(1, 0, Rect::new(0, 0, 1, 1), (2, 2), 0, &[1u8; 4]))
            .unwrap();
        let dup = surface
            .apply_packet(&packet(1, 0, Rect::new(0, 0, 1, 1), (2, 2), 0, &[1u8; 4]))
            .unwrap();
        assert!(!dup.request_full_frame);
        let gap = surface
            .apply_packet(&packet(1, 5, Rect::new(0, 0, 1, 1), (2, 2), 0, &[2u8; 4]))
            .unwrap();
        assert!(gap.request_full_frame);
        assert!(surface.needs_full_frame(1));
        surface.mark_full_frame_requested();
        assert!(!surface.needs_full_frame(1));
    }

    #[test]
    fn full_refresh_clears_previous_pixels_and_pending_dirty_rects() {
        let mut surface = FrameSurface::new();
        surface
            .apply_packet(&packet(
                1,
                0,
                Rect::new(0, 0, 2, 2),
                (2, 2),
                0,
                &[255u8; 16],
            ))
            .unwrap();
        // Intentionally leave dirty rect pending; full refresh should drop it.
        let out = surface
            .apply_packet(&packet(
                1,
                1,
                Rect::new(0, 0, 1, 1),
                (2, 2),
                FLAG_FULL_REFRESH,
                &[3u8; 4],
            ))
            .unwrap();
        assert_eq!(out.dirty, Some(Rect::new(0, 0, 1, 1)));
        assert_eq!(surface.take_dirty(), vec![Rect::new(0, 0, 1, 1)]);
        assert_eq!(&surface.rgba()[0..4], &[3, 3, 3, 3]);
        assert!(surface.rgba()[4..].iter().all(|b| *b == 0));
    }

    #[test]
    fn many_dirty_rects_coalesce_without_losing_area() {
        let mut surface = FrameSurface::new();
        for i in 0..(MAX_DIRTY_RECTS as u16 + 10) {
            let x = i % 8;
            let y = i / 8;
            surface
                .apply_packet(&packet(
                    1,
                    i as u32,
                    Rect::new(x * 2, y * 2, 1, 1),
                    (16, 20),
                    0,
                    &[i as u8; 4],
                ))
                .unwrap();
        }
        let dirty = surface.take_dirty();
        assert_eq!(dirty.len(), 1);
        let bounds = dirty[0];
        assert_eq!(bounds, Rect::new(0, 0, 15, 19));
        // Pixel from the final update (i = 73 => x = 2, y = 18) is present.
        let idx = ((18 * 16) + 2) * 4;
        assert_eq!(surface.rgba()[idx], (MAX_DIRTY_RECTS as u16 + 9) as u8);
    }

    #[test]
    fn release_image_requests_full_frame_on_reentry() {
        let mut surface = FrameSurface::new();
        surface
            .apply_packet(&packet(1, 0, Rect::new(0, 0, 2, 2), (2, 2), 0, &[1u8; 16]))
            .unwrap();
        surface.release_image();
        assert!(surface.rgba().is_empty());
        assert!(surface.needs_full_frame(1));
        assert!(surface.copy_region(Rect::new(0, 0, 1, 1)).is_none());
    }

    #[test]
    fn non_compact_stride_rows_are_packed_into_framebuffer() {
        let mut surface = FrameSurface::new();
        // width=2 => row bytes 8, stride=12 (4 padding bytes per row).
        let mut pixels = Vec::new();
        pixels.extend_from_slice(&[1, 0, 0, 0, 1, 0, 0, 0, 99, 99, 99, 99]);
        pixels.extend_from_slice(&[2, 0, 0, 0, 2, 0, 0, 0, 99, 99, 99, 99]);
        let p = encode_packet(1, 0, Rect::new(0, 0, 2, 2), 2, 2, 12, &pixels, 0, 0);
        surface.apply_packet(&p).unwrap();
        assert_eq!(
            surface.rgba(),
            &[1, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0]
        );
    }

    #[test]
    fn display_transform_letterboxes_and_maps_round_trip() {
        let t = DisplayTransform::fit(200, 100, 100, 100);
        assert_eq!((t.image_width, t.image_height), (100, 100));
        assert_eq!((t.image_left, t.image_top), (50, 0));
        assert_eq!(t.view_to_fb(49, 10), None);
        assert_eq!(t.view_to_fb(150, 10), None);
        assert_eq!(t.view_to_fb(50, 0), Some((0, 0)));
        assert_eq!(t.view_to_fb(149, 99), Some((99, 99)));
        let (vx, vy) = t.fb_to_view(37, 61).unwrap();
        assert_eq!(t.view_to_fb(vx, vy), Some((37, 61)));
    }

    #[test]
    fn display_transform_wide_remote_letterboxes_vertically() {
        let t = DisplayTransform::fit(100, 100, 200, 100);
        assert_eq!((t.image_width, t.image_height), (100, 50));
        assert_eq!((t.image_left, t.image_top), (0, 25));
        assert_eq!(t.view_to_fb(10, 25), Some((20, 0)));
        let (vx, vy) = t.fb_to_view(199, 99).unwrap();
        assert!((0..100).contains(&vx) && (25..75).contains(&vy));
        // Downscaling maps several remote pixels to the same local pixel;
        // the returned view point must stay inside the remote pixel's cell.
        let (rx, ry) = t.view_to_fb(vx, vy).unwrap();
        assert!(rx.abs_diff(199) <= 2 && ry.abs_diff(99) <= 2);
        assert_eq!(t.view_to_fb(10, 75), None);
    }

    #[test]
    fn display_transform_tall_remote_letterboxes_horizontally() {
        let t = DisplayTransform::fit(100, 100, 100, 200);
        assert_eq!((t.image_width, t.image_height), (50, 100));
        assert_eq!((t.image_left, t.image_top), (25, 0));
        assert_eq!(t.view_to_fb(24, 10), None);
        assert_eq!(t.view_to_fb(25, 0), Some((0, 0)));
        assert_eq!(t.view_to_fb(74, 99), Some((98, 198)));
        // Fully outside the image on the right side.
        assert_eq!(t.view_to_fb(75, 10), None);
        // Downscaled last remote pixel maps back inside the image and near (99,199).
        let (vx, vy) = t.fb_to_view(99, 199).unwrap();
        assert!((25..75).contains(&vx) && (0..100).contains(&vy));
        let (rx, ry) = t.view_to_fb(vx, vy).unwrap();
        assert!(rx.abs_diff(99) <= 2 && ry.abs_diff(199) <= 2);
        // Zero viewport / zero framebuffer never map points.
        let empty = DisplayTransform::fit(0, 100, 100, 100);
        assert_eq!(empty.view_to_fb(0, 0), None);
        assert_eq!(empty.fb_to_view(0, 0), None);
    }

    #[test]
    fn oversized_framebuffer_is_rejected_before_allocation() {
        // A 8193x8192 header is over the 8192x8192 pixel cap even though each
        // dimension fits in u16; parse_packet must reject it before the 1x1
        // payload check can reach FrameSurface allocation.
        let p = packet(1, 0, Rect::new(0, 0, 1, 1), (8193, 8192), 0, &[1u8; 4]);
        assert!(matches!(
            parse_packet(&p),
            Err(FrameError::FramebufferTooLarge {
                width: 8193,
                height: 8192
            })
        ));
        let mut surface = FrameSurface::new();
        assert!(surface.apply_packet(&p).is_err());
        assert_eq!((surface.width(), surface.height()), (0, 0));
        assert!(surface.rgba().is_empty());
        // The exact cap itself remains accepted (dimensions only; payload is 1x1).
        let ok = packet(1, 0, Rect::new(0, 0, 1, 1), (8192, 8192), 0, &[1u8; 4]);
        assert!(parse_packet(&ok).is_ok());
    }

    #[test]
    fn display_transform_odd_sizes_and_fractional_scale_are_consistent() {
        // 801x601 view with 1280x720 remote: width-limited, height floors to
        // 450 and is centered with a 1px asymmetry ((601-450)/2 = 75).
        let t = DisplayTransform::fit(801, 601, 1280, 720);
        assert_eq!((t.image_width, t.image_height), (801, 450));
        assert_eq!((t.image_left, t.image_top), (0, 75));
        assert_eq!(t.view_to_fb(800, 524), Some((1278, 718)));
        assert_eq!(t.view_to_fb(800, 525), None);
        for (fx, fy) in [(0, 0), (1, 1), (640, 360), (1279, 719)] {
            let (vx, vy) = t.fb_to_view(fx, fy).unwrap();
            assert!((0..801).contains(&vx) && (75..525).contains(&vy));
            let (rx, ry) = t.view_to_fb(vx, vy).unwrap();
            // Round-trip may land within one remote pixel when downscaling.
            assert!(rx.abs_diff(fx) <= 1 && ry.abs_diff(fy) <= 1);
        }

        // The same 640x360 logical viewport at 150% DPI is 960x540 logical
        // units in the coordinate space supplied by the host. Scaling both the
        // view and the point by the DPI factor must map to the same fb pixel.
        let logical = DisplayTransform::fit(640, 360, 1280, 720);
        let scaled = DisplayTransform::fit(960, 540, 1280, 720);
        assert_eq!(logical.view_to_fb(320, 180), Some((640, 360)));
        assert_eq!(scaled.view_to_fb(480, 270), Some((640, 360)));
        assert_eq!(scaled.view_to_fb(0, 0), Some((0, 0)));
        assert_eq!(scaled.view_to_fb(959, 539), Some((1278, 718)));

        // Letterbox bars are dead zones even at extreme aspect ratios.
        let tall = DisplayTransform::fit(100, 100, 100, 200);
        assert_eq!((tall.image_width, tall.image_height), (50, 100));
        assert_eq!((tall.image_left, tall.image_top), (25, 0));
        assert_eq!(tall.view_to_fb(24, 50), None);
        assert_eq!(tall.view_to_fb(25, 0), Some((0, 0)));
        assert_eq!(tall.view_to_fb(74, 99), Some((98, 198)));
    }

    #[test]
    fn released_surface_rebuilds_on_next_packet_and_requests_full_frame() {
        let mut surface = FrameSurface::new();
        surface
            .apply_packet(&packet(3, 0, Rect::new(0, 0, 2, 2), (2, 2), 0, &[1u8; 16]))
            .unwrap();
        surface.release_image();
        assert!(surface.rgba().is_empty());
        assert!(surface.needs_full_frame(3));
        // Next packet after release re-allocates the framebuffer; since it is not a
        // full-frame rect the caller is asked for a complete refresh.
        let out = surface
            .apply_packet(&packet(3, 1, Rect::new(1, 1, 1, 1), (2, 2), 0, &[9u8; 4]))
            .unwrap();
        assert!(out.resized);
        assert!(out.request_full_frame);
        assert_eq!((surface.width(), surface.height()), (2, 2));
        assert_eq!(&surface.rgba()[0..4], &[0, 0, 0, 0]);
        assert_eq!(&surface.rgba()[12..16], &[9, 9, 9, 9]);
    }
}
