//! Product terminal themes mapped from `ui/src/lib/termThemes.ts` onto slint-term's palette.

use crate::themes_data::{THEMES, ThemeDef};

/// Terminal palette + metadata in product (xterm.js) form.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TerminalTheme {
    pub id: String,
    pub name: String,
    pub dark: bool,
    /// `0xRRGGBB`.
    pub background: u32,
    /// `0xRRGGBB`.
    pub foreground: u32,
    /// `0xRRGGBB`.
    pub cursor: u32,
    /// `0xRRGGBB`.
    pub selection: u32,
    /// 16 ANSI colors (normal 0..8, bright 8..16), each `0xRRGGBB`.
    pub ansi: [u32; 16],
}

impl TerminalTheme {
    fn from_def(def: &ThemeDef) -> Self {
        Self {
            id: def.id.to_owned(),
            name: def.name.to_owned(),
            dark: def.dark,
            background: def.bg,
            foreground: def.fg,
            cursor: def.cursor,
            selection: def.selection,
            ansi: def.ansi,
        }
    }

    /// The product default theme, matching Joker Dark in `ui/src/lib/termThemes.ts`.
    pub fn joker_dark() -> Self {
        Self::from_def(
            THEMES
                .iter()
                .find(|d| d.id == "joker-dark")
                .expect("joker-dark theme is part of the generated table"),
        )
    }

    /// Look up one of the 28 product themes by id.
    pub fn from_id(id: &str) -> Option<Self> {
        THEMES.iter().find(|d| d.id == id).map(Self::from_def)
    }

    /// Look up a theme, falling back to Joker Dark for unknown ids (product behavior).
    pub fn get_or_default(id: &str) -> Self {
        Self::from_id(id).unwrap_or_else(Self::joker_dark)
    }

    /// Resolve the product's virtual `"auto"` theme id using the UI light/dark flag:
    /// light UI -> `warm-paper`, dark UI -> `soft-slate` (same as `resolveTermTheme`).
    pub fn resolve(id: &str, ui_light: bool) -> Self {
        if id == "auto" {
            Self::from_id(if ui_light { "warm-paper" } else { "soft-slate" })
                .expect("auto themes exist in the generated table")
        } else {
            Self::get_or_default(id)
        }
    }

    /// All product themes, in product order (Joker Dark first).
    pub fn all() -> Vec<Self> {
        THEMES.iter().map(Self::from_def).collect()
    }

    /// All product theme ids in product order.
    pub fn ids() -> Vec<&'static str> {
        THEMES.iter().map(|d| d.id).collect()
    }

    /// Parse `#rrggbb` / `rrggbb` into `0xRRGGBB`.
    pub fn parse_hex(hex: &str) -> Option<u32> {
        let clean = hex.trim().trim_start_matches('#');
        if clean.len() != 6 {
            return None;
        }
        u32::from_str_radix(clean, 16).ok()
    }

    /// Port of the product `buildSelectionColors` helper: dark themes with a dark selection
    /// color blend 35% of the cursor accent into the selection color; alpha is 0.42 (dark)
    /// or 0.45 (light).
    pub fn resolved_selection(&self) -> (u32, u8, u32) {
        let (mut r, mut g, mut b) = rgb_components(self.selection);
        let selection_fg = if self.dark { 0xf1f5f9 } else { 0x1e293b };
        if self.dark {
            let lum = 0.299 * f32::from(r) + 0.587 * f32::from(g) + 0.114 * f32::from(b);
            if lum < 115.0 {
                let (ar, ag, ab) = rgb_components(self.cursor);
                r = (f32::from(r) * 0.65 + f32::from(ar) * 0.35).round() as u8;
                g = (f32::from(g) * 0.65 + f32::from(ag) * 0.35).round() as u8;
                b = (f32::from(b) * 0.65 + f32::from(ab) * 0.35).round() as u8;
            }
            let alpha = (0.42_f32 * 255.0).round() as u8;
            (pack_rgb(r, g, b), alpha, selection_fg)
        } else {
            let alpha = (0.45_f32 * 255.0).round() as u8;
            (pack_rgb(r, g, b), alpha, selection_fg)
        }
    }

    /// Convert into the palette expected by `TerminalBinding::set_theme`.
    pub fn to_slint_theme(&self) -> slint_term::Theme {
        let (selection, selection_alpha, selection_text) = self.resolved_selection();
        slint_term::Theme {
            foreground: self.foreground,
            background: self.background,
            background_alpha: 255,
            cursor: self.cursor,
            cursor_text: self.background,
            selection,
            selection_alpha,
            selection_text: Some(selection_text),
            ansi: self.ansi,
            minimum_contrast: 1.0,
        }
    }
}

impl Default for TerminalTheme {
    fn default() -> Self {
        Self::joker_dark()
    }
}

fn rgb_components(color: u32) -> (u8, u8, u8) {
    (
        ((color >> 16) & 0xff) as u8,
        ((color >> 8) & 0xff) as u8,
        (color & 0xff) as u8,
    )
}

fn pack_rgb(r: u8, g: u8, b: u8) -> u32 {
    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

impl From<&TerminalTheme> for slint_term::Theme {
    fn from(theme: &TerminalTheme) -> Self {
        theme.to_slint_theme()
    }
}

impl From<TerminalTheme> for slint_term::Theme {
    fn from(theme: TerminalTheme) -> Self {
        theme.to_slint_theme()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joker_dark_matches_product_palette() {
        let t = TerminalTheme::joker_dark();
        assert_eq!(t.id, "joker-dark");
        assert_eq!(t.background, 0x0a0e13);
        assert_eq!(t.foreground, 0xd8e2ec);
        assert_eq!(t.cursor, 0x2dd4a7);
        assert_eq!(t.selection, 0x2dd4a7);
        assert_eq!(
            t.ansi,
            [
                0x0a0e13, 0xf87171, 0x4ade80, 0xfbbf24, 0x60a5fa, 0xc084fc, 0x2dd4bf, 0xd8e2ec,
                0x64748b, 0xfca5a5, 0x86efac, 0xfde047, 0x93c5fd, 0xd8b4fe, 0x5eead4, 0xf8fafc,
            ]
        );
        let s = t.to_slint_theme();
        assert_eq!(s.background, 0x0a0e13);
        assert_eq!(s.foreground, 0xd8e2ec);
        assert_eq!(s.ansi, t.ansi);
        assert_eq!(s.selection_alpha, 107);
        assert_eq!(s.selection_text, Some(0xf1f5f9));
        // Dark selection #2dd4a7 blends 35% with cursor #2dd4a7 -> itself.
        assert_eq!(s.selection, 0x2dd4a7);
    }

    #[test]
    fn theme_lookup_and_auto_resolution() {
        assert_eq!(TerminalTheme::all().len(), 28);
        assert_eq!(TerminalTheme::resolve("auto", false).id, "soft-slate");
        assert_eq!(TerminalTheme::resolve("auto", true).id, "warm-paper");
        assert_eq!(TerminalTheme::resolve("missing", false).id, "joker-dark");
        assert_eq!(
            TerminalTheme::from_id("dracula").unwrap().background,
            0x282a36
        );
        assert_eq!(TerminalTheme::from_id("nord").unwrap().foreground, 0xd8dee9);
        assert_eq!(TerminalTheme::parse_hex("#f87171"), Some(0xf87171));
        // Light themes use 0.45 alpha.
        let light = TerminalTheme::from_id("github-light").unwrap();
        assert!(!light.dark);
        assert_eq!(light.to_slint_theme().selection_alpha, 115);
    }
}
