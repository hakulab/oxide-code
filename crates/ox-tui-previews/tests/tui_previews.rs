//! Deterministic intermediate-SVG SHA-256 parity tests for `ox-tui` WebP previews.

use std::fs;
use std::path::{Path, PathBuf};

use ox_tui_previews::{animated, preview_scenes};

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
fn animated_webp_previews_are_up_to_date() {
    let assets_dir = workspace_root().join("docs/assets");
    let animated_previews = animated::render_animated_previews();

    assert_checksum(
        &tests_dir().join("animated-previews.sha256"),
        &animated_previews.sha256_manifest(),
    );

    for preview in &animated_previews.previews {
        let webp_path = assets_dir.join(format!("{}.webp", preview.rel_stem));
        assert!(
            webp_path.is_file(),
            "missing rendered animated WebP preview at {}. Run `./scripts/render-previews.nu`",
            webp_path.display()
        );
    }

    for extra in ["demo/ox-demo.mp4", "demo/ox-demo-poster.webp"] {
        let path = assets_dir.join(extra);
        let len = fs::metadata(&path)
            .unwrap_or_else(|err| {
                panic!(
                    "missing rendered demo asset at {} ({err}). Run `./scripts/render-previews.nu`",
                    path.display()
                )
            })
            .len();
        assert!(
            len > 0,
            "rendered demo asset at {} must be non-empty. Run `./scripts/render-previews.nu`",
            path.display()
        );
    }
}

fn workspace_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("crates/ox-tui-previews must live two levels below workspace root")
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

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}
