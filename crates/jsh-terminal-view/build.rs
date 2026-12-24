use std::path::PathBuf;

fn main() {
    // slint-term exports its `ui/` directory through `links = "slint_term_ui"` + `cargo:ui=...`.
    let upstream_ui = std::env::var_os("DEP_SLINT_TERM_UI_UI")
        .expect("slint-term must expose DEP_SLINT_TERM_UI_UI (links = slint_term_ui)");
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo"),
    );
    let ui_dir = manifest_dir.join("ui");

    // Downstream crates (desktop) read DEP_JSH_TERMINAL_VIEW_UI from this crate's build
    // script and add it to slint_build::CompilerConfiguration::with_include_paths, together
    // with DEP_SLINT_TERM_UI_UI (needed by `import ... from "terminal.slint"`).
    println!("cargo:ui={}", ui_dir.display());
    println!("cargo:rerun-if-changed=ui/terminal_view.slint");
    println!("cargo:rerun-if-changed=ui/terminal_demo.slint");
    println!("cargo:rerun-if-env-changed=DEP_SLINT_TERM_UI_UI");
    println!("cargo:rerun-if-env-changed=SLINT_STYLE");
    println!("cargo:rerun-if-env-changed=SLINT_SCALE_FACTOR");

    let config = slint_build::CompilerConfiguration::new()
        .with_include_paths(vec![PathBuf::from(upstream_ui), ui_dir.clone()]);

    // Compile the demo root which imports `TerminalView` from "terminal_view.slint" and
    // defines `TerminalDemoWindow`. `ui/terminal_view.slint` remains the public reusable
    // component file for desktop windows.
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let dependencies = slint_build::compile_with_output_path(
        "ui/terminal_demo.slint",
        out_dir.join("terminal_demo.rs"),
        config,
    )
    .expect("compile slint terminal view UI");
    for dependency in dependencies {
        println!("cargo:rerun-if-changed={}", dependency.display());
    }
}
