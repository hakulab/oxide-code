//! Deterministic intermediate SVG exporter for all `ox-tui` static WebP previews and hero demo.

#[path = "../tests/common/cursor_backend.rs"]
mod cursor_backend;

#[path = "../tests/common/demo_frames.rs"]
mod demo_frames;

#[path = "../tests/common/preview_scenes.rs"]
mod preview_scenes;

#[path = "../tests/common/statusline_helper.rs"]
mod statusline_helper;

use std::env;
use std::fs;
use std::path::PathBuf;

const DEFAULT_TMP_ROOT: &str = "/tmp/ox";

fn main() {
    let tmp_root = env::var_os("OX_PREVIEW_TMP_DIR")
        .map_or_else(|| PathBuf::from(DEFAULT_TMP_ROOT), PathBuf::from);
    let static_dir = tmp_root.join("previews/svg");
    let demo_dir = tmp_root.join("demo/frames");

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
    fs::write(tmp_root.join("previews.sha256"), &static_manifest)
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
    fs::write(tmp_root.join("ox-demo.sha256"), &demo_sha).expect("ox-demo.sha256 must be writable");
    println!(
        "Wrote {} demo SVG frames to {} (sha256: {})",
        demo.frames.len(),
        demo_dir.display(),
        demo_sha.trim()
    );
}
