//! Deterministic intermediate SVG exporter for all `ox-tui` static and animated WebP previews.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use ox_tui_previews::{animated, preview_scenes};

fn main() {
    let out_dir = env::var_os("OX_PREVIEW_TMP_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(
            || env::temp_dir().join("ox").join("previews"),
            PathBuf::from,
        );
    export_previews_to(&out_dir);
}

fn export_previews_to(out_dir: &Path) {
    let static_dir = out_dir.join("previews/svg");
    let animated_dir = out_dir.join("animated");
    let animated_svg_dir = animated_dir.join("svg");

    if static_dir.exists() {
        fs::remove_dir_all(&static_dir).expect("old static SVG directory must be removable");
    }
    fs::create_dir_all(&static_dir).expect("static SVG directory must be creatable");

    let previews = preview_scenes::render_static_previews();
    for (rel_path, svg) in &previews.previews {
        let out_path = static_dir.join(rel_path);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).expect("static SVG parent directory must be creatable");
        }
        fs::write(&out_path, svg).expect("static preview SVG must be writable");
    }
    let static_manifest = previews.sha256_manifest();
    fs::write(out_dir.join("previews.sha256"), &static_manifest)
        .expect("previews.sha256 must be writable");
    println!(
        "Wrote {} static preview SVGs to {} ({} checksums)",
        previews.previews.len(),
        static_dir.display(),
        static_manifest.lines().count()
    );

    if animated_dir.exists() {
        fs::remove_dir_all(&animated_dir).expect("old animated SVG directory must be removable");
    }
    fs::create_dir_all(&animated_svg_dir).expect("animated SVG directory must be creatable");

    let animated_previews = animated::render_animated_previews();
    let mut total_frames = 0usize;
    for preview in &animated_previews.previews {
        let preview_dir = animated_svg_dir.join(&preview.rel_stem);
        fs::create_dir_all(&preview_dir).expect("animated preview frame dir must be creatable");
        for (filename, svg) in &preview.frames {
            fs::write(preview_dir.join(filename), svg)
                .expect("animated preview frame SVG must be writable");
        }
        fs::write(preview_dir.join("manifest.txt"), &preview.manifest)
            .expect("animated preview manifest.txt must be writable");
        total_frames += preview.frames.len();
    }
    fs::write(
        animated_dir.join("index.txt"),
        animated_previews.index_manifest(),
    )
    .expect("animated index.txt must be writable");
    let animated_manifest = animated_previews.sha256_manifest();
    fs::write(out_dir.join("animated-previews.sha256"), &animated_manifest)
        .expect("animated-previews.sha256 must be writable");
    println!(
        "Wrote {} animated previews ({total_frames} SVG frames) to {} ({} checksums)",
        animated_previews.previews.len(),
        animated_svg_dir.display(),
        animated_manifest.lines().count()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_previews_writes_svg_files_and_manifests() {
        let dir = tempfile::tempdir().expect("tempdir must be creatable");
        let stale_static = dir.path().join("previews/svg/stale.svg");
        let stale_animated = dir.path().join("animated/svg/stale/frame_001.svg");
        fs::create_dir_all(stale_static.parent().expect("stale static parent"))
            .expect("stale static dir must be creatable");
        fs::create_dir_all(stale_animated.parent().expect("stale animated parent"))
            .expect("stale animated dir must be creatable");
        fs::write(&stale_static, "stale").expect("stale static file must be writable");
        fs::write(&stale_animated, "stale").expect("stale animated file must be writable");

        export_previews_to(dir.path());

        assert!(!stale_static.exists(), "stale static SVG must be cleared");
        assert!(
            !stale_animated.exists(),
            "stale animated SVG must be cleared"
        );

        let previews_sha = fs::read_to_string(dir.path().join("previews.sha256"))
            .expect("previews.sha256 must exist");
        assert_ne!(previews_sha, "");
        for line in previews_sha.lines() {
            let rel_path = line
                .split_once("  ")
                .map(|(_, path)| path)
                .expect("manifest line must contain two-space separator");
            assert!(
                dir.path().join("previews/svg").join(rel_path).is_file(),
                "expected static preview SVG for {rel_path}"
            );
        }

        let animated_index = fs::read_to_string(dir.path().join("animated/index.txt"))
            .expect("animated index.txt must exist");
        assert_ne!(animated_index, "");
        for line in animated_index.lines() {
            let mut parts = line.split_whitespace();
            let rel_stem = parts
                .next()
                .expect("animated index line must contain rel_stem");
            let zoom: u8 = parts
                .next()
                .expect("animated index line must contain zoom")
                .parse()
                .expect("animated index zoom must parse as u8");
            assert!(zoom >= 1, "animated zoom must be positive");

            let preview_dir = dir.path().join("animated/svg").join(rel_stem);
            let frame_manifest = fs::read_to_string(preview_dir.join("manifest.txt"))
                .expect("animated manifest.txt must exist");
            assert_ne!(frame_manifest, "");
            for frame_line in frame_manifest.lines() {
                let filename = frame_line
                    .split_whitespace()
                    .next()
                    .expect("frame manifest line must contain frame filename");
                assert!(
                    preview_dir.join(filename).is_file(),
                    "expected animated frame SVG {rel_stem}/{filename}"
                );
            }
        }

        let animated_sha = fs::read_to_string(dir.path().join("animated-previews.sha256"))
            .expect("animated-previews.sha256 must exist");
        assert_eq!(
            animated_sha.lines().count(),
            animated_index.lines().count(),
            "animated checksum manifest must match index entries"
        );
    }
}
