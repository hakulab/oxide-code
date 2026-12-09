//! Deterministic intermediate SVG exporter for all `ox-tui` static WebP previews and hero demo.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use ox_tui_previews::{demo_frames, preview_scenes};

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
    let demo_dir = out_dir.join("demo/frames");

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

    if demo_dir.exists() {
        fs::remove_dir_all(&demo_dir).expect("old demo frame directory must be removable");
    }
    fs::create_dir_all(&demo_dir).expect("demo frame directory must be creatable");

    let demo = demo_frames::render_demo_frames();
    for (filename, svg) in &demo.frames {
        fs::write(demo_dir.join(filename), svg).expect("demo frame SVG must be writable");
    }
    fs::write(demo_dir.join("manifest.txt"), &demo.manifest)
        .expect("manifest.txt must be writable");
    let demo_sha = demo.sha256();
    fs::write(out_dir.join("ox-demo.sha256"), &demo_sha).expect("ox-demo.sha256 must be writable");
    println!(
        "Wrote {} demo SVG frames to {} (sha256: {})",
        demo.frames.len(),
        demo_dir.display(),
        demo_sha.trim()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_previews_writes_svg_files_and_manifests() {
        let dir = tempfile::tempdir().expect("tempdir must be creatable");
        let stale_static = dir.path().join("previews/svg/stale.svg");
        let stale_demo = dir.path().join("demo/frames/stale.svg");
        fs::create_dir_all(stale_static.parent().expect("stale static parent"))
            .expect("stale static dir must be creatable");
        fs::create_dir_all(stale_demo.parent().expect("stale demo parent"))
            .expect("stale demo dir must be creatable");
        fs::write(&stale_static, "stale").expect("stale static file must be writable");
        fs::write(&stale_demo, "stale").expect("stale demo file must be writable");

        export_previews_to(dir.path());

        assert!(!stale_static.exists(), "stale static SVG must be cleared");
        assert!(!stale_demo.exists(), "stale demo SVG must be cleared");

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

        let demo_manifest = fs::read_to_string(dir.path().join("demo/frames/manifest.txt"))
            .expect("demo manifest.txt must exist");
        assert_ne!(demo_manifest, "");
        for line in demo_manifest.lines() {
            let filename = line
                .split_whitespace()
                .next()
                .expect("demo manifest line must contain frame filename");
            assert!(
                dir.path().join("demo/frames").join(filename).is_file(),
                "expected demo frame SVG {filename}"
            );
        }

        let demo_sha = fs::read_to_string(dir.path().join("ox-demo.sha256"))
            .expect("ox-demo.sha256 must exist");
        assert_eq!(demo_sha.trim().len(), 64);
    }
}
