//! Wire-matching presentation payloads for tool invocations and results.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Maximum number of lines retained in a single [`DisplayBlock`] after clamping.
pub const MAX_DISPLAY_LINES: usize = 200;

/// Maximum UTF-8 byte length retained in a single [`DisplayBlock`] after clamping.
pub const MAX_DISPLAY_BYTES: usize = 16 * 1024;

/// Maximum Unicode scalar values retained in single-line display summaries and previews.
pub const MAX_SUMMARY_CHARS: usize = 120;

/// Structured presentation metadata returned alongside a tool's model-facing text output.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDisplay {
    /// Optional single-line header summary identifying the target of the tool call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional compact single-line status or result preview (for example `"+4 -2"` or `"42 lines"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Ordered semantic content blocks rendered when expanding the tool output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<DisplayBlock>,
}

impl ToolDisplay {
    /// Returns `true` when `summary`, `preview`, and `blocks` are all empty.
    #[must_use]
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
}

/// Key-value pair rendered inside [`DisplayBlock::Fields`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayField {
    /// Field label.
    pub key: String,
    /// Single-line field value.
    pub value: String,
}

/// Semantic content block inside [`ToolDisplay`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        /// Optional count of added lines.
        #[serde(skip_serializing_if = "Option::is_none")]
        additions: Option<usize>,
        /// Optional count of deleted lines.
        #[serde(skip_serializing_if = "Option::is_none")]
        deletions: Option<usize>,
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

/// Normalizes `input` to a trimmed single line of at most [`MAX_SUMMARY_CHARS`] scalar values.
///
/// Collapses control characters and runs of whitespace into single spaces, appending `"..."` when
/// shortened. Returns `None` if no non-whitespace characters remain.
#[must_use]
pub fn sanitize_single_line(input: &str) -> Option<String> {
    let mut normalized = String::with_capacity(input.len().min(MAX_SUMMARY_CHARS + 3));
    let mut char_count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;

    for ch in input.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if char_count > 0 {
                pending_space = true;
            }
            continue;
        }

        if pending_space {
            if char_count >= MAX_SUMMARY_CHARS {
                truncated = true;
                break;
            }
            normalized.push(' ');
            char_count += 1;
            pending_space = false;
        }

        if char_count >= MAX_SUMMARY_CHARS {
            truncated = true;
            break;
        }
        normalized.push(ch);
        char_count += 1;
    }

    if normalized.is_empty() {
        return None;
    }

    if truncated {
        let keep = MAX_SUMMARY_CHARS.saturating_sub(3);
        if let Some((prefix_end, _)) = normalized.char_indices().nth(keep) {
            normalized.truncate(prefix_end);
        }
        normalized.push_str("...");
    }

    Some(normalized)
}

/// Truncates `input` line by line to at most `max_lines` lines and `max_bytes` UTF-8 bytes.
///
/// Strips `\r` from `\r\n` line endings and slices oversized single lines at a UTF-8 character
/// boundary via [`str::floor_char_boundary`]. Returns `(text, truncated, omitted_lines)`.
#[must_use]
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

/// Returns the lowercase file extension for `path`, if present and valid UTF-8.
#[must_use]
pub fn lang_from_path(path: &str) -> Option<String> {
    let ext = Path::new(path).extension()?.to_str()?;
    if ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// Builds a clamped [`DisplayBlock::Code`] for `path` starting at `start_line`.
#[must_use]
pub(crate) fn clamped_code_block(path: &str, start_line: usize, content: &str) -> DisplayBlock {
    let (snippet, truncated, omitted_lines) =
        truncate_display_text(content, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
    DisplayBlock::Code {
        lang: lang_from_path(path),
        title: None,
        start_line: Some(start_line),
        content: snippet,
        truncated,
        omitted_lines,
    }
}

/// Builds a [`ToolDisplay`] for a unified diff with clamped content and `omitted_lines`.
#[must_use]
pub(crate) fn build_diff_display(
    path: &str,
    additions: usize,
    deletions: usize,
    raw_diff: &str,
) -> ToolDisplay {
    let (content, truncated, omitted_lines) =
        truncate_display_text(raw_diff, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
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
            omitted_lines,
        });
    }
    display
}

/// Builds a clamped [`DisplayBlock::Text`] combining stream-level and display-level truncation.
///
/// Drops `omitted_lines` when `stream_truncated` is `true`, because the bounded stream buffer does
/// not know the total line count of the spilled stream.
#[must_use]
pub(crate) fn clamped_text_block(
    title: Option<String>,
    text: &str,
    is_error: bool,
    stream_truncated: bool,
) -> DisplayBlock {
    let (content, display_truncated, omitted_lines) =
        truncate_display_text(text, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
    DisplayBlock::Text {
        title,
        content,
        is_error,
        truncated: stream_truncated || display_truncated,
        omitted_lines: if stream_truncated {
            None
        } else {
            omitted_lines
        },
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use serde_json::json;

    use super::*;

    #[test]
    fn tool_display_round_trips_and_matches_ox_core_wire_contract() {
        let empty = ToolDisplay::default();
        assert!(empty.is_empty());
        assert_eq!(
            serde_json::to_value(&empty).expect("serialize empty"),
            json!({})
        );

        let display = ToolDisplay::default()
            .with_summary("src/lib.rs")
            .with_preview("+2 -1")
            .with_block(DisplayBlock::Code {
                lang: Some("rs".into()),
                title: None,
                start_line: Some(10),
                content: "fn main() {}".into(),
                truncated: false,
                omitted_lines: None,
            })
            .with_block(DisplayBlock::Diff {
                path: Some("src/lib.rs".into()),
                lang: Some("rs".into()),
                additions: Some(2),
                deletions: Some(1),
                content: indoc! {"
                    @@ -1,1 +1,2 @@
                    -a
                    +b
                    +c"
                }
                .into(),
                truncated: true,
                omitted_lines: Some(12),
            })
            .with_block(DisplayBlock::Markdown {
                title: Some("Notes".into()),
                content: "# Heading".into(),
                truncated: false,
                omitted_lines: None,
            })
            .with_block(DisplayBlock::Fields {
                title: Some("Metadata".into()),
                fields: vec![DisplayField {
                    key: "status".into(),
                    value: "ok".into(),
                }],
            })
            .with_block(DisplayBlock::Text {
                title: Some("stderr".into()),
                content: "warning".into(),
                is_error: true,
                truncated: false,
                omitted_lines: None,
            });

        assert!(!display.is_empty());

        let encoded = serde_json::to_value(&display).expect("serialize display");
        let decoded_local: ToolDisplay =
            serde_json::from_value(encoded.clone()).expect("deserialize local");
        assert_eq!(decoded_local, display);

        let decoded_core: ox_core::plugin::ToolDisplay =
            serde_json::from_value(encoded.clone()).expect("deserialize ox_core::ToolDisplay");
        let re_encoded_core =
            serde_json::to_value(&decoded_core).expect("re-serialize ox_core::ToolDisplay");
        assert_eq!(re_encoded_core, encoded);
    }

    #[test]
    fn sanitize_single_line_collapses_controls_whitespace_and_clamps_unicode() {
        let exact = "a".repeat(MAX_SUMMARY_CHARS);
        let exact_trailing = format!("{exact}   ");
        let multibyte = "🦀".repeat(MAX_SUMMARY_CHARS + 5);
        let expected_clamped = format!("{}...", "🦀".repeat(MAX_SUMMARY_CHARS - 3));

        let cases: &[(&str, &str, Option<&str>)] = &[
            ("empty", "", None),
            ("controls_and_whitespace", "   \t\r\n\x1b\x00  ", None),
            (
                "collapse_mixed",
                "  cargo\ttest\r\n--all\x07\u{009B}targets  ",
                Some("cargo test --all targets"),
            ),
            ("exact_limit", &exact, Some(&exact)),
            ("exact_with_trailing_ws", &exact_trailing, Some(&exact)),
            ("multibyte_clamp", &multibyte, Some(&expected_clamped)),
        ];

        for &(name, input, expected) in cases {
            assert_eq!(
                sanitize_single_line(input).as_deref(),
                expected,
                "case `{name}`"
            );
        }
    }

    #[test]
    fn truncate_display_text_handles_crlf_line_limit_byte_limit_and_utf8_boundaries() {
        let multiline = indoc! {"
            first
            second
            third"
        };
        let cases = [
            ("empty", "", 10, 100, "", false, None),
            (
                "crlf_normalized",
                "a\r\nb\r\n",
                10,
                100,
                "a\nb",
                false,
                None,
            ),
            (
                "line_limit",
                "one\r\ntwo\r\nthree",
                2,
                100,
                "one\ntwo",
                true,
                Some(1),
            ),
            ("byte_limit", multiline, 10, 10, "first", true, Some(2)),
            ("utf8_boundary", "🦀🦀🦀", 10, 10, "🦀🦀", true, None),
        ];

        for (name, input, max_lines, max_bytes, expected, truncated, omitted) in cases {
            assert_eq!(
                truncate_display_text(input, max_lines, max_bytes),
                (expected.to_owned(), truncated, omitted),
                "case `{name}`"
            );
        }
    }

    #[test]
    fn lang_from_path_extracts_lowercase_extension() {
        let cases = [
            ("src/main.rs", Some("rs")),
            ("README.MD", Some("md")),
            ("Makefile", None),
            (".gitignore", None),
        ];

        for (path, expected) in cases {
            assert_eq!(lang_from_path(path).as_deref(), expected, "path `{path}`");
        }
    }

    #[test]
    fn clamped_text_block_omits_line_count_when_stream_was_truncated() {
        let many_lines = (0..MAX_DISPLAY_LINES + 10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(matches!(
            clamped_text_block(Some("stdout".into()), &many_lines, false, true),
            DisplayBlock::Text {
                truncated: true,
                omitted_lines: None,
                ..
            }
        ));
        assert!(matches!(
            clamped_text_block(Some("stdout".into()), &many_lines, false, false),
            DisplayBlock::Text {
                truncated: true,
                omitted_lines: Some(10),
                ..
            }
        ));
    }
}
