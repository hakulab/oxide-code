//! Tool-specific presentation builders backed by [`ox_protocol::display`].

use similar::{ChangeTag, DiffTag, TextDiff};

pub(crate) use ox_protocol::display::{
    DisplayBlock, DisplayField, MAX_DIFF_TEXT_BYTES, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES,
    ToolDisplay, lang_from_path, sanitize_single_line, truncate_display_text,
};

const DIFF_CONTEXT_LINES: usize = 3;

/// Builds a [`DisplayBlock::Diff`] with structured `old_text` / `new_text`, 1-indexed `start_line`,
/// line counts, and clamped unified diff text.
///
/// Omits both `old_text` and `new_text` when their combined byte length exceeds
/// [`MAX_DIFF_TEXT_BYTES`], preserving the lossless contract without truncating file snapshots.
pub(crate) fn build_diff_block(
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

fn normalize_for_diff(text: &str) -> std::borrow::Cow<'_, str> {
    let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if stripped.contains("\r\n") {
        std::borrow::Cow::Owned(stripped.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(stripped)
    }
}

/// Builds a [`ToolDisplay`] for a file diff with structured text, counts, and clamped unified diff.
pub(crate) fn build_diff_display(
    path: &str,
    old_text: Option<&str>,
    new_text: &str,
) -> ToolDisplay {
    let (block, additions, deletions) = build_diff_block(path, old_text, new_text);
    ToolDisplay::default()
        .with_summary(path.to_owned())
        .with_preview(format!("+{additions} -{deletions}"))
        .with_block(block)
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
    fn build_diff_block_populates_structured_fields_for_edit_create_and_delete() {
        let (edit_block, add, del) = build_diff_block(
            "src/lib.rs",
            Some("line1\nold\nline3\n"),
            "line1\nnew\nline3\n",
        );
        assert_eq!((add, del), (1, 1));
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

        let (create_block, add, del) = build_diff_block("new.txt", None, "alpha\nbeta\n");
        assert_eq!((add, del), (2, 0));
        assert!(matches!(
            create_block,
            DisplayBlock::Diff {
                start_line: Some(1),
                old_text: None,
                new_text: Some(ref new),
                ..
            } if new == "alpha\nbeta\n"
        ));

        let (delete_block, add, del) = build_diff_block("gone.txt", Some("a\nb\n"), "");
        assert_eq!((add, del), (0, 2));
        assert!(matches!(
            delete_block,
            DisplayBlock::Diff {
                start_line: Some(1),
                old_text: Some(ref old),
                new_text: Some(ref new),
                ..
            } if old == "a\nb\n" && new.is_empty()
        ));

        let (trailing_delete, add, del) = build_diff_block("trim.txt", Some("a\nb\nc\n"), "a\nb\n");
        assert_eq!((add, del), (0, 1));
        assert!(matches!(
            trailing_delete,
            DisplayBlock::Diff {
                start_line: Some(2),
                ..
            }
        ));

        let huge = "x".repeat(MAX_DIFF_TEXT_BYTES + 1);
        let (capped_block, _, _) = build_diff_block("huge.txt", None, &huge);
        assert!(matches!(
            capped_block,
            DisplayBlock::Diff {
                start_line: Some(1),
                old_text: None,
                new_text: None,
                ..
            }
        ));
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
