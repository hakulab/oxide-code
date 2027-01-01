//! Deterministic intermediate SVG exporter for all `ox-tui` static and animated WebP previews.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use indoc::{formatdoc, indoc};
use ox_tui_previews::animated::{self, AnimatedPreviews};
use ox_tui_previews::preview_scenes::{self, StaticPreviews};

fn main() -> ExitCode {
    let only = match parse_only_arg(env::args().skip(1)) {
        Ok(only) => only,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    let out_dir = env::var_os("OX_PREVIEW_TMP_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(
            || env::temp_dir().join("ox").join("previews"),
            PathBuf::from,
        );

    if let Err(msg) = export_previews_to(&out_dir, only.as_deref()) {
        eprintln!("{msg}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn parse_only_arg(mut args: impl Iterator<Item = String>) -> Result<Option<String>, String> {
    let mut only = None;
    while let Some(arg) = args.next() {
        let value = if let Some(value) = arg.strip_prefix("--only=") {
            if value.is_empty() {
                return Err("usage: ox-tui-previews [--only <preview-stem>]".to_owned());
            }
            value.to_owned()
        } else if arg == "--only" {
            args.next()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "usage: ox-tui-previews [--only <preview-stem>]".to_owned())?
        } else {
            return Err(formatdoc! {"
                unexpected argument `{arg}`
                usage: ox-tui-previews [--only <preview-stem>]"
            });
        };

        if only.is_some() {
            return Err(indoc! {"
                duplicate `--only` argument
                usage: ox-tui-previews [--only <preview-stem>]"
            }
            .to_owned());
        }
        only = Some(value);
    }
    Ok(only)
}

fn export_previews_to(out_dir: &Path, only: Option<&str>) -> Result<(), String> {
    let (static_previews, animated_previews) = match only {
        Some(raw) => {
            let stem = normalize_preview_stem(raw);
            if let Some(static_preview) = preview_scenes::render_static_preview(stem) {
                (
                    StaticPreviews {
                        previews: vec![static_preview],
                    },
                    AnimatedPreviews {
                        previews: Vec::new(),
                    },
                )
            } else if let Some(animated_preview) = animated::render_animated_preview(stem) {
                (
                    StaticPreviews {
                        previews: Vec::new(),
                    },
                    AnimatedPreviews {
                        previews: vec![animated_preview],
                    },
                )
            } else {
                let available = available_preview_stems().join("\n  ");
                return Err(formatdoc! {"
                    unknown preview `{raw}`.
                    Available previews:
                      {available}"
                });
            }
        }
        None => (
            preview_scenes::render_static_previews(),
            animated::render_animated_previews(),
        ),
    };

    let static_dir = out_dir.join("previews/svg");
    let animated_dir = out_dir.join("animated");
    let animated_svg_dir = animated_dir.join("svg");

    if static_dir.exists() {
        fs::remove_dir_all(&static_dir).map_err(|err| {
            format!(
                "failed to remove old static SVG directory {}: {err}",
                static_dir.display()
            )
        })?;
    }
    fs::create_dir_all(&static_dir).map_err(|err| {
        format!(
            "failed to create static SVG directory {}: {err}",
            static_dir.display()
        )
    })?;

    if animated_dir.exists() {
        fs::remove_dir_all(&animated_dir).map_err(|err| {
            format!(
                "failed to remove old animated SVG directory {}: {err}",
                animated_dir.display()
            )
        })?;
    }
    fs::create_dir_all(&animated_svg_dir).map_err(|err| {
        format!(
            "failed to create animated SVG directory {}: {err}",
            animated_svg_dir.display()
        )
    })?;

    write_static_previews(out_dir, &static_dir, &static_previews)?;
    write_animated_previews(
        out_dir,
        &animated_dir,
        &animated_svg_dir,
        &animated_previews,
    )?;
    Ok(())
}

fn normalize_preview_stem(raw: &str) -> &str {
    let trimmed = raw.trim();
    let without_prefix = trimmed
        .strip_prefix("./docs/assets/")
        .or_else(|| trimmed.strip_prefix("docs/assets/"))
        .unwrap_or(trimmed);
    without_prefix
        .strip_suffix(".webp")
        .or_else(|| without_prefix.strip_suffix(".mp4"))
        .or_else(|| without_prefix.strip_suffix(".svg"))
        .unwrap_or(without_prefix)
}

fn available_preview_stems() -> Vec<String> {
    let mut stems = preview_scenes::static_preview_stems();
    stems.extend(
        animated::animated_preview_stems()
            .into_iter()
            .map(str::to_owned),
    );
    stems.sort();
    stems
}

fn write_static_previews(
    out_dir: &Path,
    static_dir: &Path,
    previews: &StaticPreviews,
) -> Result<(), String> {
    for (rel_path, svg) in &previews.previews {
        let out_path = static_dir.join(rel_path);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create static SVG parent directory {}: {err}",
                    parent.display()
                )
            })?;
        }
        fs::write(&out_path, svg).map_err(|err| {
            format!(
                "failed to write static preview SVG {}: {err}",
                out_path.display()
            )
        })?;
    }
    let static_manifest = previews.sha256_manifest();
    let manifest_path = out_dir.join("previews.sha256");
    fs::write(&manifest_path, &static_manifest).map_err(|err| {
        format!(
            "failed to write static preview manifest {}: {err}",
            manifest_path.display()
        )
    })?;
    println!(
        "Wrote {} static preview SVGs to {} ({} checksums)",
        previews.previews.len(),
        static_dir.display(),
        static_manifest.lines().count()
    );
    Ok(())
}

fn write_animated_previews(
    out_dir: &Path,
    animated_dir: &Path,
    animated_svg_dir: &Path,
    animated_previews: &AnimatedPreviews,
) -> Result<(), String> {
    let mut total_frames = 0usize;
    for preview in &animated_previews.previews {
        let preview_dir = animated_svg_dir.join(&preview.rel_stem);
        fs::create_dir_all(&preview_dir).map_err(|err| {
            format!(
                "failed to create animated preview directory {}: {err}",
                preview_dir.display()
            )
        })?;
        for (filename, svg) in &preview.frames {
            let frame_path = preview_dir.join(filename);
            fs::write(&frame_path, svg).map_err(|err| {
                format!(
                    "failed to write animated preview frame {}: {err}",
                    frame_path.display()
                )
            })?;
        }
        let manifest_path = preview_dir.join("manifest.txt");
        fs::write(&manifest_path, &preview.manifest).map_err(|err| {
            format!(
                "failed to write animated preview manifest {}: {err}",
                manifest_path.display()
            )
        })?;
        total_frames += preview.frames.len();
    }
    let index_path = animated_dir.join("index.txt");
    fs::write(&index_path, animated_previews.index_manifest()).map_err(|err| {
        format!(
            "failed to write animated preview index {}: {err}",
            index_path.display()
        )
    })?;
    let animated_manifest = animated_previews.sha256_manifest();
    let checksum_path = out_dir.join("animated-previews.sha256");
    fs::write(&checksum_path, &animated_manifest).map_err(|err| {
        format!(
            "failed to write animated preview checksums {}: {err}",
            checksum_path.display()
        )
    })?;
    println!(
        "Wrote {} animated previews ({total_frames} SVG frames) to {} ({} checksums)",
        animated_previews.previews.len(),
        animated_svg_dir.display(),
        animated_manifest.lines().count()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_only_arg_handles_valid_and_invalid_forms() {
        fn to_args(items: &[&str]) -> Vec<String> {
            items.iter().copied().map(str::to_owned).collect()
        }

        assert_eq!(parse_only_arg(to_args(&[]).into_iter()), Ok(None));
        assert_eq!(
            parse_only_arg(to_args(&["--only", "demo/ox-demo"]).into_iter()),
            Ok(Some("demo/ox-demo".to_owned()))
        );
        assert_eq!(
            parse_only_arg(to_args(&["--only=tui/command-palette"]).into_iter()),
            Ok(Some("tui/command-palette".to_owned()))
        );
        assert!(parse_only_arg(to_args(&["--only"]).into_iter()).is_err());
        assert!(parse_only_arg(to_args(&["--only="]).into_iter()).is_err());
        assert!(parse_only_arg(to_args(&["--only", ""]).into_iter()).is_err());
        assert!(
            parse_only_arg(
                to_args(&["--only", "demo/ox-demo", "--only=tui/inspector"]).into_iter()
            )
            .expect_err("duplicate --only must error")
            .contains("duplicate `--only`")
        );
        assert!(
            parse_only_arg(to_args(&["--unknown"]).into_iter())
                .expect_err("unexpected arg must error")
                .contains("unexpected argument `--unknown`")
        );
    }

    #[test]
    fn normalize_preview_stem_strips_prefixes_and_extensions() {
        assert_eq!(
            normalize_preview_stem("tui/command-palette"),
            "tui/command-palette"
        );
        assert_eq!(
            normalize_preview_stem("docs/assets/demo/ox-demo.mp4"),
            "demo/ox-demo"
        );
        assert_eq!(
            normalize_preview_stem("./docs/assets/themes/ansi.svg"),
            "themes/ansi"
        );
        assert_eq!(
            normalize_preview_stem("  tui/notice-bar.webp  "),
            "tui/notice-bar"
        );
    }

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

        export_previews_to(dir.path(), None).expect("full export must succeed");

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
                if let Some(poster) = frame_line.strip_prefix("# poster:") {
                    let poster = poster.trim();
                    assert!(
                        preview_dir.join(poster).is_file(),
                        "expected poster frame SVG {rel_stem}/{poster}"
                    );
                    continue;
                }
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

    #[test]
    fn export_previews_only_static_writes_single_svg_and_checksum() {
        let dir = tempfile::tempdir().expect("tempdir must be creatable");
        export_previews_to(dir.path(), Some("tui/command-palette.webp"))
            .expect("static --only export must succeed");

        let previews_sha = fs::read_to_string(dir.path().join("previews.sha256"))
            .expect("previews.sha256 must exist");
        let lines: Vec<&str> = previews_sha.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with("  tui/command-palette.svg"));
        assert!(
            dir.path()
                .join("previews/svg/tui/command-palette.svg")
                .is_file()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("animated/index.txt"))
                .expect("animated index.txt must exist"),
            ""
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("animated-previews.sha256"))
                .expect("animated-previews.sha256 must exist"),
            ""
        );
    }

    #[test]
    fn export_previews_only_animated_writes_single_preview_and_checksum() {
        let dir = tempfile::tempdir().expect("tempdir must be creatable");
        export_previews_to(dir.path(), Some("tui/compaction-card"))
            .expect("animated --only export must succeed");

        assert_eq!(
            fs::read_to_string(dir.path().join("previews.sha256"))
                .expect("previews.sha256 must exist"),
            ""
        );
        let animated_index = fs::read_to_string(dir.path().join("animated/index.txt"))
            .expect("animated index.txt must exist");
        assert_eq!(
            animated_index.lines().collect::<Vec<_>>(),
            vec!["tui/compaction-card 2"]
        );

        let animated_sha = fs::read_to_string(dir.path().join("animated-previews.sha256"))
            .expect("animated-previews.sha256 must exist");
        let lines: Vec<&str> = animated_sha.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with("  tui/compaction-card.webp"));
        assert!(
            dir.path()
                .join("animated/svg/tui/compaction-card/manifest.txt")
                .is_file()
        );
    }

    #[test]
    fn export_previews_only_theme_writes_single_svg_and_checksum() {
        let dir = tempfile::tempdir().expect("tempdir must be creatable");
        export_previews_to(dir.path(), Some("themes/ansi"))
            .expect("theme --only export must succeed");

        let previews_sha = fs::read_to_string(dir.path().join("previews.sha256"))
            .expect("previews.sha256 must exist");
        let lines: Vec<&str> = previews_sha.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with("  themes/ansi.svg"));
        assert!(dir.path().join("previews/svg/themes/ansi.svg").is_file());
    }

    #[test]
    fn export_previews_only_unknown_preserves_existing_exports() {
        let dir = tempfile::tempdir().expect("tempdir must be creatable");
        let existing_static = dir.path().join("previews/svg/existing.svg");
        let existing_animated = dir.path().join("animated/svg/existing/frame_001.svg");
        fs::create_dir_all(existing_static.parent().expect("existing static parent"))
            .expect("existing static dir must be creatable");
        fs::create_dir_all(
            existing_animated
                .parent()
                .expect("existing animated parent"),
        )
        .expect("existing animated dir must be creatable");
        fs::write(&existing_static, "keep-static").expect("existing static must be writable");
        fs::write(&existing_animated, "keep-animated").expect("existing animated must be writable");

        for invalid in ["tui/does-not-exist", "themes/ANSI", "themes/ ansi"] {
            let err = export_previews_to(dir.path(), Some(invalid))
                .expect_err("unknown preview stem must error");
            assert!(err.contains(&format!("unknown preview `{invalid}`")));
            assert!(err.contains("demo/ox-demo"));
            assert!(err.contains("tui/command-palette"));
        }

        assert_eq!(
            fs::read_to_string(&existing_static).expect("existing static must survive"),
            "keep-static"
        );
        assert_eq!(
            fs::read_to_string(&existing_animated).expect("existing animated must survive"),
            "keep-animated"
        );
    }
}
