//! Tool-specific presentation builders backed by [`ox_protocol::display`].

pub(crate) use ox_protocol::display::{
    DisplayBlock, DisplayField, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay,
    build_diff_block, build_diff_display, lang_from_path, sanitize_single_line,
    truncate_display_text,
};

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
