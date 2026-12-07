//! 视觉资产完整性测试（docs/06）：6 状态吉祥物 × 明/暗 × 4 尺寸 + 图标集 + 主题 token。
//!
//! 由 v1 视觉资产测试迁入：Slint UI 已归档，
//! 但 `assets/` 仍是当前 Tauri 前端使用的视觉资产，校验不能丢。

use std::path::PathBuf;

fn assets_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../assets")
}

#[test]
fn mascot_svg_all_states_and_variants() {
    let dir = assets_dir().join("mascot/svg");
    let states = [
        "welcome", "thinking", "busy", "success", "confused", "cheer",
    ];
    for state in states {
        for variant in ["dark", "light"] {
            let path = dir.join(format!("{state}-{variant}.svg"));
            assert!(path.exists(), "缺少吉祥物 SVG: {}", path.display());
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("<svg") && text.contains("viewBox=\"0 0 100 100\""));
        }
    }
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 12);
}

#[test]
fn mascot_png_all_sizes() {
    let dir = assets_dir().join("mascot/png");
    let states = [
        "welcome", "thinking", "busy", "success", "confused", "cheer",
    ];
    let mut count = 0;
    for state in states {
        for variant in ["dark", "light"] {
            for size in [32, 64, 128, 256] {
                let path = dir.join(format!("{state}-{variant}-{size}.png"));
                assert!(path.exists(), "缺少吉祥物 PNG: {}", path.display());
                let bytes = std::fs::read(&path).unwrap();
                // PNG magic
                assert_eq!(&bytes[..4], &[0x89, b'P', b'N', b'G']);
                count += 1;
            }
        }
    }
    assert_eq!(count, 48);
}

#[test]
fn theme_tokens_valid_json_and_required_keys() {
    let dir = assets_dir().join("themes");
    for name in ["dark", "light", "high-contrast"] {
        let path = dir.join(format!("{name}.json"));
        let text = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        let tokens = &json["tokens"];
        for key in [
            "bg", "panel", "border", "text", "primary", "accent", "success", "warning", "error",
        ] {
            assert!(tokens[key].is_string(), "主题 {name} 缺少 token {key}");
        }
    }
}

#[test]
fn icon_set_linear_stroke() {
    let dir = assets_dir().join("icons");
    let icons = [
        "connection",
        "terminal",
        "folder",
        "upload",
        "download",
        "transfer",
        "forward",
        "ai",
        "settings",
        "search",
        "refresh",
        "close",
    ];
    for name in icons {
        let path = dir.join(format!("{name}.svg"));
        assert!(path.exists(), "缺少图标: {}", path.display());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("stroke-width=\"1.5\""),
            "图标 {name} 应为 1.5px 线性描边"
        );
    }
}
