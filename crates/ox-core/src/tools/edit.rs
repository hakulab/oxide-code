//! Built-in `edit` tool for targeted text replacement in files.

use std::fmt::Write as _;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::message::ToolSpec;
use crate::tools::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, Tool, ToolContext, ToolDisplay, ToolError,
    ToolOutput, lang_from_path, truncate_display_text,
};

const DIFF_CONTEXT_LINES: usize = 3;

/// Built-in tool that replaces text in a previously read file.
#[derive(Debug, Default, Clone, Copy)]
pub struct EditTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old_text: Option<String>,
    new_text: Option<String>,
    #[serde(default)]
    replace_all: bool,
    edits: Option<Vec<EditOp>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditOp {
    old_text: String,
    new_text: String,
}

enum EditMode {
    Single { op: EditOp, replace_all: bool },
    Batch(Vec<EditOp>),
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

#[async_trait]
impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Replace text in a file using either old_text/new_text or an atomic edits batch. The file must have been read and unchanged on disk.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to edit (relative to cwd or absolute)."
                    },
                    "old_text": {
                        "type": "string",
                        "description": "Substring to find and replace (mutually exclusive with edits)."
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text for old_text."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "When true, replace every occurrence instead of requiring a unique match (not valid with edits)."
                    },
                    "edits": {
                        "type": "array",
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
                                }
                            },
                            "required": ["old_text", "new_text"]
                        },
                        "description": "Atomic batch of non-overlapping edits matched against the original file (mutually exclusive with old_text/new_text)."
                    }
                },
                "required": ["path"]
            }),
            deferred: false,
            display_arg: Some("path".into()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: EditArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        if args.path.trim().is_empty() {
            return Err(ToolError::InvalidArgs("path must not be empty".into()));
        }

        let mode = parse_edit_mode(args.old_text, args.new_text, args.replace_all, args.edits)?;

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

        let (mut spans, summary) = match &mode {
            EditMode::Single { op, replace_all } => {
                let matched = match_edit_op(
                    body,
                    &lf_body,
                    &mut fuzzy_body,
                    op,
                    *replace_all,
                    &args.path,
                    None,
                )?;
                let count = matched.len();
                (
                    matched,
                    format!("Replaced {count} occurrence(s) in {}", args.path),
                )
            }
            EditMode::Batch(ops) => {
                let mut spans = Vec::with_capacity(ops.len());
                for (idx, op) in ops.iter().enumerate() {
                    let matched = match_edit_op(
                        body,
                        &lf_body,
                        &mut fuzzy_body,
                        op,
                        false,
                        &args.path,
                        Some(idx),
                    )?;
                    spans.extend(matched);
                }
                let count = ops.len();
                (spans, format!("Applied {count} edit(s) in {}", args.path))
            }
        };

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
}

fn parse_edit_mode(
    old_text: Option<String>,
    new_text: Option<String>,
    replace_all: bool,
    edits: Option<Vec<EditOp>>,
) -> Result<EditMode, ToolError> {
    let has_single = old_text.is_some() || new_text.is_some();
    let has_batch = edits.is_some();

    if has_single && has_batch {
        return Err(ToolError::InvalidArgs(
            "provide either old_text/new_text or edits, not both".into(),
        ));
    }
    if !has_single && !has_batch {
        return Err(ToolError::InvalidArgs(
            "provide either old_text/new_text or edits".into(),
        ));
    }

    if let Some(ops) = edits {
        if replace_all {
            return Err(ToolError::InvalidArgs(
                "replace_all cannot be combined with edits".into(),
            ));
        }
        if ops.is_empty() {
            return Err(ToolError::InvalidArgs("edits must not be empty".into()));
        }
        for (idx, op) in ops.iter().enumerate() {
            if op.old_text.is_empty() {
                return Err(ToolError::InvalidArgs(format!(
                    "edits[{idx}].old_text must not be empty"
                )));
            }
        }
        return Ok(EditMode::Batch(ops));
    }

    let (Some(old_text), Some(new_text)) = (old_text, new_text) else {
        return Err(ToolError::InvalidArgs(
            "both old_text and new_text are required".into(),
        ));
    };
    if old_text.is_empty() {
        return Err(ToolError::InvalidArgs("old_text must not be empty".into()));
    }

    Ok(EditMode::Single {
        op: EditOp { old_text, new_text },
        replace_all,
    })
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
    replace_all: bool,
    display_path: &str,
    batch_index: Option<usize>,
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
    let label = match batch_index {
        Some(idx) => format!("edits[{idx}].old_text"),
        None => "old_text".into(),
    };

    if count == 0 {
        return Err(ToolError::PreconditionFailed(format!(
            "{label} not found in '{display_path}'"
        )));
    }
    if count > 1 && !replace_all {
        let suffix = if batch_index.is_some() {
            "Provide more context to disambiguate"
        } else {
            "Provide more context or set replace_all to true"
        };
        return Err(ToolError::PreconditionFailed(format!(
            "{label} matched {count} times in '{display_path}'. {suffix}"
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

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::tools::ReadTool;

    #[tokio::test]
    async fn edit_unique_ambiguous_missing_and_replace_all() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("items.txt");
        fs::write(&file, "foo bar foo\n").unwrap();

        let ctx = ToolContext::new(dir.path());
        ReadTool
            .execute(&ctx, json!({ "path": "items.txt" }))
            .await
            .unwrap();

        let edit = EditTool;

        // Missing text.
        let err = edit
            .execute(
                &ctx,
                json!({ "path": "items.txt", "old_text": "baz", "new_text": "qux" }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("not found")));

        // Ambiguous without replace_all.
        let err = edit
            .execute(
                &ctx,
                json!({ "path": "items.txt", "old_text": "foo", "new_text": "baz" }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("matched 2 times"))
        );

        // Unique replacement succeeds and updates tracker.
        edit.execute(
            &ctx,
            json!({ "path": "items.txt", "old_text": "bar", "new_text": "mid" }),
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "foo mid foo\n");

        // replace_all replaces all remaining occurrences.
        edit.execute(
            &ctx,
            json!({ "path": "items.txt", "old_text": "foo", "new_text": "end", "replace_all": true }),
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "end mid end\n");
    }

    #[tokio::test]
    async fn edit_preserves_bom_and_crlf() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("win.txt");
        fs::write(&file, "\u{FEFF}alpha\r\nbeta\r\ngamma\r\n").unwrap();

        let ctx = ToolContext::new(dir.path());
        ReadTool
            .execute(&ctx, json!({ "path": "win.txt" }))
            .await
            .unwrap();

        EditTool
            .execute(
                &ctx,
                json!({
                    "path": "win.txt",
                    "old_text": "alpha\nbeta",
                    "new_text": "first\nsecond"
                }),
            )
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "\u{FEFF}first\r\nsecond\r\ngamma\r\n"
        );
    }

    #[tokio::test]
    async fn edit_fuzzy_fallback_matches_and_enforces_uniqueness() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("prose.txt");
        fs::write(
            &file,
            "let msg = \u{201C}hello\u{201D};   \nlet dash = \u{2014};\u{00A0}\nrepeat \u{2018}a\u{2019}\nrepeat \u{2018}a\u{2019}\n",
        )
        .unwrap();

        let ctx = ToolContext::new(dir.path());
        ReadTool
            .execute(&ctx, json!({ "path": "prose.txt" }))
            .await
            .unwrap();

        let edit = EditTool;

        // Ambiguous fuzzy match is rejected without replace_all.
        let err = edit
            .execute(
                &ctx,
                json!({
                    "path": "prose.txt",
                    "old_text": "repeat 'a'",
                    "new_text": "repeat 'b'"
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("matched 2 times"))
        );

        // Unique fuzzy match replaces the matched span while keeping untouched lines byte-identical.
        edit.execute(
            &ctx,
            json!({
                "path": "prose.txt",
                "old_text": "let msg = \"hello\";\nlet dash = -;",
                "new_text": "let msg = \"world\";\nlet dash = \"ok\";"
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "let msg = \"world\";\nlet dash = \"ok\";\u{00A0}\nrepeat \u{2018}a\u{2019}\nrepeat \u{2018}a\u{2019}\n"
        );
    }

    #[tokio::test]
    async fn edit_handles_multibyte_utf8_with_crlf_fuzzy_and_whitespace_only_miss() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("unicode.txt");
        fs::write(
            &file,
            "こんにちは \u{201C}世界\u{201D} 🚀   \r\n保留する行 🦀\r\n",
        )
        .unwrap();

        let ctx = ToolContext::new(dir.path());
        ReadTool
            .execute(&ctx, json!({ "path": "unicode.txt" }))
            .await
            .unwrap();

        let edit = EditTool;

        // Whitespace-only old_text that is absent must not match via empty fuzzy normalization.
        let err = edit
            .execute(
                &ctx,
                json!({
                    "path": "unicode.txt",
                    "old_text": "    \t",
                    "new_text": "x"
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("not found")));

        // Multibyte UTF-8 with CRLF + fuzzy quotes/trailing spaces preserves untouched lines and CRLF.
        edit.execute(
            &ctx,
            json!({
                "path": "unicode.txt",
                "old_text": "こんにちは \"世界\" 🚀\n保留する行 🦀",
                "new_text": "やあ \"宇宙\" ✨\n保留する行 🦀"
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "やあ \"宇宙\" ✨\r\n保留する行 🦀\r\n"
        );
    }

    #[tokio::test]
    async fn edit_batch_applies_non_overlapping_and_rejects_overlaps() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("multi.txt");
        fs::write(&file, "one\ntwo\nthree\nfour\n").unwrap();

        let ctx = ToolContext::new(dir.path());
        ReadTool
            .execute(&ctx, json!({ "path": "multi.txt" }))
            .await
            .unwrap();

        let edit = EditTool;

        // Overlapping edits fail atomically without modifying the file.
        let err = edit
            .execute(
                &ctx,
                json!({
                    "path": "multi.txt",
                    "edits": [
                        { "old_text": "one\ntwo", "new_text": "A" },
                        { "old_text": "two\nthree", "new_text": "B" }
                    ]
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("overlap")));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "one\ntwo\nthree\nfour\n"
        );

        // Non-overlapping edits given out of file order apply atomically in reverse offset order.
        edit.execute(
            &ctx,
            json!({
                "path": "multi.txt",
                "edits": [
                    { "old_text": "four", "new_text": "FOUR" },
                    { "old_text": "one", "new_text": "ONE" }
                ]
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "ONE\ntwo\nthree\nFOUR\n"
        );
    }

    #[tokio::test]
    async fn edit_preserves_symlink_and_updates_target() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        fs::write(&target, "hello world\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let ctx = ToolContext::new(dir.path());
        ReadTool
            .execute(&ctx, json!({ "path": "link.txt" }))
            .await
            .unwrap();

        EditTool
            .execute(
                &ctx,
                json!({ "path": "link.txt", "old_text": "world", "new_text": "oxide" }),
            )
            .await
            .unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "hello oxide\n");
    }

    #[tokio::test]
    async fn edit_requires_read_and_detects_drift() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("code.rs");
        fs::write(&file, "let x = 1;\n").unwrap();

        let ctx = ToolContext::new(dir.path());
        let edit = EditTool;
        let read = ReadTool;

        // Fails before read.
        let err = edit
            .execute(
                &ctx,
                json!({ "path": "code.rs", "old_text": "1", "new_text": "2" }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(_)));

        // Read then external modification -> drift detected.
        read.execute(&ctx, json!({ "path": "code.rs" }))
            .await
            .unwrap();
        fs::write(&file, "let x = 100;\n").unwrap();

        let err = edit
            .execute(
                &ctx,
                json!({ "path": "code.rs", "old_text": "100", "new_text": "200" }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("modified")));
    }

    #[tokio::test]
    async fn edit_rejects_invalid_args() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let edit = EditTool;

        let cases = [
            (
                "empty path",
                json!({ "path": "", "old_text": "a", "new_text": "b" }),
            ),
            (
                "empty old_text",
                json!({ "path": "items.txt", "old_text": "", "new_text": "b" }),
            ),
            ("neither single nor batch", json!({ "path": "items.txt" })),
            (
                "both single and batch",
                json!({
                    "path": "items.txt",
                    "old_text": "a",
                    "new_text": "b",
                    "edits": [{ "old_text": "c", "new_text": "d" }]
                }),
            ),
            (
                "missing new_text",
                json!({ "path": "items.txt", "old_text": "a" }),
            ),
            (
                "replace_all with edits",
                json!({
                    "path": "items.txt",
                    "replace_all": true,
                    "edits": [{ "old_text": "a", "new_text": "b" }]
                }),
            ),
            ("empty edits", json!({ "path": "items.txt", "edits": [] })),
            (
                "empty edit old_text",
                json!({
                    "path": "items.txt",
                    "edits": [{ "old_text": "", "new_text": "b" }]
                }),
            ),
            (
                "unknown field",
                json!({ "path": "items.txt", "old_text": "a", "new_text": "b", "extra": 1 }),
            ),
        ];
        for (label, args) in cases {
            let err = edit.execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }

    #[tokio::test]
    async fn edit_builds_unified_diff_with_separate_and_merged_hunks() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("sample.rs");
        let mut initial = String::new();
        for i in 1..=16 {
            _ = writeln!(initial, "line {i}");
        }
        fs::write(&file, &initial).unwrap();

        let ctx = ToolContext::new(dir.path());
        ReadTool
            .execute(&ctx, json!({ "path": "sample.rs" }))
            .await
            .unwrap();

        assert_eq!(EditTool.spec().display_arg.as_deref(), Some("path"));

        // Distant edits (line 2 and line 15) produce two separate hunks with 3 context lines.
        let separated = EditTool
            .execute(
                &ctx,
                json!({
                    "path": "sample.rs",
                    "edits": [
                        { "old_text": "line 2", "new_text": "line 2a\nline 2b" },
                        { "old_text": "line 15", "new_text": "LINE 15" }
                    ]
                }),
            )
            .await
            .unwrap();
        let sep_display = separated.display.expect("edit should attach ToolDisplay");
        assert_eq!(sep_display.summary.as_deref(), Some("sample.rs"));
        assert_eq!(sep_display.preview.as_deref(), Some("+3 -2"));
        match &sep_display.blocks[0] {
            DisplayBlock::Diff {
                path,
                lang,
                additions,
                deletions,
                content,
                truncated,
            } => {
                assert_eq!(path.as_deref(), Some("sample.rs"));
                assert_eq!(lang.as_deref(), Some("rs"));
                assert_eq!(*additions, Some(3));
                assert_eq!(*deletions, Some(2));
                assert!(!*truncated);
                assert_eq!(content.matches("@@ ").count(), 2);
                assert!(content.contains("@@ -1,5 +1,6 @@\n line 1\n-line 2\n+line 2a\n+line 2b\n line 3\n line 4\n line 5"));
                assert!(content.contains(
                    "@@ -12,5 +13,5 @@\n line 12\n line 13\n line 14\n-line 15\n+LINE 15\n line 16"
                ));
            }
            other => panic!("expected Diff block, got {other:?}"),
        }

        // Nearby edits (line 3 and line 7 in updated file) merge overlapping 3-line context windows.
        let merged = EditTool
            .execute(
                &ctx,
                json!({
                    "path": "sample.rs",
                    "edits": [
                        { "old_text": "line 3", "new_text": "LINE 3" },
                        { "old_text": "line 7", "new_text": "LINE 7" }
                    ]
                }),
            )
            .await
            .unwrap();
        let merged_display = merged.display.expect("merged edit should attach display");
        assert_eq!(merged_display.preview.as_deref(), Some("+2 -2"));
        match &merged_display.blocks[0] {
            DisplayBlock::Diff { content, .. } => {
                assert_eq!(content.matches("@@ ").count(), 1);
                assert!(content.contains("-line 3\n+LINE 3"));
                assert!(content.contains("-line 7\n+LINE 7"));
            }
            other => panic!("expected Diff block, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn edit_diff_includes_joined_line_when_deleting_trailing_newline() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());

        let call_file = dir.path().join("call.rs");
        fs::write(&call_file, "foo(\n    bar);\n").unwrap();
        ReadTool
            .execute(&ctx, json!({ "path": "call.rs" }))
            .await
            .unwrap();

        let joined_call = EditTool
            .execute(
                &ctx,
                json!({ "path": "call.rs", "old_text": "foo(\n", "new_text": "foo(" }),
            )
            .await
            .unwrap();
        let display = joined_call
            .display
            .expect("line-joining edit should set display");
        assert_eq!(display.preview.as_deref(), Some("+1 -2"));
        assert_eq!(
            display.blocks,
            vec![DisplayBlock::Diff {
                path: Some("call.rs".into()),
                lang: Some("rs".into()),
                additions: Some(1),
                deletions: Some(2),
                content: "@@ -1,2 +1,1 @@\n-foo(\n-    bar);\n+foo(    bar);".into(),
                truncated: false,
            }]
        );

        let lines_file = dir.path().join("lines.txt");
        fs::write(&lines_file, "a\nb\nc\n").unwrap();
        ReadTool
            .execute(&ctx, json!({ "path": "lines.txt" }))
            .await
            .unwrap();

        let joined_lines = EditTool
            .execute(
                &ctx,
                json!({ "path": "lines.txt", "old_text": "a\n", "new_text": "X" }),
            )
            .await
            .unwrap();
        let display = joined_lines
            .display
            .expect("line-joining replacement should set display");
        assert_eq!(display.preview.as_deref(), Some("+1 -2"));
        assert_eq!(
            display.blocks,
            vec![DisplayBlock::Diff {
                path: Some("lines.txt".into()),
                lang: Some("txt".into()),
                additions: Some(1),
                deletions: Some(2),
                content: "@@ -1,3 +1,2 @@\n-a\n-b\n+Xb\n c".into(),
                truncated: false,
            }]
        );
    }
}
