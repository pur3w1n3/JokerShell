mod font_build;
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:ui={dir}/ui");
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=fonts");
    println!("cargo:rerun-if-changed=font_build.rs");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for (file, style) in [
        ("Regular", "Regular"),
        ("Bold", "Bold"),
        ("Italic", "Italic"),
        ("BoldItalic", "Bold Italic"),
    ] {
        let bytes = std::fs::read(format!("{dir}/fonts/JetBrainsMono-{file}.ttf")).unwrap();
        std::fs::write(
            out.join(format!("Mono-{file}.ttf")),
            font_build::alias(&bytes, style),
        )
        .unwrap();
    }
    std::fs::write(
        out.join("font_family.rs"),
        format!(
            "pub const BUNDLED_FONT_FAMILY: &str = {:?};",
            font_build::FAMILY
        ),
    )
    .unwrap();
}
