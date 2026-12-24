use crate::palettes::PRESETS;
use cosmic_text::{
    Attrs, Buffer, Color, Family, FontSystem, Metrics, PhysicalGlyph, Shaping, Style, SwashCache,
    Weight,
};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use slint_term_core::{Cell, Cursor, CursorKind, Ink};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub foreground: u32,
    pub background: u32,
    pub background_alpha: u8,
    pub cursor: u32,
    pub cursor_text: u32,
    pub selection: u32,
    pub selection_alpha: u8,
    pub selection_text: Option<u32>,
    pub ansi: [u32; 16],
    pub minimum_contrast: f32,
}
impl Default for Theme {
    fn default() -> Self {
        Self::fstty("dark", "default")
    }
}
impl Theme {
    pub fn fstty(surface: &str, preset: &str) -> Self {
        let dark = surface == "dark";
        let (bg, fg, cursor, cursor_text, selection, selection_alpha) = match surface {
            "dark" => (0x080d11, 0xd5d9dd, 0xf1f3f5, 0x080d11, 0x5b6b7c, 102),
            "terracotta" => (0xfffaf6, 0x38271f, 0xc8582b, 0xfffaf6, 0xd46434, 51),
            "mint" => (0xf8fdfb, 0x16352f, 0x199b70, 0xf8fdfb, 0x20b583, 51),
            "lavender" => (0xfcfaff, 0x2c2144, 0x8650d9, 0xfcfaff, 0x9660e4, 51),
            "iridescentGlass" => (0xecedf9, 0x20263f, 0x3268cf, 0xf1f2fc, 0x568be8, 82),
            "iceGlass" => (0x28658b, 0xf5fbff, 0xa4f3ff, 0x173e59, 0x86e9ff, 102),
            _ => (0xf6f8fa, 0x1f2933, 0x1f2933, 0xf6f8fa, 0x2588f5, 51),
        };
        let mut ansi = if dark {
            [
                0x111416, 0xf06b72, 0x56cf63, 0xe5aa4b, 0xaeb6bd, 0xc792ea, 0x2dd4bf, 0xd5d9dd,
                0x6f7780, 0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xf4f6f8,
            ]
        } else {
            [
                0x1f2933, 0xc43c49, 0x257a3e, 0x946200, 0x1668c7, 0x7b4ab5, 0x087f8c, 0xe7ebef,
                0x66717d, 0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
            ]
        };
        let mut minimum_contrast = 1.;
        if let Some((_, colors)) = PRESETS.iter().find(|(name, _)| *name == preset) {
            ansi = *colors;
            minimum_contrast = 4.5;
        }
        Self {
            foreground: fg,
            background: bg,
            background_alpha: if matches!(surface, "iceGlass" | "iridescentGlass") {
                0
            } else {
                255
            },
            cursor,
            cursor_text,
            selection,
            selection_alpha,
            selection_text: match surface {
                "iceGlass" => Some(0xffffff),
                "iridescentGlass" => Some(0x17233d),
                _ => None,
            },
            ansi,
            minimum_contrast,
        }
    }
    fn rgb(&self, ink: Ink) -> u32 {
        match ink {
            Ink::Foreground => self.foreground,
            Ink::Background => self.background,
            Ink::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
            Ink::Indexed(i @ 0..=15) => self.ansi[i as usize],
            Ink::Indexed(i @ 16..=231) => {
                let n = i - 16;
                let level = |v| if v == 0 { 0 } else { 55 + 40 * v };
                u32::from_be_bytes([0, level(n / 36), level(n / 6 % 6), level(n % 6)])
            }
            Ink::Indexed(i) => u32::from(i - 232) * 0x0a0a0a + 0x080808,
        }
    }
}
fn mix(a: u32, b: u32, t: f32) -> u32 {
    let f = |shift: u32| {
        let l = ((a >> shift) & 255) as f32;
        let r = ((b >> shift) & 255) as f32;
        (l + (r - l) * t).round() as u32
    };
    f(16) << 16 | f(8) << 8 | f(0)
}
fn luminance(c: u32) -> f32 {
    let f = |shift: u32| {
        let v = ((c >> shift) & 255) as f32 / 255.;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    f(16) * 0.2126 + f(8) * 0.7152 + f(0) * 0.0722
}
fn contrast(fg: u32, bg: u32, minimum: f32) -> u32 {
    if minimum <= 1. {
        return fg;
    }
    let b = luminance(bg);
    let ratio = |x: u32| {
        let l = luminance(x);
        (l.max(b) + 0.05) / (l.min(b) + 0.05)
    };
    if ratio(fg) >= minimum {
        return fg;
    }
    let target = if ratio(0) > ratio(0xffffff) {
        0
    } else {
        0xffffff
    };
    let (mut lo, mut hi) = (0., 1.);
    for _ in 0..9 {
        let mid = (lo + hi) * 0.5;
        if ratio(mix(fg, target, mid)) >= minimum {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    mix(fg, target, hi)
}
// Straight-alpha source-over with the existing integer rounding. These common
// cases need no per-channel divisions (including colored glyph pixels).
#[inline]
fn composite_pixel(pixel: &mut Rgba8Pixel, color: Color) {
    let a = u32::from(color.a());
    if a == 0 {
        return;
    }
    if pixel.a == 0 || a == 255 {
        *pixel = Rgba8Pixel {
            r: color.r(),
            g: color.g(),
            b: color.b(),
            a: color.a(),
        };
        return;
    }
    let back = u32::from(pixel.a) * (255 - a) / 255;
    let result = a + back;
    let channel = |source: u8, destination: u8| {
        ((u32::from(source) * a + u32::from(destination) * back) / result) as u8
    };
    *pixel = Rgba8Pixel {
        r: channel(color.r(), pixel.r),
        g: channel(color.g(), pixel.g),
        b: channel(color.b(), pixel.b),
        a: result as u8,
    };
}
#[derive(Hash, Eq, PartialEq)]
struct ShapeKey(String, bool, bool);
/// Retained cache payload only; excludes hash-table buckets, fonts, shaping buffers and row images.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub shaped_entries: usize,
    pub shaped_payload_bytes: usize,
    pub raster_entries: usize,
    pub raster_payload_bytes: usize,
    pub outline_entries: usize,
    pub outline_payload_bytes: usize,
}
#[derive(Clone, Copy)]
struct CacheLimits {
    entries: usize,
    payload_bytes: usize,
}
impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            entries: 8192,
            payload_bytes: 16 << 20,
        }
    }
}
pub struct Renderer {
    fonts: FontSystem,
    // Retain discovery only while at least one renderer exists.
    _catalog: std::sync::Arc<crate::font_system::FontCatalog>,
    cache: SwashCache,
    shaped: HashMap<ShapeKey, Vec<PhysicalGlyph>>,
    shaped_bytes: usize,
    raster_bytes: usize,
    cache_limits: CacheLimits,
    buffer: Buffer,
    family: String,
    pub cell_width: u32,
    pub cell_height: u32,
    pub theme: Theme,
    pub font_size: f32,
    pub scale: f32,
    /// Cell height multiplier relative to font pixel size. Upstream default is 1.38;
    /// the host may change it to implement terminal line-height settings.
    pub line_height: f32,
}
impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}
impl Renderer {
    pub fn new() -> Self {
        let (catalog, mut fonts) = crate::font_system::new_font_system();
        let buffer = Buffer::new(&mut fonts, Metrics::new(13., 18.));
        let mut r = Self {
            fonts,
            _catalog: catalog,
            buffer,
            cache: SwashCache::new(),
            shaped: HashMap::new(),
            shaped_bytes: 0,
            raster_bytes: 0,
            cache_limits: CacheLimits::default(),
            family: String::new(),
            cell_width: 8,
            cell_height: 18,
            theme: Theme::default(),
            font_size: 13.,
            scale: 1.,
            line_height: 1.38,
        };
        r.configure("", 13., 1.);
        r
    }
    /// An on-demand diagnostic snapshot. This walks the retained cache entries.
    pub fn cache_stats(&self) -> CacheStats {
        CacheStats {
            shaped_entries: self.shaped.len(),
            shaped_payload_bytes: self
                .shaped
                .iter()
                .map(|(key, glyphs)| {
                    key.0.capacity() + glyphs.capacity() * std::mem::size_of::<PhysicalGlyph>()
                })
                .sum(),
            raster_entries: self.cache.image_cache.len(),
            raster_payload_bytes: self
                .cache
                .image_cache
                .values()
                .filter_map(Option::as_ref)
                .map(|image| image.data.capacity())
                .sum(),
            outline_entries: self.cache.outline_command_cache.len(),
            outline_payload_bytes: self
                .cache
                .outline_command_cache
                .values()
                .filter_map(Option::as_ref)
                .map(|commands| std::mem::size_of_val(commands.as_ref()))
                .sum(),
        }
    }
    /// Drops derived shaping/raster/outline results; fonts, metrics and theme remain selected.
    pub fn clear_caches(&mut self) {
        self.shaped = HashMap::new();
        self.shaped_bytes = 0;
        self.cache = SwashCache::new();
        self.raster_bytes = 0;
    }
    pub fn configure(&mut self, family: &str, size: f32, scale: f32) {
        self.family = family.into();
        self.font_size = size.clamp(8., 32.);
        self.scale = scale.max(0.5);
        let pixels = self.font_size * self.scale;
        self.cell_height = (pixels * self.line_height).round().max(1.) as u32;
        self.buffer
            .set_metrics(Metrics::new(pixels, self.cell_height as f32));
        self.clear_caches();
        self.shape("M", false, false);
        self.cell_width = self
            .buffer
            .layout_runs()
            .next()
            .map_or(pixels * 0.6, |r| r.line_w)
            .round()
            .max(1.) as u32;
    }
    /// Change the cell-height multiplier (relative to font pixel size) and relayout glyphs.
    /// cosmic-text vertically centers glyphs within the configured line height.
    pub fn set_line_height(&mut self, line_height: f32) {
        let line_height = if line_height.is_finite() {
            line_height.clamp(0.8, 4.0)
        } else {
            1.38
        };
        if (self.line_height - line_height).abs() > 0.001 {
            self.line_height = line_height;
            let family = self.family.clone();
            self.configure(&family, self.font_size, self.scale);
        }
    }
    fn shape(&mut self, text: &str, bold: bool, italic: bool) {
        let family = if self.family.is_empty() || self.family.eq_ignore_ascii_case("JetBrains Mono")
        {
            Family::Name(crate::fonts::BUNDLED_FONT_FAMILY)
        } else {
            Family::Name(&self.family)
        };
        let attrs = Attrs::new()
            .family(family)
            .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
            .style(if italic { Style::Italic } else { Style::Normal });
        self.buffer.set_text(text, &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.fonts, false);
    }
    pub fn row(&mut self, cells: &[Cell], cursor: Option<Cursor>) -> Image {
        let cw = self.cell_width as usize;
        let height = self.cell_height as usize;
        let width = cw * cells.len();
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width as u32, height as u32);
        let buf = buffer.make_mut_slice();
        for (x, c) in cells.iter().enumerate() {
            if c.width == 0 {
                continue;
            }
            let cursor = cursor.filter(|p| p.col == x);
            let is_block = cursor.is_some_and(|p| p.kind == CursorKind::Block);
            let mut fg = self.theme.rgb(c.fg);
            let mut bg = self.theme.rgb(c.bg);
            let mut alpha = if c.bg == Ink::Background {
                self.theme.background_alpha
            } else {
                255
            };
            if c.inverse {
                std::mem::swap(&mut fg, &mut bg);
                alpha = 255;
            }
            if c.selected {
                bg = mix(
                    bg,
                    self.theme.selection,
                    self.theme.selection_alpha as f32 / 255.,
                );
                alpha = alpha.max(self.theme.selection_alpha);
                fg = self.theme.selection_text.unwrap_or(fg);
            }
            if is_block {
                bg = self.theme.cursor;
                fg = self.theme.cursor_text;
                alpha = 255;
            }
            fg = contrast(fg, bg, self.theme.minimum_contrast);
            if c.dim {
                fg = mix(fg, bg, 0.5);
            }
            let cell_width = (usize::from(c.width) * cw).min(width - x * cw);
            let [_, r, g, b] = bg.to_be_bytes();
            for row in buf.chunks_exact_mut(width) {
                row[x * cw..x * cw + cell_width].fill(Rgba8Pixel { r, g, b, a: alpha });
            }
            if c.hidden {
                continue;
            }
            let [_, r, g, b] = fg.to_be_bytes();
            if c.text != " " {
                let key = ShapeKey(c.text.clone(), c.bold, c.italic);
                if !self.shaped.contains_key(&key) {
                    self.shape(&c.text, c.bold, c.italic);
                    let glyphs: Vec<_> = self
                        .buffer
                        .layout_runs()
                        .flat_map(|r| r.glyphs.iter().map(move |g| g.physical((0., r.line_y), 1.)))
                        .collect();
                    let owned_key = ShapeKey(c.text.clone(), c.bold, c.italic);
                    self.shaped_bytes += owned_key.0.capacity()
                        + glyphs.capacity() * std::mem::size_of::<PhysicalGlyph>();
                    self.shaped.insert(owned_key, glyphs);
                }
                for glyph in &self.shaped[&key] {
                    let previous_entries = self.cache.image_cache.len();
                    self.cache.with_pixels(
                        &mut self.fonts,
                        glyph.cache_key,
                        Color::rgb(r, g, b),
                        |dx, dy, color| {
                            let (xx, yy) = (glyph.x + dx, glyph.y + dy);
                            if xx < 0
                                || yy < 0
                                || xx as usize >= cell_width
                                || yy as usize >= height
                            {
                                return;
                            }
                            let i = yy as usize * width + x * cw + xx as usize;
                            composite_pixel(&mut buf[i], color);
                        },
                    );
                    if self.cache.image_cache.len() != previous_entries {
                        self.raster_bytes += self.cache.image_cache[&glyph.cache_key]
                            .as_ref()
                            .map_or(0, |image| image.data.capacity());
                        if self.cache.image_cache.len() > self.cache_limits.entries
                            || self.raster_bytes > self.cache_limits.payload_bytes
                        {
                            // The current glyph is already painted. Drop only reproducible results.
                            self.cache = SwashCache::new();
                            self.raster_bytes = 0;
                        }
                    }
                }
                if self.shaped.len() > self.cache_limits.entries
                    || self.shaped_bytes > self.cache_limits.payload_bytes
                {
                    self.shaped = HashMap::new();
                    self.shaped_bytes = 0;
                }
            }
            // Old xterm.js cursorWidth=2 CSS px for bar cursors; scale with DPI.
            let cursor_thickness = ((2.0 * self.scale).round() as usize).max(1);
            for yy in 0..height {
                let horizontal =
                    (c.underline && yy == height - 2) || (c.strike && yy == height / 2);
                let kind = cursor.map(|c| c.kind);
                if !horizontal && (kind.is_none() || is_block) {
                    continue;
                }
                for xx in 0..cell_width {
                    let edge = match kind {
                        Some(CursorKind::Beam) => xx < cursor_thickness,
                        Some(CursorKind::Underline) => yy + cursor_thickness >= height,
                        Some(CursorKind::Hollow) => {
                            xx == 0 || yy == 0 || xx == cell_width - 1 || yy == height - 1
                        }
                        _ => false,
                    };
                    if horizontal || edge {
                        let i = yy * width + x * cw + xx;
                        let [_, r, g, b] = if edge { self.theme.cursor } else { fg }.to_be_bytes();
                        buf[i] = Rgba8Pixel { r, g, b, a: 255 };
                    }
                }
            }
        }
        Image::from_rgba8(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pixel_blending_preserves_integer_source_over_for_all_alpha_pairs() {
        for source_alpha in 0..=255u8 {
            for destination_alpha in 0..=255u8 {
                let original = Rgba8Pixel {
                    r: destination_alpha.wrapping_mul(17),
                    g: source_alpha.wrapping_add(93),
                    b: destination_alpha ^ source_alpha,
                    a: destination_alpha,
                };
                let color = Color::rgba(
                    source_alpha.wrapping_add(37),
                    destination_alpha.wrapping_mul(11),
                    source_alpha ^ 0xa7,
                    source_alpha,
                );
                let mut actual = original;
                composite_pixel(&mut actual, color);
                let expected = if source_alpha == 0 {
                    original
                } else {
                    // Independent u64 reference of the previous normalized source-over rule.
                    let front = u64::from(source_alpha);
                    let remainder = u64::from(destination_alpha) * (255 - front) / 255;
                    let coverage = front + remainder;
                    let mix = |a: u8, b: u8| {
                        ((u64::from(a) * front + u64::from(b) * remainder) / coverage) as u8
                    };
                    Rgba8Pixel {
                        r: mix(color.r(), original.r),
                        g: mix(color.g(), original.g),
                        b: mix(color.b(), original.b),
                        a: coverage as u8,
                    }
                };
                assert_eq!(
                    [actual.r, actual.g, actual.b, actual.a],
                    [expected.r, expected.g, expected.b, expected.a],
                    "source={source_alpha}, destination={destination_alpha}"
                );
            }
        }
    }

    #[test]
    #[ignore = "explicit Unicode raster-cache stress; requires an existing external output directory"]
    fn unicode_cache_stress() {
        use std::{fmt::Write, path::PathBuf, time::Instant};
        let root = PathBuf::from(
            std::env::var_os("SLINT_TERM_CACHE_FIXTURE_ROOT")
                .expect("external output directory required"),
        );
        assert!(root.is_absolute() && root.is_dir());
        let mut renderer = Renderer::new();
        renderer.configure("", 32., 2.);
        let empty = slint_term_core::Terminal::new(slint_term_core::TerminalSize::new(2, 1)).row(0)
            [0]
        .clone();
        let started = Instant::now();
        let mut rows = String::from(
            "rows\tshape_entries\tshape_bytes\traster_entries\traster_bytes\telapsed_ms\n",
        );
        let mut peak_entries = 0;
        let mut peak_bytes = 0;
        for index in 0..10_000u32 {
            let cell = Cell {
                text: char::from_u32(0x4e00 + index).unwrap().to_string(),
                width: 2,
                bold: index % 2 == 0,
                italic: index % 3 == 0,
                ..empty.clone()
            };
            let image = renderer.row(&[cell], None).to_rgba8().unwrap();
            assert!(
                image
                    .as_bytes()
                    .chunks_exact(4)
                    .any(|pixel| pixel[..3] != [8, 13, 17]),
                "no rendered glyph at {index}"
            );
            let stats = renderer.cache_stats();
            peak_entries = peak_entries.max(stats.raster_entries);
            peak_bytes = peak_bytes.max(stats.raster_payload_bytes);
            if (index + 1) % 250 == 0 {
                writeln!(
                    rows,
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    index + 1,
                    stats.shaped_entries,
                    stats.shaped_payload_bytes,
                    stats.raster_entries,
                    stats.raster_payload_bytes,
                    started.elapsed().as_millis()
                )
                .unwrap();
            }
        }
        std::fs::write(root.join("unicode-cache.tsv"), rows).unwrap();
        println!(
            "10,000 Unicode rows: raster peak {peak_entries} entries / {peak_bytes} bytes, {} ms",
            started.elapsed().as_millis()
        );
        assert!(
            peak_entries <= 8192 && peak_bytes <= 16 << 20,
            "retained raster cache exceeded its guardrail"
        );
    }
    #[test]
    fn active_cache_eviction_preserves_pixels_and_bounds_retained_payload() {
        for limits in [
            CacheLimits {
                entries: 3,
                payload_bytes: usize::MAX,
            },
            CacheLimits {
                entries: usize::MAX,
                payload_bytes: 128,
            },
        ] {
            let mut renderer = Renderer::new();
            renderer.cache_limits = limits;
            let mut reference = Renderer::new();
            let mut terminal =
                slint_term_core::Terminal::new(slint_term_core::TerminalSize::new(40, 2));
            terminal.feed("Latin á 中文 👩‍💻\x1b[1;3m粗BI\x1b[0m\x1b[7m inverse".as_bytes());
            terminal.select((1, 0), (5, 0));
            let cells = terminal.row(0);
            for (size, scale) in [(8., 1.), (13., 1.5), (32., 2.)] {
                renderer.configure("", size, scale);
                reference.configure("", size, scale);
                for surface in [
                    "light",
                    "dark",
                    "terracotta",
                    "mint",
                    "lavender",
                    "iridescentGlass",
                    "iceGlass",
                ] {
                    renderer.theme = Theme::fstty(surface, "default");
                    reference.theme = renderer.theme.clone();
                    let expected = reference.row(&cells, terminal.cursor()).to_rgba8().unwrap();
                    for _ in 0..2 {
                        let actual = renderer.row(&cells, terminal.cursor()).to_rgba8().unwrap();
                        assert_eq!(
                            actual.as_bytes(),
                            expected.as_bytes(),
                            "{surface} / {size} / {scale}"
                        );
                        let stats = renderer.cache_stats();
                        assert!(
                            stats.shaped_entries <= limits.entries
                                && stats.raster_entries <= limits.entries
                        );
                        assert!(
                            stats.shaped_payload_bytes <= limits.payload_bytes
                                && stats.raster_payload_bytes <= limits.payload_bytes
                        );
                        assert_eq!(stats.shaped_payload_bytes, renderer.shaped_bytes);
                        assert_eq!(stats.raster_payload_bytes, renderer.raster_bytes);
                    }
                }
            }
            renderer.clear_caches();
            assert_eq!((renderer.shaped_bytes, renderer.raster_bytes), (0, 0));
            assert_eq!(renderer.cache_stats(), CacheStats::default());
        }
    }
    #[test]
    fn clearing_derived_caches_keeps_pixels_metrics_and_theme() {
        for surface in [
            "light",
            "dark",
            "terracotta",
            "mint",
            "lavender",
            "iridescentGlass",
            "iceGlass",
        ] {
            let mut renderer = Renderer::new();
            renderer.theme = Theme::fstty(surface, "default");
            let mut terminal =
                slint_term_core::Terminal::new(slint_term_core::TerminalSize::new(40, 3));
            terminal.feed("Latin á 中 👩‍💻\x1b[1;3mBI\x1b[0m".as_bytes());
            terminal.select((0, 0), (6, 0));
            let cells = terminal.row(0);
            let before = renderer.row(&cells, terminal.cursor()).to_rgba8().unwrap();
            let glyph = renderer.shaped[&ShapeKey("L".into(), false, false)][0].cache_key;
            assert!(
                !renderer
                    .cache
                    .get_outline_commands(&mut renderer.fonts, glyph)
                    .unwrap()
                    .is_empty()
            );
            let warm = renderer.cache_stats();
            assert!(warm.outline_entries > 0 && warm.outline_payload_bytes > 0);
            assert!(warm.shaped_entries > 0 && warm.shaped_payload_bytes > 0);
            assert!(warm.raster_entries > 0 && warm.raster_payload_bytes > 0);
            let metrics = (
                renderer.cell_width,
                renderer.cell_height,
                renderer.font_size,
                renderer.scale,
            );
            let theme = renderer.theme.clone();
            renderer.clear_caches();
            assert_eq!(renderer.cache_stats(), CacheStats::default());
            assert_eq!(
                metrics,
                (
                    renderer.cell_width,
                    renderer.cell_height,
                    renderer.font_size,
                    renderer.scale
                )
            );
            assert_eq!(renderer.theme, theme);
            let after = renderer.row(&cells, terminal.cursor()).to_rgba8().unwrap();
            assert_eq!(before.as_bytes(), after.as_bytes(), "{surface}");
        }
    }
    #[test]
    fn foreground_changes_reuse_glyph_cache_and_font_changes_clear_it() {
        let mut renderer = Renderer::new();
        let mut terminal =
            slint_term_core::Terminal::new(slint_term_core::TerminalSize::new(20, 2));
        terminal.feed(b"cached text");
        let cells = terminal.row(0);
        let before = renderer.row(&cells, None).to_rgba8().unwrap();
        let warm = renderer.cache_stats();
        renderer.theme.foreground = 0xf02040;
        let after = renderer.row(&cells, None).to_rgba8().unwrap();
        assert_ne!(before.as_bytes(), after.as_bytes());
        assert_eq!(renderer.cache_stats(), warm);
        renderer.configure("", 18., 1.5);
        assert_eq!(renderer.cache_stats(), CacheStats::default());
        renderer.row(&cells, None);
        assert!(renderer.cache_stats().raster_entries > 0);
    }
    #[cfg(windows)]
    #[test]
    fn private_mono_family_keeps_system_chinese_fallback() {
        let mut renderer = Renderer::new();
        renderer.configure(crate::fonts::BUNDLED_FONT_FAMILY, 13., 1.);
        renderer.shape("A中文", false, false);
        let glyphs = renderer
            .buffer
            .layout_runs()
            .flat_map(|run| run.glyphs.iter())
            .collect::<Vec<_>>();
        assert_eq!(glyphs.len(), 3);
        assert!(glyphs.iter().all(|glyph| glyph.glyph_id != 0));
    }
    #[test]
    fn legacy_bundled_family_request_selects_private_resources() {
        let mut renderer = Renderer::new();
        renderer.configure("JetBrains Mono", 13., 1.);
        renderer.shape("M", false, false);
        let glyph = renderer
            .buffer
            .layout_runs()
            .next()
            .unwrap()
            .glyphs
            .first()
            .unwrap();
        let face = renderer.fonts.db().face(glyph.font_id).unwrap();
        assert!(
            face.families
                .iter()
                .any(|(name, _)| name == crate::fonts::BUNDLED_FONT_FAMILY)
        );
    }
}
