//! `edit` tool for targeted text replacement in files with BOM / CRLF preservation, fuzzy fallback,
//! atomic edit batches, and unified diff display blocks.

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolContext, ToolDisplay, ToolError,
    ToolOutput, lang_from_path, truncate_display_text,
};

const DIFF_CONTEXT_LINES: usize = 3;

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

struct NormalizedText {
    text: String,
    orig_offsets: Vec<usize>,
}

struct ResolvedSpan<'a> {
    start: usize,
    end: usize,
    new_text: &'a str,
}

/// Returns the JSON manifest entry for the `edit` tool.
pub fn spec() -> Value {
    json!({
        "name": "edit",
        "description": "Replace text in a file with an atomic batch of non-overlapping edits matched against the original file. The file must have been read and unchanged on disk.",
        "input_schema": {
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
                                "description": "When true, replace every occurrence of old_text. Defaults to false, which requires a unique match."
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
        },
        "deferred": false,
        "display_arg": "path"
    })
}

/// Applies an atomic batch of non-overlapping edits to a tracked file, preserving BOM and line
/// endings, then updates `ctx.file_tracker`.
pub async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: EditArgs =
        serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

    if args.path.trim().is_empty() {
        return Err(ToolError::InvalidArgs("path must not be empty".into()));
    }
    validate_edits(&args.edits)?;

    let resolved = ctx.resolve_path(&args.path);
    ctx.file_tracker.check_unchanged(&resolved)?;

    let raw_content = tokio::fs::read_to_string(&resolved).await?;
    let (has_bom, body) = match raw_content.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, raw_content.as_str()),
    };
    let eol = detect_line_ending(body);
    let lf_body = normalize_lf(body);
    let mut fuzzy_body: Option<NormalizedText> = None;

    let mut spans = Vec::with_capacity(args.edits.len());
    for (idx, op) in args.edits.iter().enumerate() {
        let matched = match_edit_op(body, &lf_body, &mut fuzzy_body, op, &args.path, idx)?;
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

    let display = build_edit_display(&args.path, body, &spans);

    let mut updated = body.to_owned();
    for span in spans.iter().rev() {
        let replacement = apply_line_ending(span.new_text, eol);
        updated.replace_range(span.start..span.end, &replacement);
    }
    if has_bom {
        updated.insert(0, '\u{FEFF}');
    }

    let write_path = tokio::fs::canonicalize(&resolved).await?;
    tokio::task::spawn_blocking(move || crate::fs::atomic_write(&write_path, updated))
        .await
        .map_err(|err| ToolError::Io(std::io::Error::other(err)))??;
    ctx.file_tracker.record_read(&resolved)?;

    Ok(ToolOutput::ok(summary).with_display(display))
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

fn normalize_lf(input: &str) -> NormalizedText {
    let mut text = String::with_capacity(input.len());
    let mut orig_offsets = Vec::with_capacity(input.len() + 1);
    let bytes = input.as_bytes();
    let mut chars = input.char_indices();

    while let Some((idx, ch)) = chars.next() {
        if ch == '\r' && bytes.get(idx + 1) == Some(&b'\n') {
            orig_offsets.push(idx);
            text.push('\n');
            _ = chars.next();
        } else {
            let start = text.len();
            text.push(ch);
            for offset in 0..(text.len() - start) {
                orig_offsets.push(idx + offset);
            }
        }
    }
    orig_offsets.push(input.len());

    NormalizedText { text, orig_offsets }
}

fn match_edit_op<'a>(
    body: &str,
    lf_body: &NormalizedText,
    fuzzy_body: &mut Option<NormalizedText>,
    op: &'a EditOp,
    display_path: &str,
    idx: usize,
) -> Result<Vec<ResolvedSpan<'a>>, ToolError> {
    let lf_old = op.old_text.replace("\r\n", "\n");
    let mut matches = find_spans(lf_body, &lf_old);

    if matches.is_empty() {
        let fuzzy_old = normalize_fuzzy(&op.old_text).text;
        if !fuzzy_old.is_empty() {
            let fuzzy_haystack = fuzzy_body.get_or_insert_with(|| normalize_fuzzy(body));
            matches = find_spans(fuzzy_haystack, &fuzzy_old);
        }
    }

    let count = matches.len();
    let label = format!("edits[{idx}].old_text");

    if count == 0 {
        return Err(ToolError::PreconditionFailed(format!(
            "{label} not found in '{display_path}'"
        )));
    }
    if count > 1 && !op.replace_all {
        return Err(ToolError::PreconditionFailed(format!(
            "{label} matched {count} times in '{display_path}'. Provide more context or set replace_all to true"
        )));
    }

    Ok(matches
        .into_iter()
        .map(|(start, end)| ResolvedSpan {
            start,
            end,
            new_text: &op.new_text,
        })
        .collect())
}

fn find_spans(haystack: &NormalizedText, needle: &str) -> Vec<(usize, usize)> {
    haystack
        .text
        .match_indices(needle)
        .map(|(start, matched)| {
            (
                haystack.orig_offsets[start],
                haystack.orig_offsets[start + matched.len()],
            )
        })
        .collect()
}

fn normalize_fuzzy(input: &str) -> NormalizedText {
    let mut text = String::with_capacity(input.len());
    let mut orig_offsets = Vec::with_capacity(input.len() + 1);
    let mut line_start = 0;

    for raw_line in input.split_inclusive('\n') {
        let (content_with_ws, has_newline) = match raw_line.strip_suffix('\n') {
            Some(without_lf) => (without_lf.strip_suffix('\r').unwrap_or(without_lf), true),
            None => (raw_line, false),
        };
        let trimmed = content_with_ws.trim_end_matches(char::is_whitespace);

        for (rel_idx, ch) in trimmed.char_indices() {
            let orig_idx = line_start + rel_idx;
            let mapped = normalize_fuzzy_char(ch);
            let start = text.len();
            text.push(mapped);
            orig_offsets.resize(orig_offsets.len() + (text.len() - start), orig_idx);
        }

        if has_newline {
            orig_offsets.push(line_start + trimmed.len());
            text.push('\n');
        }

        line_start += raw_line.len();
    }

    orig_offsets.push(input.len());

    NormalizedText { text, orig_offsets }
}

fn normalize_fuzzy_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' => '\'',
        '\u{201C}' | '\u{201D}' => '"',
        '\u{2013}' | '\u{2014}' => '-',
        '\u{00A0}' => ' ',
        other => other,
    }
}

fn apply_line_ending(text: &str, eol: &str) -> String {
    let lf = text.replace("\r\n", "\n");
    if eol == "\r\n" {
        lf.replace('\n', "\r\n")
    } else {
        lf
    }
}

struct LineSpan<'a> {
    byte_start: usize,
    byte_end: usize,
    text: &'a str,
}

struct DiffChange {
    old_start: usize,
    old_end: usize,
    new_lines: Vec<String>,
}

fn build_edit_display(path: &str, body: &str, spans: &[ResolvedSpan<'_>]) -> ToolDisplay {
    let lines = split_line_spans(body);
    let changes = build_diff_changes(body, &lines, spans);

    let additions: usize = changes.iter().map(|c| c.new_lines.len()).sum();
    let deletions: usize = changes.iter().map(|c| c.old_end - c.old_start).sum();

    let raw_diff = format_unified_hunks(&lines, &changes);
    let (content, truncated) =
        truncate_display_text(&raw_diff, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);

    let mut display = ToolDisplay::default()
        .with_summary(path.to_owned())
        .with_preview(format!("+{additions} -{deletions}"));
    if !content.is_empty() {
        display = display.with_block(DisplayBlock::Diff {
            path: Some(path.to_owned()),
            lang: lang_from_path(path),
            additions: Some(additions),
            deletions: Some(deletions),
            content,
            truncated,
        });
    }
    display
}

fn split_line_spans(body: &str) -> Vec<LineSpan<'_>> {
    let mut lines = Vec::new();
    let mut offset = 0usize;
    for raw in body.split_inclusive('\n') {
        let end = offset + raw.len();
        let text = raw.strip_suffix('\n').unwrap_or(raw);
        let text = text.strip_suffix('\r').unwrap_or(text);
        lines.push(LineSpan {
            byte_start: offset,
            byte_end: end,
            text,
        });
        offset = end;
    }
    lines
}

fn line_index_for_byte(lines: &[LineSpan<'_>], byte_offset: usize) -> usize {
    let idx = lines.partition_point(|line| line.byte_start <= byte_offset);
    idx.saturating_sub(1).min(lines.len().saturating_sub(1))
}

fn build_diff_changes(
    body: &str,
    lines: &[LineSpan<'_>],
    spans: &[ResolvedSpan<'_>],
) -> Vec<DiffChange> {
    if lines.is_empty() || spans.is_empty() {
        return Vec::new();
    }

    let mut clusters: Vec<(usize, usize, Vec<&ResolvedSpan<'_>>)> = Vec::new();
    for span in spans {
        let first_line = line_index_for_byte(lines, span.start);
        let last_byte = span.end.saturating_sub(1).max(span.start);
        let mut last_line_excl = line_index_for_byte(lines, last_byte) + 1;
        if last_line_excl < lines.len()
            && span.end == lines[last_line_excl - 1].byte_end
            && body[..span.end].ends_with('\n')
            && !span.new_text.is_empty()
            && !span.new_text.ends_with('\n')
        {
            last_line_excl += 1;
        }

        if let Some(prev) = clusters.last_mut()
            && first_line <= prev.1
        {
            prev.1 = prev.1.max(last_line_excl);
            prev.2.push(span);
        } else {
            clusters.push((first_line, last_line_excl, vec![span]));
        }
    }

    let mut changes = Vec::with_capacity(clusters.len());
    for (start_line, end_line, cluster_spans) in clusters {
        let base_offset = lines[start_line].byte_start;
        let end_offset = lines[end_line - 1].byte_end;
        let mut replaced = body[base_offset..end_offset].to_owned();
        for span in cluster_spans.iter().rev() {
            let rel_start = span.start - base_offset;
            let rel_end = span.end - base_offset;
            replaced.replace_range(rel_start..rel_end, span.new_text);
        }

        let old_slice = &lines[start_line..end_line];
        let new_lines: Vec<String> = replaced.lines().map(str::to_owned).collect();

        let prefix = old_slice
            .iter()
            .zip(new_lines.iter())
            .take_while(|(old, new)| old.text == new.as_str())
            .count();
        let old_rem = old_slice.len() - prefix;
        let new_rem = new_lines.len() - prefix;
        let suffix = old_slice[prefix..]
            .iter()
            .rev()
            .zip(new_lines[prefix..].iter().rev())
            .take(old_rem.min(new_rem))
            .take_while(|(old, new)| old.text == new.as_str())
            .count();

        let trimmed_old_start = start_line + prefix;
        let trimmed_old_end = end_line - suffix;
        let trimmed_new = new_lines[prefix..(new_lines.len() - suffix)].to_vec();

        if trimmed_old_start == trimmed_old_end && trimmed_new.is_empty() {
            continue;
        }
        changes.push(DiffChange {
            old_start: trimmed_old_start,
            old_end: trimmed_old_end,
            new_lines: trimmed_new,
        });
    }

    changes
}

fn format_unified_hunks(lines: &[LineSpan<'_>], changes: &[DiffChange]) -> String {
    if changes.is_empty() {
        return String::new();
    }

    let mut hunks: Vec<(usize, usize, Vec<&DiffChange>)> = Vec::new();
    for change in changes {
        let ctx_start = change.old_start.saturating_sub(DIFF_CONTEXT_LINES);
        let ctx_end = (change.old_end + DIFF_CONTEXT_LINES).min(lines.len());
        if let Some(prev) = hunks.last_mut()
            && ctx_start <= prev.1
        {
            prev.1 = prev.1.max(ctx_end);
            prev.2.push(change);
        } else {
            hunks.push((ctx_start, ctx_end, vec![change]));
        }
    }

    let mut out = String::new();
    let mut line_delta: isize = 0;

    for (ctx_start, ctx_end, hunk_changes) in hunks {
        let old_count = ctx_end - ctx_start;
        let hunk_deletions: usize = hunk_changes.iter().map(|c| c.old_end - c.old_start).sum();
        let hunk_additions: usize = hunk_changes.iter().map(|c| c.new_lines.len()).sum();
        let new_count = old_count - hunk_deletions + hunk_additions;

        let old_start_1 = if old_count == 0 {
            ctx_start
        } else {
            ctx_start + 1
        };
        let new_start_0 = ctx_start.saturating_add_signed(line_delta);
        let new_start_1 = if new_count == 0 {
            new_start_0
        } else {
            new_start_0 + 1
        };

        if !out.is_empty() {
            out.push('\n');
        }
        _ = write!(
            out,
            "@@ -{old_start_1},{old_count} +{new_start_1},{new_count} @@"
        );

        let mut cursor = ctx_start;
        for change in hunk_changes {
            for line in &lines[cursor..change.old_start] {
                out.push('\n');
                out.push(' ');
                out.push_str(line.text);
            }
            for line in &lines[change.old_start..change.old_end] {
                out.push('\n');
                out.push('-');
                out.push_str(line.text);
            }
            for line in &change.new_lines {
                out.push('\n');
                out.push('+');
                out.push_str(line);
            }
            cursor = change.old_end;
        }
        for line in &lines[cursor..ctx_end] {
            out.push('\n');
            out.push(' ');
            out.push_str(line.text);
        }

        line_delta += isize::try_from(hunk_additions).unwrap_or(isize::MAX)
            - isize::try_from(hunk_deletions).unwrap_or(isize::MAX);
    }

    out
}

#[cfg(test)]
mod tests {
    use std::fs;

    use indoc::indoc;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::read;
    use crate::test_support::{format_snapshot_matrix, format_tool_error, format_tool_output};

    #[test]
    fn spec_requires_path_and_edits_only() {
        let manifest = spec();
        let schema = &manifest["input_schema"];
        assert_eq!(schema["required"], json!(["path", "edits"]));

        let props = schema["properties"].as_object().expect("properties object");
        assert!(props.contains_key("path"));
        assert!(props.contains_key("edits"));
        assert!(!props.contains_key("old_text"));
        assert!(!props.contains_key("new_text"));
        assert!(!props.contains_key("replace_all"));

        let item_props = schema["properties"]["edits"]["items"]["properties"]
            .as_object()
            .expect("item properties object");
        assert!(item_props.contains_key("old_text"));
        assert!(item_props.contains_key("new_text"));
        assert!(item_props.contains_key("replace_all"));
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["properties"]["edits"]["minItems"], json!(1));
        assert_eq!(
            schema["properties"]["edits"]["items"]["required"],
            json!(["old_text", "new_text"])
        );
        assert_eq!(
            schema["properties"]["edits"]["items"]["additionalProperties"],
            json!(false)
        );
    }

    #[tokio::test]
    async fn edit_unique_ambiguous_missing_and_replace_all() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("items.txt");
        fs::write(&file, "foo bar foo\n").expect("write");

        let ctx = ToolContext::new(dir.path());
        read::execute(&ctx, json!({ "path": "items.txt" }))
            .await
            .expect("read");

        let err = execute(
            &ctx,
            json!({ "path": "items.txt", "edits": [{ "old_text": "baz", "new_text": "qux" }] }),
        )
        .await
        .expect_err("missing old_text");
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("not found")));

        let err = execute(
            &ctx,
            json!({ "path": "items.txt", "edits": [{ "old_text": "foo", "new_text": "baz" }] }),
        )
        .await
        .expect_err("ambiguous match");
        assert!(
            matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("matched 2 times"))
        );

        let out = execute(
            &ctx,
            json!({ "path": "items.txt", "edits": [{ "old_text": "bar", "new_text": "mid" }] }),
        )
        .await
        .expect("unique edit");
        assert_eq!(fs::read_to_string(&file).expect("read"), "foo mid foo\n");
        let display = out.display.expect("edit display");
        assert_eq!(display.summary.as_deref(), Some("items.txt"));
        assert_eq!(display.preview.as_deref(), Some("+1 -1"));
        assert!(matches!(
            display.blocks.as_slice(),
            [DisplayBlock::Diff {
                additions: Some(1),
                deletions: Some(1),
                ..
            }]
        ));

        execute(
            &ctx,
            json!({
                "path": "items.txt",
                "edits": [
                    { "old_text": "foo", "new_text": "end", "replace_all": true },
                    { "old_text": "mid", "new_text": "center" }
                ]
            }),
        )
        .await
        .expect("replace_all inside batch");
        assert_eq!(fs::read_to_string(&file).expect("read"), "end center end\n");
    }

    #[tokio::test]
    async fn edit_preserves_bom_crlf_fuzzy_and_batch_mode() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("win.txt");
        fs::write(
            &file,
            concat!(
                "\u{FEFF}alpha \u{201C}one\u{201D}   \r\n",
                "beta\r\n",
                "gamma\r\n",
            ),
        )
        .expect("write");

        let ctx = ToolContext::new(dir.path());
        read::execute(&ctx, json!({ "path": "win.txt" }))
            .await
            .expect("read");

        execute(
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
            concat!("\u{FEFF}first\r\n", "second\r\n", "third\r\n")
        );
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

        let err = execute(
            &ctx,
            json!({
                "path": "overlap.txt",
                "edits": [
                    { "old_text": "alpha beta", "new_text": "X" },
                    { "old_text": "beta gamma", "new_text": "Y" }
                ]
            }),
        )
        .await
        .expect_err("overlapping edits");
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("overlap")));
        assert_eq!(
            fs::read_to_string(&file).expect("read"),
            "alpha beta gamma\n"
        );

        let err = execute(
            &ctx,
            json!({
                "path": "overlap.txt",
                "edits": [
                    { "old_text": "a", "new_text": "A", "replace_all": true },
                    { "old_text": "alpha beta", "new_text": "X" }
                ]
            }),
        )
        .await
        .expect_err("overlapping replace_all edit");
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("overlap")));
        assert_eq!(
            fs::read_to_string(&file).expect("read"),
            "alpha beta gamma\n"
        );

        let err = execute(
            &ctx,
            json!({
                "path": "overlap.txt",
                "edits": [
                    { "old_text": "alpha", "new_text": "ALPHA" },
                    { "old_text": "missing", "new_text": "Y" }
                ]
            }),
        )
        .await
        .expect_err("second edit missing");
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("not found")));
        assert_eq!(
            fs::read_to_string(&file).expect("read"),
            "alpha beta gamma\n"
        );
    }

    #[tokio::test]
    async fn edit_rejects_invalid_args() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("overlap.txt");
        fs::write(&file, "alpha beta gamma\n").expect("write");

        let ctx = ToolContext::new(dir.path());
        read::execute(&ctx, json!({ "path": "overlap.txt" }))
            .await
            .expect("read");

        let err = execute(
            &ctx,
            json!({
                "path": "overlap.txt",
                "edits": [{ "old_text": "alpha", "new_text": "alpha" }]
            }),
        )
        .await
        .expect_err("no-op edit");
        assert!(
            matches!(err, ToolError::InvalidArgs(msg) if msg.contains("edits[0].new_text must differ from old_text"))
        );

        let cases = [
            (
                "blank path",
                json!({ "path": "  ", "edits": [{ "old_text": "a", "new_text": "b" }] }),
            ),
            ("missing edits", json!({ "path": "overlap.txt" })),
            (
                "top-level old_text and new_text",
                json!({ "path": "overlap.txt", "old_text": "a", "new_text": "b" }),
            ),
            (
                "top-level replace_all",
                json!({
                    "path": "overlap.txt",
                    "replace_all": true,
                    "edits": [{ "old_text": "a", "new_text": "b" }]
                }),
            ),
            ("empty edits", json!({ "path": "overlap.txt", "edits": [] })),
            (
                "empty old_text",
                json!({ "path": "overlap.txt", "edits": [{ "old_text": "", "new_text": "b" }] }),
            ),
            (
                "missing new_text",
                json!({ "path": "overlap.txt", "edits": [{ "old_text": "a" }] }),
            ),
            (
                "unknown field in edit item",
                json!({ "path": "overlap.txt", "edits": [{ "old_text": "a", "new_text": "b", "extra": true }] }),
            ),
        ];
        for (label, args) in cases {
            let err = execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }

    #[tokio::test]
    async fn edit_contract_snapshot() {
        let dir = tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::write(
            src_dir.join("lib.rs"),
            indoc! {"
                pub fn greeting() -> &'static str {
                    \"hello\"
                }

                pub fn label() -> &'static str {
                    \"item\"
                }

                pub fn pair() -> (&'static str, &'static str) {
                    (\"tag\", \"tag\")
                }
            "},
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
    }
}
