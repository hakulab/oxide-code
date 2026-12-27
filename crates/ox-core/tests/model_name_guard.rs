//! Guard against hardcoded real model literals leaking into model-agnostic tests and snapshots.

use std::fs;
use std::path::{Path, PathBuf};

const FORBIDDEN_MODEL_PREFIXES: &[&str] = &["claude-", "gpt-", "gemini-"];

const ALLOWED_MODEL_AWARE_FILES: &[&str] = &[
    "crates/ox-core/src/client/anthropic/tests.rs",
    "crates/ox-core/src/client/google/tests.rs",
    "crates/ox-core/src/client/openai/tests.rs",
    "crates/ox-core/tests/model_name_guard.rs",
    // Validated directly against `ModelCatalog::builtin()` by `showcase_model`.
    "crates/ox-tui-previews/src/lib.rs",
    // Generates deterministic documentation HTML report previews with showcase model names.
    "plugins/ox-plugin-stats/examples/render_preview_html.rs",
];

#[test]
fn workspace_sources_and_snapshots_use_synthetic_model_names_outside_allowlist() {
    let root = workspace_root();

    for allowed in ALLOWED_MODEL_AWARE_FILES {
        assert!(
            root.join(allowed).is_file(),
            "stale allowlist entry `{allowed}` does not exist on disk"
        );
    }

    let mut files = Vec::new();
    for top_dir in ["crates", "plugins"] {
        collect_scanned_files(&root.join(top_dir), &mut files);
    }
    files.sort();
    assert!(!files.is_empty(), "expected workspace .rs and .snap files");

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .expect("scanned file must be under workspace root")
            .to_string_lossy();

        if ALLOWED_MODEL_AWARE_FILES.contains(&rel.as_ref()) {
            continue;
        }

        let is_rust = path.extension().is_some_and(|ext| ext == "rs");
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));

        for (idx, line) in content.lines().enumerate() {
            if is_rust && line.trim_start().starts_with("//") {
                continue;
            }
            if let Some(prefix) = find_forbidden_prefix(line) {
                let line_num = idx + 1;
                violations.push(format!(
                    "{rel}:{line_num}: matched `{prefix}` in `{}`",
                    line.trim()
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "hardcoded real model names found outside ALLOWED_MODEL_AWARE_FILES. Use \
         `ox_core::test_support::TEST_MODEL` (`\"test-model\"`) for model-agnostic tests:\n{}",
        violations.join("\n")
    );
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/ox-core must live two levels below workspace root")
        .to_path_buf()
}

fn collect_scanned_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("failed to read directory {}: {err}", dir.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "target") {
                continue;
            }
            collect_scanned_files(&path, out);
        } else if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("rs" | "snap")
        ) {
            out.push(path);
        }
    }
}

fn find_forbidden_prefix(line: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    FORBIDDEN_MODEL_PREFIXES
        .iter()
        .copied()
        .find(|prefix| contains_prefix_at_boundary(&lower, prefix))
}

fn contains_prefix_at_boundary(lower: &str, prefix: &str) -> bool {
    let bytes = lower.as_bytes();
    lower
        .match_indices(prefix)
        .any(|(idx, _)| idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric())
}

#[test]
fn find_forbidden_prefix_respects_leading_alphanumeric_boundary() {
    assert_eq!(find_forbidden_prefix(r#"model = "gpt-5""#), Some("gpt-"));
    assert_eq!(find_forbidden_prefix("openai/gpt-4o"), Some("gpt-"));
    assert_eq!(find_forbidden_prefix("claude-sonnet-4"), Some("claude-"));
    assert_eq!(find_forbidden_prefix("gemini-2.5-pro"), Some("gemini-"));
    assert_eq!(
        find_forbidden_prefix(r#"headers.insert("ChatGPT-Account-Id", id);"#),
        None
    );
}
