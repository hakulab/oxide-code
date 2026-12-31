//! Deterministic intermediate-SVG SHA-256 parity tests for `ox-tui` WebP previews.

use std::fs;
use std::path::{Path, PathBuf};

use ox_tui_previews::{
    SHOWCASE_MODEL_ANTHROPIC, SHOWCASE_MODEL_OPENAI, animated, preview_scenes, showcase_model,
};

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

    assert_demo_frames(&animated_previews);
    assert_feature_animated_frames(&animated_previews);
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

fn assert_demo_frames(animated_previews: &animated::AnimatedPreviews) {
    let demo = animated_previews
        .get("demo/ox-demo")
        .expect("demo/ox-demo animated preview must exist");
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
    assert!(
        demo.poster_frame.is_some(),
        "expected demo/ox-demo to designate an explicit poster frame"
    );
    assert!(
        demo.frames
            .iter()
            .any(|(_, svg)| svg.contains("Session rule:") && svg.contains("Allow in this session")),
        "expected demo/ox-demo to showcase the 4-option permission overlay with session rule"
    );
    assert!(
        demo.frames
            .iter()
            .any(|(_, svg)| svg.contains("Update Nix flake inputs") && svg.contains("● live")),
        "expected demo/ox-demo Act 1 to showcase cross-project daemon /resume with live badges"
    );
    let anthropic_name = showcase_model(SHOWCASE_MODEL_ANTHROPIC).display_name();
    let openai_name = showcase_model(SHOWCASE_MODEL_OPENAI).display_name();
    assert!(
        demo.frames.iter().any(|(_, svg)| {
            svg.contains("Also audit diff")
                && svg.contains(anthropic_name)
                && svg.contains(openai_name)
        }),
        "expected demo/ox-demo Act 4 to showcase pending steering and multi-model background subagents"
    );
    assert!(
        demo.frames
            .iter()
            .any(|(_, svg)| svg.contains("subagent: reviewer")),
        "expected demo/ox-demo Act 4 to peek the reviewer subagent live transcript"
    );
    assert!(
        demo.frames
            .iter()
            .any(|(_, svg)| svg.contains("[Working]") && svg.contains("plugin/tests.rs")),
        "expected demo/ox-demo Act 5 to showcase the /diff sidebar"
    );
    assert!(
        demo.frames
            .iter()
            .any(|(_, svg)| svg.contains("Side: Timeout") && svg.contains("Does Timeout retry")),
        "expected demo/ox-demo Act 5 to showcase the /side chat pane"
    );
    assert!(
        demo.frames
            .iter()
            .any(|(_, svg)| svg.contains("Top Models"))
            && demo
                .frames
                .iter()
                .any(|(_, svg)| svg.contains("Context Breakdown")),
        "expected demo/ox-demo Act 6 to showcase /stats Overview and Context Breakdown tabs"
    );
}

fn assert_feature_animated_frames(animated_previews: &animated::AnimatedPreviews) {
    let compaction_card = animated_previews
        .get("tui/compaction-card")
        .expect("tui/compaction-card animated preview must exist");
    assert!(
        compaction_card
            .frames
            .iter()
            .any(|(_, svg)| svg.contains("Compaction summary")
                && svg.contains("Ctrl+O or click to expand"))
            && compaction_card
                .frames
                .iter()
                .any(|(_, svg)| svg.contains("per-session rule caching")),
        "expected compaction-card preview to animate collapsed and expanded states"
    );

    let notice_bar = animated_previews
        .get("tui/notice-bar")
        .expect("tui/notice-bar animated preview must exist");
    assert!(
        notice_bar
            .frames
            .iter()
            .any(|(_, svg)| svg.contains("(+2)"))
            && notice_bar
                .frames
                .iter()
                .any(|(_, svg)| svg.contains("(+1)"))
            && notice_bar
                .frames
                .iter()
                .any(|(_, svg)| svg.contains("Queued /compact") && svg.contains("Esc to cancel"))
            && notice_bar
                .frames
                .iter()
                .any(|(_, svg)| !svg.contains("ox-plugin-mcp")
                    && !svg.contains("Copied last")
                    && !svg.contains("Queued /compact")),
        "expected notice-bar preview to animate (+2) -> (+1) -> queued /compact -> cleared"
    );

    let inspector = animated_previews
        .get("tui/inspector")
        .expect("tui/inspector animated preview must exist");
    assert!(
        inspector
            .frames
            .iter()
            .any(|(_, svg)| svg.contains("permission denied")),
        "expected inspector preview to expand error diagnostics"
    );

    let task_strip = animated_previews
        .get("tui/task-strip")
        .expect("tui/task-strip animated preview must exist");
    assert!(
        task_strip
            .frames
            .iter()
            .any(|(_, svg)| svg.contains("1 more"))
            && task_strip
                .frames
                .iter()
                .any(|(_, svg)| svg.contains("2 more")),
        "expected task-strip preview to show overflow scroll indicators"
    );
    assert!(
        task_strip
            .frames
            .iter()
            .any(|(_, svg)| svg.contains("crates/ox-tui/src/app/tasks.rs")),
        "expected task-strip preview to render the focused subagent transcript frame after Enter"
    );
}
