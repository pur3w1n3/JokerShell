//! Shared, offline font resources for terminal rendering and host UI registration.
//! The private family avoids selecting a same-named system installation.
include!(concat!(env!("OUT_DIR"), "/font_family.rs"));
/// The original font's copyright and OFL license, to retain with distributed resources.
pub const BUNDLED_FONT_LICENSE: &str = include_str!("../fonts/OFL.txt");
/// Regular, bold, italic, and bold italic, with identical outlines to the bundled sources.
pub fn bundled_font_data() -> [&'static [u8]; 4] {
    [
        include_bytes!(concat!(env!("OUT_DIR"), "/Mono-Regular.ttf")),
        include_bytes!(concat!(env!("OUT_DIR"), "/Mono-Bold.ttf")),
        include_bytes!(concat!(env!("OUT_DIR"), "/Mono-Italic.ttf")),
        include_bytes!(concat!(env!("OUT_DIR"), "/Mono-BoldItalic.ttf")),
    ]
}
#[cfg(test)]
#[path = "../font_build.rs"]
mod build;
#[cfg(test)]
mod tests {
    use super::*;
    use cosmic_text::fontdb::{Database, Family, Query, Style, Weight};
    #[test]
    fn shared_fonts_select_all_four_private_faces_and_have_valid_checksums() {
        let mut db = Database::new();
        for bytes in bundled_font_data() {
            assert_eq!(build::checksum(bytes), 0xb1b0afba);
            db.load_font_data(bytes.to_vec());
        }
        assert_eq!(db.faces().count(), 4);
        for (weight, style) in [
            (Weight::NORMAL, Style::Normal),
            (Weight::BOLD, Style::Normal),
            (Weight::NORMAL, Style::Italic),
            (Weight::BOLD, Style::Italic),
        ] {
            let id = db
                .query(&Query {
                    families: &[Family::Name(BUNDLED_FONT_FAMILY)],
                    weight,
                    style,
                    ..Default::default()
                })
                .unwrap();
            let face = db.face(id).unwrap();
            assert_eq!((face.weight, face.style), (weight, style));
            assert!(
                face.families
                    .iter()
                    .all(|(name, _)| name == BUNDLED_FONT_FAMILY)
            );
        }
        assert!(
            db.query(&Query {
                families: &[Family::Name("JetBrains Mono")],
                ..Default::default()
            })
            .is_none()
        );
    }
    #[test]
    fn aliasing_preserves_glyph_tables_and_is_reproducible() {
        let original = include_bytes!("../fonts/JetBrainsMono-Regular.ttf");
        let converted = build::alias(original, "Regular");
        assert_eq!(converted, bundled_font_data()[0]);
        let count = u16::from_be_bytes(original[4..6].try_into().unwrap()) as usize;
        for i in 0..count {
            let at = 12 + i * 16;
            let tag = &original[at..at + 4];
            if tag == b"name" || tag == b"head" {
                continue;
            }
            let offset = u32::from_be_bytes(original[at + 8..at + 12].try_into().unwrap()) as usize;
            let length =
                u32::from_be_bytes(original[at + 12..at + 16].try_into().unwrap()) as usize;
            assert_eq!(
                &original[offset..offset + length],
                &converted[offset..offset + length],
                "{tag:?}"
            );
        }
    }
}
