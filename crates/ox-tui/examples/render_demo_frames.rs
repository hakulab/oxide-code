//! Deterministic SVG frame generator for the `ox-tui` 4K animated WebP demo.

#[path = "../tests/common/demo_frames.rs"]
mod demo_frames;

use std::fs;
use std::path::Path;

const OUTPUT_DIR: &str = "/tmp/ox/demo/frames";

fn main() {
    let out_dir = Path::new(OUTPUT_DIR);
    if out_dir.exists() {
        fs::remove_dir_all(out_dir).expect("old frame directory must be removable");
    }
    fs::create_dir_all(out_dir).expect("frame directory must be creatable");

    let demo = demo_frames::render_demo_frames();
    for (filename, svg) in &demo.frames {
        fs::write(out_dir.join(filename), svg).expect("frame SVG must be writable");
    }
    fs::write(out_dir.join("manifest.txt"), &demo.manifest).expect("manifest.txt must be writable");

    println!(
        "Wrote {} SVG frames to {OUTPUT_DIR} (sha256: {})",
        demo.frames.len(),
        demo.sha256().trim()
    );
}
