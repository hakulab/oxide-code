//! Deterministic intermediate SVG exporter for all `ox-tui` static WebP previews and hero demo.

#[path = "../tests/common/demo_frames.rs"]
mod demo_frames;

#[path = "../tests/common/preview_scenes.rs"]
mod preview_scenes;

use std::fs;
use std::path::Path;

const STATIC_DIR: &str = "/tmp/ox/previews/svg";
const DEMO_DIR: &str = "/tmp/ox/demo/frames";

fn main() {
    let static_dir = Path::new(STATIC_DIR);
    if static_dir.exists() {
        fs::remove_dir_all(static_dir).expect("old static SVG directory must be removable");
    }
    fs::create_dir_all(static_dir).expect("static SVG directory must be creatable");

    let previews = preview_scenes::render_static_previews();
    for (rel_path, svg) in &previews.previews {
        let out_path = static_dir.join(rel_path);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).expect("static SVG parent directory must be creatable");
        }
        fs::write(&out_path, svg).expect("static preview SVG must be writable");
    }
    println!(
        "Wrote {} static preview SVGs to {STATIC_DIR} ({} checksums)",
        previews.previews.len(),
        previews.sha256_manifest().lines().count()
    );

    let demo_dir = Path::new(DEMO_DIR);
    if demo_dir.exists() {
        fs::remove_dir_all(demo_dir).expect("old demo frame directory must be removable");
    }
    fs::create_dir_all(demo_dir).expect("demo frame directory must be creatable");

    let demo = demo_frames::render_demo_frames();
    for (filename, svg) in &demo.frames {
        fs::write(demo_dir.join(filename), svg).expect("demo frame SVG must be writable");
    }
    fs::write(demo_dir.join("manifest.txt"), &demo.manifest)
        .expect("manifest.txt must be writable");
    println!(
        "Wrote {} demo SVG frames to {DEMO_DIR} (sha256: {})",
        demo.frames.len(),
        demo.sha256().trim()
    );
}
