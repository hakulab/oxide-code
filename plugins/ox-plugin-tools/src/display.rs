//! Tool-specific presentation builders backed by [`ox_protocol::display`].

pub use ox_protocol::display::{
    DisplayBlock, DisplayField, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, MAX_SUMMARY_CHARS,
    ToolDisplay, lang_from_path, sanitize_single_line, truncate_display_text,
};

/// Builds a clamped [`DisplayBlock::Code`] for `path` starting at `start_line`.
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
    use super::*;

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
