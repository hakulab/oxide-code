//! `edit` tool for targeted text replacement in files with BOM / CRLF preservation, atomic edit
//! batches, and unified diff display blocks.

use std::os::unix::fs::PermissionsExt as _;

use ox_protocol::plugin::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::display::build_diff_display;
use crate::{
    StagedPreEdit, ToolContext, ToolError, ToolOutput, WriteTarget, commit_tracked_write,
    parse_args, resolve_non_empty_path,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    edits: Vec<EditOp>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditOp {
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

struct ResolvedSpan {
    start: usize,
    end: usize,
    new_text: String,
}

/// Returns the manifest definition for the `edit` tool.
pub(crate) fn spec() -> ToolDefinition {
    ToolDefinition {
        name: "edit".to_owned(),
        description: "Replace text in a file with an atomic batch of non-overlapping edits matched against the original file. Editing requires a prior read or write of the current version.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to edit (relative to cwd or absolute)."
                },
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_text": {
                                "type": "string",
                                "description": "Substring to find and replace."
                            },
                            "new_text": {
                                "type": "string",
                                "description": "Replacement text."
                            },
                            "replace_all": {
                                "type": "boolean",
                                "description": "When true, replace every non-overlapping occurrence of old_text. Defaults to false, which requires a unique match."
                            }
                        },
                        "required": ["old_text", "new_text"],
                        "additionalProperties": false
                    },
                    "description": "Non-empty atomic batch of non-overlapping edits matched against the original file."
                }
            },
            "required": ["path", "edits"],
            "additionalProperties": false
        }),
        deferred: false,
        read_only: false,
        parallel_safe: false,
        backgroundable: false,
        subagent_only: false,
        display_arg: Some("path".to_owned()),
    }
}

/// Applies an atomic batch of non-overlapping edits to a tracked file, preserving BOM and line
/// endings, then updates `ctx.file_tracker`.
pub(crate) async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: EditArgs = parse_args(args)?;

    let resolved = resolve_non_empty_path(ctx, &args.path)?;
    validate_edits(&args.edits)?;
    ctx.check_write(&resolved, &args.path)?;

    let mutation = ctx.file_tracker.lock_mutations().await;
    let write_path =
        ctx.file_tracker
            .check_unchanged(ctx.session_id.as_deref(), &resolved, &args.path)?;
    ctx.check_write(&write_path, &args.path)?;

    let raw_content = tokio::fs::read_to_string(&write_path)
        .await
        .map_err(|err| ToolError::path_io(&args.path, err))?;
    let (has_bom, body) = match raw_content.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, raw_content.as_str()),
    };
    let eol = detect_line_ending(body);
    let lf_body = body.replace("\r\n", "\n");

    let mut spans = Vec::with_capacity(args.edits.len());
    for (idx, op) in args.edits.iter().enumerate() {
        let matched = match_edit_op(&lf_body, op, &args.path, idx)?;
        spans.extend(matched);
    }
    let count = args.edits.len();
    let summary = format!("Applied {count} edit(s) in {}", args.path);

    spans.sort_unstable_by_key(|span| (span.start, span.end));
    for pair in spans.windows(2) {
        if pair[1].start < pair[0].end {
            return Err(ToolError::PreconditionFailed(format!(
                "edits overlap in '{}'",
                args.path
            )));
        }
    }

    let mut updated_lf = lf_body.clone();
    for span in spans.iter().rev() {
        updated_lf.replace_range(span.start..span.end, &span.new_text);
    }

    let mut updated = if eol == "\r\n" {
        updated_lf.replace('\n', "\r\n")
    } else {
        updated_lf
    };
    if has_bom {
        updated.insert(0, '\u{FEFF}');
    }

    let display = build_diff_display(&args.path, Some(&raw_content), &updated);

    let pre_mode = tokio::fs::metadata(&write_path)
        .await
        .map_err(|err| ToolError::path_io(&args.path, err))?
        .permissions()
        .mode()
        & 0o7777;
    let staged = StagedPreEdit::from_existing_bytes(raw_content.as_bytes(), pre_mode)?;

    let (canonical, post_sha256) = commit_tracked_write(
        ctx,
        &mutation,
        WriteTarget::Existing(write_path),
        &args.path,
        updated,
    )
    .await?;
    let snapshot = staged.into_snapshot(canonical, post_sha256)?;

    Ok(ToolOutput::ok(summary)
        .with_display(display)
        .with_file_change(snapshot))
}

fn validate_edits(edits: &[EditOp]) -> Result<(), ToolError> {
    if edits.is_empty() {
        return Err(ToolError::InvalidArgs("edits must not be empty".into()));
    }
    for (idx, op) in edits.iter().enumerate() {
        if op.old_text.is_empty() {
            return Err(ToolError::InvalidArgs(format!(
                "edits[{idx}].old_text must not be empty"
            )));
        }
        if op.old_text == op.new_text {
            return Err(ToolError::InvalidArgs(format!(
                "edits[{idx}].new_text must differ from old_text"
            )));
        }
    }
    Ok(())
}

fn detect_line_ending(body: &str) -> &'static str {
    match body.find('\n') {
        Some(idx) if idx > 0 && body.as_bytes()[idx - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

fn match_edit_op(
    lf_body: &str,
    op: &EditOp,
    display_path: &str,
    idx: usize,
) -> Result<Vec<ResolvedSpan>, ToolError> {
    let lf_old = op.old_text.replace("\r\n", "\n");
    let matches: Vec<(usize, usize)> = lf_body
        .match_indices(&lf_old)
        .map(|(start, matched)| (start, start + matched.len()))
        .collect();

    let count = matches.len();
    let label = format!("edits[{idx}].old_text");

    if count == 0 {
        return Err(ToolError::PreconditionFailed(format!(
            "{label} not found in '{display_path}'"
        )));
    }
    if !op.replace_all {
        if count > 1 {
            return Err(ToolError::PreconditionFailed(format!(
                "{label} matched {count} times in '{display_path}'. Provide more context or set replace_all to true"
            )));
        }
        if lf_body.rfind(&lf_old) != Some(matches[0].0) {
            return Err(ToolError::PreconditionFailed(format!(
                "{label} matched multiple overlapping occurrences in '{display_path}'. Provide more context or set replace_all to true"
            )));
        }
    }

    let lf_new = op.new_text.replace("\r\n", "\n");
    Ok(matches
        .into_iter()
        .map(|(start, end)| ResolvedSpan {
            start,
            end,
            new_text: lf_new.clone(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;

    use indoc::indoc;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::read;
    use crate::test_support::{
        assert_path_io_error, cleanup_staged_snapshots, format_snapshot_matrix, format_tool_error,
        format_tool_output,
    };

    #[tokio::test]
    async fn edit_preserves_bom_crlf_and_batch_mode() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("win.txt");
        fs::write(&file, "\u{FEFF}alpha \"one\"\r\nbeta\r\ngamma\r\n").expect("write");

        let ctx = ToolContext::new(dir.path());
        read::execute(&ctx, json!({ "path": "win.txt" }))
            .await
            .expect("read");

        let output = execute(
            &ctx,
            json!({
                "path": "win.txt",
                "edits": [
                    { "old_text": "alpha \"one\"\nbeta", "new_text": "first\nsecond" },
                    { "old_text": "gamma", "new_text": "third" }
                ]
            }),
        )
        .await
        .expect("batch edit");

        assert_eq!(
            fs::read_to_string(&file).expect("read"),
            "\u{FEFF}first\r\nsecond\r\nthird\r\n"
        );
        assert!(matches!(
            output.display.as_ref().and_then(|d| d.blocks.first()),
            Some(crate::DisplayBlock::Diff {
                old_text: Some(old),
                new_text: Some(new),
                ..
            }) if old == "\u{FEFF}alpha \"one\"\r\nbeta\r\ngamma\r\n"
                && new == "\u{FEFF}first\r\nsecond\r\nthird\r\n"
        ));
        cleanup_staged_snapshots(&output);
    }

    #[tokio::test]
    async fn edit_rejects_overlapping_or_failing_batch_atomically() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("overlap.txt");
        fs::write(&file, "alpha beta gamma\n").expect("write");

        let ctx = ToolContext::new(dir.path());
        read::execute(&ctx, json!({ "path": "overlap.txt" }))
            .await
            .expect("read");

        let cases = [
            (
                "overlapping_ranges",
                json!([
                    { "old_text": "alpha beta", "new_text": "X" },
                    { "old_text": "beta gamma", "new_text": "Y" }
                ]),
                "overlap",
            ),
            (
                "overlapping_replace_all",
                json!([
                    { "old_text": "a", "new_text": "A", "replace_all": true },
                    { "old_text": "alpha beta", "new_text": "X" }
                ]),
                "overlap",
            ),
            (
                "second_edit_missing",
                json!([
                    { "old_text": "alpha", "new_text": "ALPHA" },
                    { "old_text": "missing", "new_text": "Y" }
                ]),
                "not found",
            ),
        ];

        for (label, edits, expected_needle) in cases {
            let err = execute(&ctx, json!({ "path": "overlap.txt", "edits": edits }))
                .await
                .expect_err(label);
            assert!(
                matches!(err, ToolError::PreconditionFailed(ref msg) if msg.contains(expected_needle)),
                "case `{label}` expected `{expected_needle}`, got {err:?}"
            );
            assert_eq!(
                fs::read_to_string(&file).expect("read"),
                "alpha beta gamma\n",
                "case `{label}` must leave file untouched"
            );
        }
    }

    #[tokio::test]
    async fn edit_rejects_overlapping_ambiguous_match() {
        // cspell:ignore ababa
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("overlap_match.txt");
        fs::write(&file, "ababa\n").expect("write");

        let ctx = ToolContext::new(dir.path());
        read::execute(&ctx, json!({ "path": "overlap_match.txt" }))
            .await
            .expect("read");

        let err = execute(
            &ctx,
            json!({
                "path": "overlap_match.txt",
                "edits": [{ "old_text": "aba", "new_text": "X" }]
            }),
        )
        .await
        .expect_err("overlapping match should be rejected as ambiguous");
        assert!(
            matches!(err, ToolError::PreconditionFailed(ref msg) if msg.contains("overlapping")),
            "expected overlapping ambiguity error, got {err:?}"
        );
        assert_eq!(
            fs::read_to_string(&file).expect("read"),
            "ababa\n",
            "rejected edit must leave file untouched"
        );

        let replaced = execute(
            &ctx,
            json!({
                "path": "overlap_match.txt",
                "edits": [{ "old_text": "aba", "new_text": "X", "replace_all": true }]
            }),
        )
        .await
        .expect("replace_all should replace non-overlapping matches");
        assert!(replaced.content.contains("Applied 1 edit(s)"));
        assert_eq!(fs::read_to_string(&file).expect("read"), "Xba\n");
        cleanup_staged_snapshots(&replaced);
    }

    #[tokio::test]
    async fn edit_rejects_invalid_args() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let cases = [
            (
                "no-op edit",
                json!({
                    "path": "file.txt",
                    "edits": [{ "old_text": "alpha", "new_text": "alpha" }]
                }),
            ),
            (
                "blank path",
                json!({ "path": "  ", "edits": [{ "old_text": "a", "new_text": "b" }] }),
            ),
            ("missing edits", json!({ "path": "file.txt" })),
            (
                "top-level old_text and new_text",
                json!({ "path": "file.txt", "old_text": "a", "new_text": "b" }),
            ),
            (
                "top-level replace_all",
                json!({
                    "path": "file.txt",
                    "replace_all": true,
                    "edits": [{ "old_text": "a", "new_text": "b" }]
                }),
            ),
            ("empty edits", json!({ "path": "file.txt", "edits": [] })),
            (
                "empty old_text",
                json!({ "path": "file.txt", "edits": [{ "old_text": "", "new_text": "b" }] }),
            ),
            (
                "missing new_text",
                json!({ "path": "file.txt", "edits": [{ "old_text": "a" }] }),
            ),
            (
                "unknown field in edit item",
                json!({
                    "path": "file.txt",
                    "edits": [{ "old_text": "a", "new_text": "b", "extra": true }]
                }),
            ),
        ];
        for (label, args) in cases {
            let err = execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }

    #[tokio::test]
    async fn edit_missing_path_returns_path_io_error() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let err = execute(
            &ctx,
            json!({
                "path": "missing/file.rs",
                "edits": [{ "old_text": "a", "new_text": "b" }]
            }),
        )
        .await
        .expect_err("missing path must fail");

        assert_path_io_error(&err, "missing/file.rs", io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn edit_non_utf8_tracked_file_returns_path_io_error() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("invalid.txt");
        fs::write(&file, [0xff_u8, 0xfe, b'\n']).expect("write invalid utf8");
        let ctx = ToolContext::new(dir.path());
        ctx.file_tracker
            .record_read(ctx.session_id.as_deref(), &file)
            .expect("record read");

        let err = execute(
            &ctx,
            json!({
                "path": "invalid.txt",
                "edits": [{ "old_text": "a", "new_text": "b" }]
            }),
        )
        .await
        .expect_err("non-utf8 file must fail");

        assert_path_io_error(&err, "invalid.txt", io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn edit_contract_snapshot() {
        let dir = tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        let file = src_dir.join("lib.rs");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::write(
            &file,
            indoc! {r#"
                pub fn greeting() -> &'static str {
                    "hello"
                }

                pub fn label() -> &'static str {
                    "item"
                }

                pub fn pair() -> (&'static str, &'static str) {
                    ("tag", "tag")
                }
            "#},
        )
        .expect("write src/lib.rs");

        let ctx = ToolContext::new(dir.path());
        read::execute(&ctx, json!({ "path": "src/lib.rs" }))
            .await
            .expect("read");

        let single = execute(
            &ctx,
            json!({
                "path": "src/lib.rs",
                "edits": [
                    { "old_text": "\"hello\"", "new_text": "\"hi\"" }
                ]
            }),
        )
        .await
        .expect("single edit");
        assert!(fs::read_to_string(&file).expect("read").contains("\"hi\""));

        let batch = execute(
            &ctx,
            json!({
                "path": "src/lib.rs",
                "edits": [
                    { "old_text": "\"item\"", "new_text": "\"entry\"" },
                    { "old_text": "\"tag\"", "new_text": "\"badge\"", "replace_all": true }
                ]
            }),
        )
        .await
        .expect("batch edit");
        let on_disk = fs::read_to_string(&file).expect("read");
        assert!(on_disk.contains("\"entry\""));
        assert!(on_disk.contains("(\"badge\", \"badge\")"));

        let not_found = execute(
            &ctx,
            json!({
                "path": "src/lib.rs",
                "edits": [
                    { "old_text": "missing_symbol", "new_text": "replacement" }
                ]
            }),
        )
        .await
        .expect_err("not found");

        let ambiguous = execute(
            &ctx,
            json!({
                "path": "src/lib.rs",
                "edits": [
                    { "old_text": "\"badge\"", "new_text": "\"chip\"" }
                ]
            }),
        )
        .await
        .expect_err("ambiguous match");

        insta::assert_snapshot!(format_snapshot_matrix([
            ("single_edit", format_tool_output(&single)),
            ("multi_edit_batch", format_tool_output(&batch)),
            ("error_not_found", format_tool_error(&not_found)),
            ("error_ambiguous", format_tool_error(&ambiguous)),
        ]));
        cleanup_staged_snapshots(&single);
        cleanup_staged_snapshots(&batch);
    }

    #[tokio::test]
    async fn edit_stages_0600_pre_edit_snapshot_with_post_sha256() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("sample.rs");
        fs::write(&file, "let x = 1;\n").expect("write initial");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).expect("chmod 0640");

        let ctx = ToolContext::new(dir.path());
        read::execute(&ctx, json!({ "path": "sample.rs" }))
            .await
            .expect("read");

        let output = execute(
            &ctx,
            json!({
                "path": "sample.rs",
                "edits": [{ "old_text": "1", "new_text": "2" }]
            }),
        )
        .await
        .expect("edit");

        assert_eq!(output.file_changes.len(), 1);
        let snap = &output.file_changes[0];
        assert!(snap.existed);
        assert!(!snap.oversized);
        assert_eq!(snap.pre_size_bytes, Some(11));
        assert_eq!(snap.pre_mode, Some(0o640));
        assert_eq!(snap.post_sha256, crate::sha256_hex(b"let x = 2;\n"));

        let staged = snap.staged_pre_path.as_ref().expect("staged path");
        assert_eq!(fs::read(staged).expect("read staged"), b"let x = 1;\n");
        let staged_mode = fs::metadata(staged).expect("meta").permissions().mode() & 0o777;
        assert_eq!(staged_mode, 0o600);
        _ = fs::remove_file(staged);
    }
}
