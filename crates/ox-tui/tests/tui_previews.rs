//! Deterministic intermediate-SVG SHA-256 parity tests for `ox-tui` WebP previews and hero demo.

#[path = "common/cursor_backend.rs"]
mod cursor_backend;

#[path = "common/demo_frames.rs"]
mod demo_frames;

#[path = "common/preview_scenes.rs"]
mod preview_scenes;

#[path = "common/statusline_helper.rs"]
mod statusline_helper;

use std::fs;
use std::path::{Path, PathBuf};

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn workspace_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("crates/ox-tui must live two levels below workspace root")
        .to_path_buf()
}

fn assert_checksum(path: &Path, actual: &str) {
    let path_display = path.display();
    let expected = fs::read_to_string(path).unwrap_or_else(|err| {
        panic!(
            "missing preview checksum at {path_display} ({err}). Run \
             `./scripts/render-previews.nu` to regenerate WebP previews and checksums together"
        )
    });
    assert_eq!(
        actual, expected,
        "preview intermediate-SVG checksum out of date at {path_display}. Run \
         `./scripts/render-previews.nu` to regenerate WebP previews and checksums together"
    );
}

#[test]
fn static_webp_previews_are_up_to_date() {
    let assets_dir = workspace_root().join("docs/assets");
    let previews = preview_scenes::render_static_previews();

    assert_checksum(
        &tests_dir().join("previews.sha256"),
        &previews.sha256_manifest(),
    );

    for (rel_svg, _) in &previews.previews {
        let rel_webp = rel_svg
            .strip_suffix(".svg")
            .map(|stem| format!("{stem}.webp"))
            .expect("preview relative path must end with .svg");
        let webp_path = assets_dir.join(&rel_webp);
        assert!(
            webp_path.is_file(),
            "missing rendered WebP preview at {}. Run `./scripts/render-previews.nu`",
            webp_path.display()
        );
    }
}

#[test]
fn demo_webp_frames_are_up_to_date() {
    let demo_dir = workspace_root().join("docs/assets/demo");
    let demo = demo_frames::render_demo_frames();
    let actual = demo.sha256();

    assert_checksum(&tests_dir().join("ox-demo.sha256"), &actual);

    let nerd_frames = [
        "\u{ee06}", "\u{ee07}", "\u{ee08}", "\u{ee09}", "\u{ee0a}", "\u{ee0b}",
    ];
    let busy_frames: Vec<&str> = demo
        .frames
        .iter()
        .map(|(_, svg)| svg.as_str())
        .filter(|svg| svg.contains("Thinking...") || svg.contains("Running "))
        .collect();
    assert!(
        busy_frames.len() >= nerd_frames.len(),
        "expected animated busy frames, got {}",
        busy_frames.len()
    );
    for (idx, expected_glyph) in nerd_frames.iter().enumerate() {
        assert!(
            busy_frames[idx].contains(expected_glyph),
            "expected busy frame {idx} to contain {expected_glyph:?}"
        );
    }
    assert!(
        busy_frames.iter().any(|svg| svg.contains("(0s)"))
            && busy_frames.iter().any(|svg| svg.contains("(9s)")),
        "expected elapsed turn seconds to advance from (0s) to (9s) across busy demo frames"
    );

    let webp_path = demo_dir.join("ox-demo.webp");
    assert!(
        webp_path.is_file(),
        "missing rendered animated demo at {}. Run `./scripts/render-previews.nu`",
        webp_path.display()
    );
}
