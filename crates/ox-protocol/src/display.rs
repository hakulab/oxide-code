//! Wire-neutral presentation payloads for tool invocations and results.

use std::borrow::Cow;
use std::ops::ControlFlow;
use std::path::Path;

use anstyle_parse::{Parser, Perform, Utf8Parser};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use similar::{ChangeTag, DiffTag, TextDiff};

/// Maximum number of blocks retained in a [`ToolDisplay`] after clamping.
pub const MAX_DISPLAY_BLOCKS: usize = 64;

/// Maximum key-value entries retained in a [`DisplayBlock::Fields`] block after clamping.
pub const MAX_DISPLAY_FIELDS: usize = 64;

/// Maximum number of lines retained in a single [`DisplayBlock`] after clamping.
pub const MAX_DISPLAY_LINES: usize = 200;

/// Maximum UTF-8 byte length retained in a single [`DisplayBlock`] after clamping.
pub const MAX_DISPLAY_BYTES: usize = 16 * 1024;

/// Maximum combined UTF-8 byte length of `old_text` and `new_text` retained on a
/// [`DisplayBlock::Diff`].
///
/// When the combined payload exceeds this cap, both `old_text` and `new_text` are omitted rather
/// than truncated so consumers never receive partial file snapshots.
pub const MAX_DIFF_TEXT_BYTES: usize = 1024 * 1024;

/// Maximum Unicode scalar values retained in single-line display summaries and previews.
pub const MAX_SUMMARY_CHARS: usize = 120;

const DIFF_CONTEXT_LINES: usize = 3;

/// Structured presentation metadata returned alongside a tool's model-facing text output.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ToolDisplay {
    /// Optional single-line header summary identifying the target of the tool call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional compact single-line status or result preview
    /// (for example `"+4 -2"` or `"42 lines"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Ordered semantic content blocks rendered when expanding the tool output.
    #[serde(
        default,
        deserialize_with = "crate::serde_util::deserialize_tolerant_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub blocks: Vec<DisplayBlock>,
}

impl ToolDisplay {
    /// Deserializes a raw JSON `display` payload and clamps every field and block to wire limits.
    pub fn from_value(value: Value) -> Result<Self, serde_json::Error> {
        let parsed: Self = serde_json::from_value(value)?;
        Ok(parsed.clamp())
    }

    /// Returns `true` when `summary`, `preview`, and `blocks` are all empty.
    pub fn is_empty(&self) -> bool {
        self.summary.is_none() && self.preview.is_none() && self.blocks.is_empty()
    }

    /// Sets [`Self::summary`] and returns the updated display payload.
    #[must_use]
    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    /// Sets [`Self::preview`] and returns the updated display payload.
    #[must_use]
    pub fn with_preview(mut self, preview: impl Into<String>) -> Self {
        self.preview = Some(preview.into());
        self
    }

    /// Appends a [`DisplayBlock`] to [`Self::blocks`] and returns the updated display payload.
    #[must_use]
    pub fn with_block(mut self, block: DisplayBlock) -> Self {
        self.blocks.push(block);
        self
    }

    /// Sanitizes single-line fields, caps block and field counts to
    /// ([`MAX_DISPLAY_BLOCKS`], [`MAX_DISPLAY_FIELDS`]), and clamps every block body to
    /// ([`MAX_DISPLAY_LINES`], [`MAX_DISPLAY_BYTES`]).
    #[must_use]
    pub fn clamp(self) -> Self {
        let summary = self.summary.as_deref().and_then(sanitize_single_line);
        let preview = self.preview.as_deref().and_then(sanitize_single_line);
        let blocks = self
            .blocks
            .into_iter()
            .take(MAX_DISPLAY_BLOCKS)
            .map(clamp_block)
            .collect();
        Self {
            summary,
            preview,
            blocks,
        }
    }
}

/// Key-value pair rendered inside [`DisplayBlock::Fields`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct DisplayField {
    /// Field label.
    pub key: String,
    /// Single-line field value.
    pub value: String,
}

/// Semantic content block inside [`ToolDisplay`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DisplayBlock {
    /// Syntax-highlighted source or structured text snippet.
    Code {
        /// Optional language identifier (typically a lowercase file extension).
        #[serde(skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
        /// Optional heading for the block.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Optional 1-indexed starting line number.
        #[serde(skip_serializing_if = "Option::is_none")]
        start_line: Option<usize>,
        /// Raw code body.
        content: String,
        /// Whether `content` was truncated for display.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        /// Optional count of lines omitted when `truncated` is `true`.
        #[serde(skip_serializing_if = "Option::is_none")]
        omitted_lines: Option<usize>,
    },
    /// Unified diff showing file edits.
    Diff {
        /// Optional file path associated with the diff.
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        /// Optional language identifier for the edited file.
        #[serde(skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
        /// Optional 1-indexed line number of the first change in the updated file.
        #[serde(skip_serializing_if = "Option::is_none")]
        start_line: Option<usize>,
        /// Optional count of added lines.
        #[serde(skip_serializing_if = "Option::is_none")]
        additions: Option<usize>,
        /// Optional count of deleted lines.
        #[serde(skip_serializing_if = "Option::is_none")]
        deletions: Option<usize>,
        /// Optional full file text before the change (`None` for newly created files).
        #[serde(skip_serializing_if = "Option::is_none")]
        old_text: Option<String>,
        /// Optional full file text after the change.
        #[serde(skip_serializing_if = "Option::is_none")]
        new_text: Option<String>,
        /// Unified diff body.
        content: String,
        /// Whether `content` was truncated for display.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        /// Optional count of lines omitted when `truncated` is `true`.
        #[serde(skip_serializing_if = "Option::is_none")]
        omitted_lines: Option<usize>,
    },
    /// Markdown document or formatted notes.
    Markdown {
        /// Optional heading for the block.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Markdown body.
        content: String,
        /// Whether `content` was truncated for display.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        /// Optional count of lines omitted when `truncated` is `true`.
        #[serde(skip_serializing_if = "Option::is_none")]
        omitted_lines: Option<usize>,
    },
    /// Structured key-value metadata table.
    Fields {
        /// Optional heading for the block.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Ordered key-value entries.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<DisplayField>,
    },
    /// Plain preformatted text output (for example stdout or stderr).
    Text {
        /// Optional heading for the block.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Plain text body.
        content: String,
        /// Whether the text represents an error stream (such as stderr).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        /// Whether `content` was truncated for display.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        /// Optional count of lines omitted when `truncated` is `true`.
        #[serde(skip_serializing_if = "Option::is_none")]
        omitted_lines: Option<usize>,
    },
}

/// Streams plain characters from `input` after stripping 7-bit ANSI and 8-bit C1 escape
/// sequences and control characters, mapping C0 control bytes through `map_control`.
///
/// Translates 8-bit C1 controls (`U+0080..=U+009F`) to their 7-bit ECMA-48 `ESC` equivalents
/// before parsing so 8-bit CSI, OSC, DCS, and ST sequences are stripped completely. Stops parsing
/// immediately when `visit` returns [`ControlFlow::Break`].
pub fn visit_plain_chars<B>(
    input: &str,
    map_control: impl Fn(u8) -> Option<char>,
    visit: impl FnMut(char) -> ControlFlow<B>,
) -> ControlFlow<B> {
    let mut parser = Parser::<Utf8Parser>::new();
    let mut collector = PlainTextVisitor {
        map_control,
        visit,
        outcome: ControlFlow::Continue(()),
    };
    let mut utf8 = [0u8; 4];

    for ch in input.chars() {
        // Translate 8-bit C1 controls (`U+0080..=U+009F`) to their 7-bit ECMA-48 `ESC`
        // equivalents so `anstyle_parse`'s UTF-8 parser processes C1 control sequences instead
        // of printing them as two-byte UTF-8 characters.
        if let Ok(byte @ 0x80..=0x9f) = u8::try_from(ch) {
            parser.advance(&mut collector, b'\x1b');
            if collector.outcome.is_break() {
                break;
            }
            parser.advance(&mut collector, byte - 0x40);
        } else {
            for &byte in ch.encode_utf8(&mut utf8).as_bytes() {
                parser.advance(&mut collector, byte);
                if collector.outcome.is_break() {
                    break;
                }
            }
        }
        if collector.outcome.is_break() {
            break;
        }
    }

    collector.outcome
}

/// Strips 7-bit ANSI and 8-bit C1 escape sequences and control characters from `input`, mapping
/// C0 control bytes through `map_control`.
///
/// Translates 8-bit C1 controls (`U+0080..=U+009F`) to their 7-bit ECMA-48 `ESC` equivalents
/// before parsing so 8-bit CSI, OSC, DCS, and ST sequences are stripped completely. Returns
/// [`Cow::Borrowed`] when `input` contains no control characters that need stripping or remapping.
pub fn strip_ansi_and_controls_with(
    input: &str,
    map_control: impl Fn(u8) -> Option<char>,
) -> Cow<'_, str> {
    if input.chars().all(|ch| {
        !ch.is_control()
            || (!matches!(ch, '\x1b' | '\x7f')
                && ch.is_ascii()
                && map_control(ch as u8) == Some(ch))
    }) {
        return Cow::Borrowed(input);
    }

    let mut out = String::with_capacity(input.len());
    _ = visit_plain_chars(input, map_control, |ch| {
        out.push(ch);
        ControlFlow::<()>::Continue(())
    });
    Cow::Owned(out)
}

struct PlainTextVisitor<F, V, B> {
    map_control: F,
    visit: V,
    outcome: ControlFlow<B>,
}

impl<F, V, B> PlainTextVisitor<F, V, B>
where
    V: FnMut(char) -> ControlFlow<B>,
{
    fn emit(&mut self, ch: char) {
        if self.outcome.is_continue() {
            self.outcome = (self.visit)(ch);
        }
    }
}

impl<F, V, B> Perform for PlainTextVisitor<F, V, B>
where
    F: Fn(u8) -> Option<char>,
    V: FnMut(char) -> ControlFlow<B>,
{
    fn print(&mut self, c: char) {
        if !c.is_control() {
            self.emit(c);
        }
    }

    fn execute(&mut self, byte: u8) {
        if let Some(ch) = (self.map_control)(byte) {
            self.emit(ch);
        }
    }
}

/// Normalizes `input` to one trimmed line capped at [`MAX_SUMMARY_CHARS`] Unicode scalar values.
///
/// Strips 7-bit ANSI and 8-bit C1 escape sequences, collapses control characters and runs of
/// whitespace into single spaces, and appends `"..."` when shortened. Returns `None` if no
/// non-whitespace characters remain.
pub fn sanitize_single_line(input: &str) -> Option<String> {
    sanitize_single_line_checked(input, MAX_SUMMARY_CHARS).0
}

/// Normalizes `input` to a single trimmed line capped at `max_chars` Unicode scalar values,
/// returning `(sanitized, was_truncated)`.
///
/// Strips 7-bit ANSI and 8-bit C1 escape sequences, collapses control characters and runs of
/// whitespace into single spaces, and appends `"..."` when shortened and `max_chars >= 3`. The
/// returned string never exceeds `max_chars` scalar values. Returns `(None, false)` if no
/// non-whitespace characters remain, or `(None, true)` when `max_chars == 0` and non-whitespace
/// characters were present.
pub fn sanitize_single_line_checked(input: &str, max_chars: usize) -> (Option<String>, bool) {
    let mut normalized = String::with_capacity(input.len().min(max_chars.saturating_add(3)));
    let mut char_count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;

    _ = visit_plain_chars(
        input,
        |_| Some(' '),
        |ch| {
            if ch.is_control() || ch.is_whitespace() {
                if char_count > 0 {
                    pending_space = true;
                }
                return ControlFlow::Continue(());
            }

            if pending_space {
                if char_count.saturating_add(1) >= max_chars {
                    truncated = true;
                    return ControlFlow::Break(());
                }
                normalized.push(' ');
                char_count += 1;
                pending_space = false;
            }

            if char_count >= max_chars {
                truncated = true;
                return ControlFlow::Break(());
            }
            normalized.push(ch);
            char_count += 1;
            ControlFlow::Continue(())
        },
    );

    if normalized.is_empty() {
        return (None, truncated);
    }

    if truncated && max_chars >= 3 {
        let keep = max_chars - 3;
        if let Some((prefix_end, _)) = normalized.char_indices().nth(keep) {
            normalized.truncate(prefix_end);
        }
        normalized.push_str("...");
    }

    (Some(normalized), truncated)
}

/// Truncates `input` line by line to at most `max_lines` lines and `max_bytes` UTF-8 bytes.
///
/// Strips `\r` from `\r\n` line endings and slices oversized single lines at a UTF-8 character
/// boundary via [`str::floor_char_boundary`]. Returns `(text, truncated, omitted_lines)`.
pub fn truncate_display_text(
    input: &str,
    max_lines: usize,
    max_bytes: usize,
) -> (String, bool, Option<usize>) {
    let mut out = String::new();
    let mut lines = 0usize;
    let mut truncated = false;
    let mut dropped = 0usize;
    let mut iter = input.lines();

    while let Some(line) = iter.next() {
        if lines >= max_lines {
            truncated = true;
            dropped = 1 + iter.count();
            break;
        }

        if lines == 0 {
            if line.len() > max_bytes {
                let end = line.floor_char_boundary(max_bytes);
                out.push_str(&line[..end]);
                truncated = true;
                dropped = iter.count();
                break;
            }
            out.push_str(line);
            lines += 1;
            continue;
        }

        if out.len() + 1 + line.len() > max_bytes {
            truncated = true;
            dropped = 1 + iter.count();
            break;
        }

        out.push('\n');
        out.push_str(line);
        lines += 1;
    }

    (out, truncated, (dropped > 0).then_some(dropped))
}

/// Extracts a concise single-line summary from `arguments` using the optional `display_arg` key.
///
/// Supports JSON strings, arrays of strings (joined with `", "`), numbers, and booleans. Returns
/// `None` when `display_arg` is unset, missing, `null`, an object, or empty after sanitization.
pub fn extract_display_summary(display_arg: Option<&str>, arguments: &Value) -> Option<String> {
    let key = display_arg?;
    let value = arguments.get(key)?;

    match value {
        Value::String(s) => sanitize_single_line(s),

        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .filter_map(sanitize_single_line)
                .collect();
            if parts.is_empty() {
                None
            } else {
                sanitize_single_line(&parts.join(", "))
            }
        }

        Value::Number(n) => sanitize_single_line(&n.to_string()),

        Value::Bool(b) => Some(b.to_string()),

        Value::Null | Value::Object(_) => None,
    }
}

/// Returns the lowercase file extension for `path`, if present and valid UTF-8.
pub fn lang_from_path(path: &str) -> Option<String> {
    let ext = Path::new(path).extension()?.to_str()?;
    if ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// Builds a [`ToolDisplay`] for a file diff with structured text, counts, and clamped unified diff.
pub fn build_diff_display(path: &str, old_text: Option<&str>, new_text: &str) -> ToolDisplay {
    let (block, additions, deletions) = compute_diff_block(path, old_text, new_text);
    ToolDisplay::default()
        .with_summary(path.to_owned())
        .with_preview(format!("+{additions} -{deletions}"))
        .with_block(block)
}

/// Builds a [`DisplayBlock::Diff`] with structured `old_text` / `new_text`, 1-indexed `start_line`,
/// line counts, and clamped unified diff text.
///
/// Omits both `old_text` and `new_text` when their combined byte length exceeds
/// [`MAX_DIFF_TEXT_BYTES`], preserving the lossless contract without truncating file snapshots.
pub fn build_diff_block(path: &str, old_text: Option<&str>, new_text: &str) -> DisplayBlock {
    compute_diff_block(path, old_text, new_text).0
}

fn compute_diff_block(
    path: &str,
    old_text: Option<&str>,
    new_text: &str,
) -> (DisplayBlock, usize, usize) {
    let diff_old = normalize_for_diff(old_text.unwrap_or_default());
    let diff_new = normalize_for_diff(new_text);
    let diff = TextDiff::from_lines(diff_old.as_ref(), diff_new.as_ref());
    let mut additions = 0usize;
    let mut deletions = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => additions += 1,
            ChangeTag::Delete => deletions += 1,
            ChangeTag::Equal => {}
        }
    }

    let max_line = diff.new_len().max(1);
    let start_line = diff
        .ops()
        .iter()
        .find(|op| op.tag() != DiffTag::Equal)
        .map(|op| (op.new_range().start + 1).min(max_line));

    let raw_diff = diff
        .unified_diff()
        .context_radius(DIFF_CONTEXT_LINES)
        .to_string();
    let (content, truncated, omitted_lines) = truncate_display_text(
        raw_diff.trim_end_matches('\n'),
        MAX_DISPLAY_LINES,
        MAX_DISPLAY_BYTES,
    );

    let total_text_bytes = old_text.map_or(0, str::len).saturating_add(new_text.len());
    let (stored_old, stored_new) = if total_text_bytes > MAX_DIFF_TEXT_BYTES {
        (None, None)
    } else {
        (old_text.map(str::to_owned), Some(new_text.to_owned()))
    };

    let block = DisplayBlock::Diff {
        path: Some(path.to_owned()),
        lang: lang_from_path(path),
        start_line,
        additions: Some(additions),
        deletions: Some(deletions),
        old_text: stored_old,
        new_text: stored_new,
        content,
        truncated,
        omitted_lines,
    };
    (block, additions, deletions)
}

fn normalize_for_diff(text: &str) -> Cow<'_, str> {
    let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if stripped.contains("\r\n") {
        Cow::Owned(stripped.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(stripped)
    }
}

fn clamp_block(block: DisplayBlock) -> DisplayBlock {
    match block {
        DisplayBlock::Code {
            lang,
            title,
            start_line,
            content,
            truncated,
            omitted_lines,
        } => {
            let (content, truncated, omitted_lines) =
                clamp_content(&content, truncated, omitted_lines);
            DisplayBlock::Code {
                lang: lang.as_deref().and_then(sanitize_single_line),
                title: title.as_deref().and_then(sanitize_single_line),
                start_line,
                content,
                truncated,
                omitted_lines,
            }
        }

        DisplayBlock::Diff {
            path,
            lang,
            start_line,
            additions,
            deletions,
            old_text,
            new_text,
            content,
            truncated,
            omitted_lines,
        } => {
            let (content, truncated, omitted_lines) =
                clamp_content(&content, truncated, omitted_lines);
            let (old_text, new_text) = bound_diff_texts(old_text, new_text);
            DisplayBlock::Diff {
                path: path.as_deref().and_then(sanitize_single_line),
                lang: lang.as_deref().and_then(sanitize_single_line),
                start_line,
                additions,
                deletions,
                old_text,
                new_text,
                content,
                truncated,
                omitted_lines,
            }
        }

        DisplayBlock::Markdown {
            title,
            content,
            truncated,
            omitted_lines,
        } => {
            let (content, truncated, omitted_lines) =
                clamp_content(&content, truncated, omitted_lines);
            DisplayBlock::Markdown {
                title: title.as_deref().and_then(sanitize_single_line),
                content,
                truncated,
                omitted_lines,
            }
        }

        DisplayBlock::Fields { title, fields } => {
            let fields = fields
                .into_iter()
                .filter_map(|field| {
                    let key = sanitize_single_line(&field.key)?;
                    let value = sanitize_single_line(&field.value).unwrap_or_default();
                    Some(DisplayField { key, value })
                })
                .take(MAX_DISPLAY_FIELDS)
                .collect();
            DisplayBlock::Fields {
                title: title.as_deref().and_then(sanitize_single_line),
                fields,
            }
        }

        DisplayBlock::Text {
            title,
            content,
            is_error,
            truncated,
            omitted_lines,
        } => {
            let (content, truncated, omitted_lines) =
                clamp_content(&content, truncated, omitted_lines);
            DisplayBlock::Text {
                title: title.as_deref().and_then(sanitize_single_line),
                content,
                is_error,
                truncated,
                omitted_lines,
            }
        }
    }
}

fn clamp_content(
    content: &str,
    truncated: bool,
    omitted_lines: Option<usize>,
) -> (String, bool, Option<usize>) {
    let (content, was_truncated, dropped) =
        truncate_display_text(content, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
    let truncated = truncated || was_truncated;
    let omitted_lines = truncated
        .then(|| {
            omitted_lines
                .unwrap_or(0)
                .saturating_add(dropped.unwrap_or(0))
        })
        .filter(|&n| n > 0);
    (content, truncated, omitted_lines)
}

fn bound_diff_texts(
    old_text: Option<String>,
    new_text: Option<String>,
) -> (Option<String>, Option<String>) {
    let total = old_text
        .as_deref()
        .map_or(0, str::len)
        .saturating_add(new_text.as_deref().map_or(0, str::len));
    if total > MAX_DIFF_TEXT_BYTES {
        (None, None)
    } else {
        (old_text, new_text)
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use indoc::indoc;
    use serde_json::json;

    use super::{
        DisplayBlock, DisplayField, MAX_DIFF_TEXT_BYTES, MAX_DISPLAY_BLOCKS, MAX_DISPLAY_BYTES,
        MAX_DISPLAY_FIELDS, MAX_DISPLAY_LINES, MAX_SUMMARY_CHARS, ToolDisplay, build_diff_block,
        build_diff_display, extract_display_summary, lang_from_path, sanitize_single_line,
        sanitize_single_line_checked, strip_ansi_and_controls_with, truncate_display_text,
    };

    #[test]
    fn tool_display_from_value_deserializes_and_clamps() {
        let oversized = (0..MAX_DISPLAY_LINES + 5)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = ToolDisplay::from_value(json!({
            "summary": "  hello\nworld  ",
            "blocks": [{ "type": "text", "content": oversized }]
        }))
        .expect("parse and clamp ToolDisplay");
        assert_eq!(parsed.summary.as_deref(), Some("hello world"));
        assert!(matches!(
            &parsed.blocks[0],
            DisplayBlock::Text {
                truncated: true,
                omitted_lines: Some(5),
                ..
            }
        ));
        assert!(ToolDisplay::from_value(json!("not-an-object")).is_err());
    }

    #[test]
    fn strip_ansi_and_controls_with_borrows_clean_input_and_strips_7bit_and_8bit_sequences() {
        let keep_tab = |byte: u8| (byte == b'\t').then_some('\t');
        let tab_to_space = |byte: u8| (byte == b'\t').then_some(' ');

        assert!(matches!(
            strip_ansi_and_controls_with("plain\ttext", keep_tab),
            Cow::Borrowed("plain\ttext")
        ));
        assert!(matches!(
            strip_ansi_and_controls_with("plain\ttext", tab_to_space),
            Cow::Owned(ref s) if s == "plain text"
        ));
        assert!(matches!(
            strip_ansi_and_controls_with(concat!("\x1b[31m", "ok\x7f"), |b| Some(char::from(b))),
            Cow::Owned(ref s) if s == "ok"
        ));

        let cases = [
            ("7-bit CSI", concat!("\x1b[31m", "red", "\x1b[0m"), "red"),
            (
                "8-bit CSI",
                concat!("\u{009b}31m", "red", "\u{009b}0m"),
                "red",
            ),
            ("8-bit OSC and ST", "a\u{009d}0;title\u{009c}b", "ab"),
            ("8-bit DCS and ST", "a\u{0090}ignored\u{009c}b", "ab"),
            ("bare C1 controls", "a\u{0085}b\u{0088}c\u{009b}", "abc"),
            ("C0 controls dropped", "a\x00\x07\nb", "ab"),
        ];

        for (label, input, expected) in cases {
            let stripped = strip_ansi_and_controls_with(input, keep_tab);
            assert!(matches!(stripped, Cow::Owned(_)), "{label}");
            assert_eq!(stripped, expected, "{label}");
        }
    }

    #[test]
    fn sanitize_single_line_collapses_controls_whitespace_and_clamps_unicode() {
        assert_eq!(sanitize_single_line(""), None);
        assert_eq!(sanitize_single_line("   \t\r\n\x1b\x00  "), None);
        assert_eq!(
            sanitize_single_line("  cargo\ttest\r\n--all\x07\u{0085}targets  "),
            Some("cargo test --all targets".into())
        );

        let exact = "a".repeat(MAX_SUMMARY_CHARS);
        assert_eq!(sanitize_single_line(&exact), Some(exact.clone()));
        assert_eq!(sanitize_single_line(&format!("{exact}   ")), Some(exact));

        let multibyte = "🦀".repeat(MAX_SUMMARY_CHARS + 5);
        let clamped = sanitize_single_line(&multibyte).expect("sanitize multibyte line");
        assert_eq!(clamped.chars().count(), MAX_SUMMARY_CHARS);
        assert!(clamped.ends_with("..."));
        assert!(clamped.starts_with(&"🦀".repeat(MAX_SUMMARY_CHARS - 3)));
    }

    #[test]
    fn sanitize_single_line_strips_ansi_escape_sequences() {
        assert_eq!(
            sanitize_single_line(concat!("foo\x1b[31m", "bar\x1b[0m")),
            Some("foobar".into())
        );
        assert_eq!(
            sanitize_single_line(concat!("\x1b[31m", "turn 1\n·\tread\x1b[0m")),
            Some("turn 1 · read".into())
        );
        assert_eq!(sanitize_single_line("\x1b[31m   \x1b[0m"), None);
        assert_eq!(
            sanitize_single_line(concat!("title\x1b]0;window title\x07", " ok")),
            Some("title ok".into())
        );
        assert_eq!(
            sanitize_single_line(concat!(
                "link \x1b]8;;https://example.com\x1b\\",
                "here\x1b]8;;\x1b\\"
            )),
            Some("link here".into())
        );
        assert_eq!(
            sanitize_single_line(concat!(
                "a-\x1bP",
                "ignored\x1b\\",
                "b-\x1b_",
                "app data\x1b\\",
                "c-\x1b(B",
                "d-\x1bM",
                "e"
            )),
            Some("a-b-c-d-e".into())
        );
        assert_eq!(
            sanitize_single_line_checked(concat!("\x1b[31m", "abc\x1b[0m"), 3),
            (Some("abc".into()), false)
        );
        assert_eq!(sanitize_single_line("ok\x1b[31"), Some("ok".into()));
        assert_eq!(
            sanitize_single_line(concat!("foo\x1b\x1b[31m", "bar\x1b[0m")),
            Some("foobar".into())
        );
        assert_eq!(
            sanitize_single_line(concat!("foo\x1b[1\x1b[31m", "bar")),
            Some("foobar".into())
        );
        assert_eq!(
            sanitize_single_line(concat!("foo\x1bM\n", "bar")),
            Some("foo bar".into())
        );
        assert_eq!(
            sanitize_single_line(concat!("foo\x1b(\x1b[31m", "bar")),
            Some("foobar".into())
        );
        assert_eq!(
            sanitize_single_line(concat!("\u{009b}31m", "red", "\u{009b}0m")),
            Some("red".into())
        );
        assert_eq!(
            sanitize_single_line("a \u{009d}0;title\u{009c} b"),
            Some("a b".into())
        );
        assert_eq!(
            sanitize_single_line("a \u{0090}ignored\u{009c} b"),
            Some("a b".into())
        );
    }

    #[test]
    fn sanitize_single_line_checked_respects_small_max_chars() {
        assert_eq!(sanitize_single_line_checked("abcdef", 0), (None, true));
        assert_eq!(sanitize_single_line_checked("   ", 0), (None, false));
        assert_eq!(
            sanitize_single_line_checked("abcdef", 1),
            (Some("a".into()), true)
        );
        assert_eq!(
            sanitize_single_line_checked("abcdef", 2),
            (Some("ab".into()), true)
        );
        assert_eq!(
            sanitize_single_line_checked("abcdef", 3),
            (Some("...".into()), true)
        );
        assert_eq!(
            sanitize_single_line_checked("abcdef", 4),
            (Some("a...".into()), true)
        );
        assert_eq!(
            sanitize_single_line_checked("ab", 2),
            (Some("ab".into()), false)
        );
        assert_eq!(
            sanitize_single_line_checked("a b", 2),
            (Some("a".into()), true)
        );
    }

    #[test]
    fn truncate_display_text_handles_crlf_line_limit_byte_limit_and_utf8_boundaries() {
        assert_eq!(
            truncate_display_text("", 10, 100),
            (String::new(), false, None)
        );
        assert_eq!(
            truncate_display_text("a\r\nb\r\n", 10, 100),
            ("a\nb".into(), false, None)
        );
        assert_eq!(
            truncate_display_text("\n\nthird\n", 10, 100),
            ("\n\nthird".into(), false, None)
        );
        assert_eq!(
            truncate_display_text("one\r\ntwo\r\nthree", 2, 100),
            ("one\ntwo".into(), true, Some(1))
        );
        assert_eq!(
            truncate_display_text(
                indoc! {"
                    first
                    second
                    third"
                },
                10,
                10
            ),
            ("first".into(), true, Some(2))
        );

        let emojis = "🦀🦀🦀";
        let (sliced, truncated, omitted_lines) = truncate_display_text(emojis, 10, 10);
        assert!(truncated);
        assert_eq!(sliced, "🦀🦀");
        assert!(sliced.len() <= 10);
        assert_eq!(omitted_lines, None);
    }

    #[test]
    fn extract_display_summary_handles_supported_and_ignored_json_types() {
        let args = json!({
            "path": "  src/main.rs\n",
            "names": ["alpha", "  ", "beta\tgamma", 42],
            "empty_arr": ["", "   "],
            "count": 42,
            "flag": true,
            "nothing": null,
            "nested": { "a": 1 },
        });

        assert_eq!(
            extract_display_summary(Some("path"), &args),
            Some("src/main.rs".into())
        );
        assert_eq!(
            extract_display_summary(Some("names"), &args),
            Some("alpha, beta gamma".into())
        );
        assert_eq!(extract_display_summary(Some("empty_arr"), &args), None);
        assert_eq!(
            extract_display_summary(Some("count"), &args),
            Some("42".into())
        );
        assert_eq!(
            extract_display_summary(Some("flag"), &args),
            Some("true".into())
        );
        assert_eq!(extract_display_summary(Some("nothing"), &args), None);
        assert_eq!(extract_display_summary(Some("nested"), &args), None);
        assert_eq!(extract_display_summary(Some("missing"), &args), None);
        assert_eq!(extract_display_summary(None, &args), None);
    }

    #[test]
    fn lang_from_path_extracts_lowercase_extension() {
        assert_eq!(lang_from_path("src/main.rs"), Some("rs".into()));
        assert_eq!(lang_from_path("README.MD"), Some("md".into()));
        assert_eq!(lang_from_path("archive.tar.GZ"), Some("gz".into()));
        assert_eq!(lang_from_path("Makefile"), None);
        assert_eq!(lang_from_path(".gitignore"), None);
    }

    #[test]
    fn build_diff_block_populates_structured_fields_for_edit_create_and_delete() {
        let edit_block = build_diff_block(
            "src/lib.rs",
            Some("line1\nold\nline3\n"),
            "line1\nnew\nline3\n",
        );
        assert!(matches!(
            edit_block,
            DisplayBlock::Diff {
                path: Some(ref p),
                lang: Some(ref l),
                start_line: Some(2),
                additions: Some(1),
                deletions: Some(1),
                old_text: Some(ref old),
                new_text: Some(ref new),
                ..
            } if p == "src/lib.rs"
                && l == "rs"
                && old == "line1\nold\nline3\n"
                && new == "line1\nnew\nline3\n"
        ));

        let create_block = build_diff_block("new.txt", None, "alpha\nbeta\n");
        assert!(matches!(
            create_block,
            DisplayBlock::Diff {
                start_line: Some(1),
                additions: Some(2),
                deletions: Some(0),
                old_text: None,
                new_text: Some(ref new),
                ..
            } if new == "alpha\nbeta\n"
        ));

        let delete_block = build_diff_block("gone.txt", Some("a\nb\n"), "");
        assert!(matches!(
            delete_block,
            DisplayBlock::Diff {
                start_line: Some(1),
                additions: Some(0),
                deletions: Some(2),
                old_text: Some(ref old),
                new_text: Some(ref new),
                ..
            } if old == "a\nb\n" && new.is_empty()
        ));

        let trailing_delete = build_diff_block("trim.txt", Some("a\nb\nc\n"), "a\nb\n");
        assert!(matches!(
            trailing_delete,
            DisplayBlock::Diff {
                start_line: Some(2),
                additions: Some(0),
                deletions: Some(1),
                ..
            }
        ));

        let noop_block = build_diff_block("same.txt", Some("a\nb\n"), "a\nb\n");
        assert!(matches!(
            noop_block,
            DisplayBlock::Diff {
                start_line: None,
                additions: Some(0),
                deletions: Some(0),
                ref content,
                ..
            } if content.is_empty()
        ));
    }

    #[test]
    fn build_diff_block_normalizes_bom_crlf_caps_snapshots_and_builds_display() {
        let bom_crlf = build_diff_block(
            "win.txt",
            Some("\u{FEFF}hello\r\nworld\r\n"),
            "\u{FEFF}hi\r\nworld\r\n",
        );
        assert!(matches!(
            bom_crlf,
            DisplayBlock::Diff {
                start_line: Some(1),
                additions: Some(1),
                deletions: Some(1),
                old_text: Some(ref old),
                new_text: Some(ref new),
                ref content,
                ..
            } if old == "\u{FEFF}hello\r\nworld\r\n"
                && new == "\u{FEFF}hi\r\nworld\r\n"
                && content.contains("-hello")
                && content.contains("+hi")
                && !content.contains('\u{FEFF}')
                && !content.contains('\r')
        ));

        let huge = "x".repeat(MAX_DIFF_TEXT_BYTES + 1);
        let capped_block = build_diff_block("huge.txt", None, &huge);
        assert!(matches!(
            capped_block,
            DisplayBlock::Diff {
                start_line: Some(1),
                old_text: None,
                new_text: None,
                ..
            }
        ));

        let half_over = "a".repeat(MAX_DIFF_TEXT_BYTES / 2 + 1);
        let half_over_new = "b".repeat(MAX_DIFF_TEXT_BYTES / 2 + 1);
        let split_capped = build_diff_block("split.txt", Some(&half_over), &half_over_new);
        assert!(matches!(
            split_capped,
            DisplayBlock::Diff {
                start_line: Some(1),
                old_text: None,
                new_text: None,
                ..
            }
        ));

        let display = build_diff_display(
            "src/lib.rs",
            Some("line1\nold\nline3\n"),
            "line1\nnew\nline3\n",
        );
        assert_eq!(display.summary.as_deref(), Some("src/lib.rs"));
        assert_eq!(display.preview.as_deref(), Some("+1 -1"));
        assert_eq!(display.blocks.len(), 1);
    }

    #[test]
    fn tool_display_clamp_sanitizes_headers_fields_and_bounds_blocks() {
        let huge_lines = (0..MAX_DISPLAY_LINES + 10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let huge_bytes = "x".repeat(MAX_DISPLAY_BYTES + 64);

        let display = ToolDisplay::default()
            .with_summary("  hello\nworld  ")
            .with_preview("\t\r\n")
            .with_block(DisplayBlock::Code {
                lang: Some(" RS\n".into()),
                title: Some("  snippet\t".into()),
                start_line: Some(1),
                content: huge_lines,
                truncated: false,
                omitted_lines: None,
            })
            .with_block(DisplayBlock::Text {
                title: None,
                content: huge_bytes,
                is_error: false,
                truncated: false,
                omitted_lines: None,
            })
            .with_block(DisplayBlock::Fields {
                title: Some("  Info\n".into()),
                fields: vec![
                    DisplayField {
                        key: "  k\t1 ".into(),
                        value: "v\n1".into(),
                    },
                    DisplayField {
                        key: "   ".into(),
                        value: "dropped".into(),
                    },
                ],
            })
            .clamp();

        assert_eq!(display.summary.as_deref(), Some("hello world"));
        assert_eq!(display.preview, None);

        match &display.blocks[0] {
            DisplayBlock::Code {
                lang,
                title,
                content,
                truncated,
                omitted_lines,
                ..
            } => {
                assert_eq!(lang.as_deref(), Some("RS"));
                assert_eq!(title.as_deref(), Some("snippet"));
                assert_eq!(content.lines().count(), MAX_DISPLAY_LINES);
                assert!(*truncated);
                assert_eq!(*omitted_lines, Some(10));
            }
            other => panic!("expected Code block, got {other:?}"),
        }

        match &display.blocks[1] {
            DisplayBlock::Text {
                content,
                truncated,
                omitted_lines,
                ..
            } => {
                assert_eq!(content.len(), MAX_DISPLAY_BYTES);
                assert!(*truncated);
                assert_eq!(*omitted_lines, None);
            }
            other => panic!("expected Text block, got {other:?}"),
        }

        match &display.blocks[2] {
            DisplayBlock::Fields { title, fields } => {
                assert_eq!(title.as_deref(), Some("Info"));
                assert_eq!(
                    fields,
                    &vec![DisplayField {
                        key: "k 1".into(),
                        value: "v 1".into(),
                    }]
                );
            }
            other => panic!("expected Fields block, got {other:?}"),
        }
    }

    #[test]
    fn tool_display_clamp_accumulates_and_preserves_omitted_lines() {
        let extra_lines = (0..MAX_DISPLAY_LINES + 15)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        let display = ToolDisplay::default()
            .with_block(DisplayBlock::Code {
                lang: None,
                title: None,
                start_line: None,
                content: extra_lines.clone(),
                truncated: false,
                omitted_lines: None,
            })
            .with_block(DisplayBlock::Diff {
                path: None,
                lang: None,
                start_line: Some(3),
                additions: None,
                deletions: None,
                old_text: Some(extra_lines.clone()),
                new_text: Some(extra_lines.clone()),
                content: extra_lines.clone(),
                truncated: true,
                omitted_lines: Some(5),
            })
            .with_block(DisplayBlock::Markdown {
                title: None,
                content: "short".into(),
                truncated: true,
                omitted_lines: Some(7),
            })
            .with_block(DisplayBlock::Text {
                title: None,
                content: "zero".into(),
                is_error: false,
                truncated: true,
                omitted_lines: Some(0),
            })
            .with_block(DisplayBlock::Text {
                title: None,
                content: "not truncated".into(),
                is_error: false,
                truncated: false,
                omitted_lines: Some(9),
            })
            .clamp();

        assert!(matches!(
            display.blocks[0],
            DisplayBlock::Code {
                truncated: true,
                omitted_lines: Some(15),
                ..
            }
        ));
        assert!(matches!(
            &display.blocks[1],
            DisplayBlock::Diff {
                start_line: Some(3),
                old_text: Some(old),
                new_text: Some(new),
                truncated: true,
                omitted_lines: Some(20),
                ..
            } if old == &extra_lines && new == &extra_lines
        ));
        assert!(matches!(
            display.blocks[2],
            DisplayBlock::Markdown {
                truncated: true,
                omitted_lines: Some(7),
                ..
            }
        ));
        assert!(matches!(
            display.blocks[3],
            DisplayBlock::Text {
                truncated: true,
                omitted_lines: None,
                ..
            }
        ));
        assert!(matches!(
            display.blocks[4],
            DisplayBlock::Text {
                truncated: false,
                omitted_lines: None,
                ..
            }
        ));
    }

    #[test]
    fn tool_display_clamp_drops_both_diff_texts_when_combined_size_exceeds_cap() {
        let diff = indoc! {"
            @@ -1,1 +1,1 @@
            -a
            +b"
        };
        let old_text = "a".repeat(MAX_DIFF_TEXT_BYTES / 2);
        let new_text = "b".repeat(MAX_DIFF_TEXT_BYTES - old_text.len());
        let at_limit = ToolDisplay::default()
            .with_block(DisplayBlock::Diff {
                path: Some("ok.rs".into()),
                lang: Some("rs".into()),
                start_line: Some(4),
                additions: Some(1),
                deletions: Some(1),
                old_text: Some(old_text.clone()),
                new_text: Some(new_text.clone()),
                content: diff.into(),
                truncated: false,
                omitted_lines: None,
            })
            .clamp();
        assert!(matches!(
            &at_limit.blocks[0],
            DisplayBlock::Diff {
                start_line: Some(4),
                old_text: Some(old),
                new_text: Some(new),
                ..
            } if old == &old_text && new == &new_text
        ));

        let over_limit = ToolDisplay::default()
            .with_block(DisplayBlock::Diff {
                path: Some("big.rs".into()),
                lang: Some("rs".into()),
                start_line: Some(7),
                additions: Some(1),
                deletions: Some(1),
                old_text: Some(old_text),
                new_text: Some(new_text + "b"),
                content: diff.into(),
                truncated: false,
                omitted_lines: None,
            })
            .clamp();
        assert!(matches!(
            &over_limit.blocks[0],
            DisplayBlock::Diff {
                start_line: Some(7),
                old_text: None,
                new_text: None,
                content,
                ..
            } if content == diff
        ));
    }

    #[test]
    fn tool_display_clamp_caps_block_and_field_counts() {
        let mut display = ToolDisplay::default();
        for idx in 0..MAX_DISPLAY_BLOCKS + 10 {
            display.blocks.push(DisplayBlock::Text {
                title: None,
                content: format!("block {idx}"),
                is_error: false,
                truncated: false,
                omitted_lines: None,
            });
        }
        let clamped_blocks = display.clamp();
        let last_block_idx = MAX_DISPLAY_BLOCKS - 1;
        assert_eq!(clamped_blocks.blocks.len(), MAX_DISPLAY_BLOCKS);
        assert!(matches!(
            &clamped_blocks.blocks[last_block_idx],
            DisplayBlock::Text { content, .. } if content == &format!("block {last_block_idx}")
        ));

        let fields = (0..MAX_DISPLAY_FIELDS + 10)
            .map(|idx| DisplayField {
                key: format!("k{idx}"),
                value: format!("v{idx}"),
            })
            .collect();
        let clamped_fields = ToolDisplay::default()
            .with_block(DisplayBlock::Fields {
                title: Some("Many".into()),
                fields,
            })
            .clamp();
        let last_field_idx = MAX_DISPLAY_FIELDS - 1;
        match &clamped_fields.blocks[0] {
            DisplayBlock::Fields { fields, .. } => {
                assert_eq!(fields.len(), MAX_DISPLAY_FIELDS);
                assert_eq!(fields[last_field_idx].key, format!("k{last_field_idx}"));
            }
            other => panic!("expected Fields block, got {other:?}"),
        }
    }

    #[test]
    fn tool_display_skips_unknown_block_variants_and_rejects_non_array_blocks() {
        let parsed = ToolDisplay::from_value(json!({
            "summary": "mixed",
            "blocks": [
                { "type": "text", "content": "before" },
                { "type": "future_chart", "series": [1, 2, 3] },
                { "type": "markdown", "content": "**after**" }
            ]
        }))
        .expect("unknown DisplayBlock variants should be skipped");
        assert_eq!(parsed.summary.as_deref(), Some("mixed"));
        assert_eq!(
            parsed.blocks,
            vec![
                DisplayBlock::Text {
                    title: None,
                    content: "before".into(),
                    is_error: false,
                    truncated: false,
                    omitted_lines: None,
                },
                DisplayBlock::Markdown {
                    title: None,
                    content: "**after**".into(),
                    truncated: false,
                    omitted_lines: None,
                },
            ]
        );

        assert!(ToolDisplay::from_value(json!({ "blocks": "not-an-array" })).is_err());
    }
}
