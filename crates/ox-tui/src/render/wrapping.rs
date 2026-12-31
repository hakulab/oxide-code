//! Styled Ratatui line wrapping backed by `textwrap`.

use std::borrow::Cow;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use textwrap::wrap_algorithms::Penalties;
use textwrap::{Options, WordSplitter, WrapAlgorithm};
use unicode_width::UnicodeWidthStr as _;

use crate::render::markdown::{
    ASCII_UNORDERED_BULLET, TASK_CHECKED, TASK_UNCHECKED, UNORDERED_BULLET,
};

#[derive(Debug, Clone)]
pub(crate) struct WrapOptions<'a> {
    width: usize,
    initial_indent: Vec<Span<'a>>,
    subsequent_indent: Vec<Span<'a>>,
    hanging_indent: bool,
}

impl<'a> WrapOptions<'a> {
    pub(crate) fn new(width: usize) -> Self {
        Self {
            width,
            initial_indent: Vec::new(),
            subsequent_indent: Vec::new(),
            hanging_indent: false,
        }
    }

    pub(crate) fn initial_indent(mut self, spans: Vec<Span<'a>>) -> Self {
        self.initial_indent = spans;
        self
    }

    pub(crate) fn subsequent_indent(mut self, spans: Vec<Span<'a>>) -> Self {
        self.subsequent_indent = spans;
        self
    }

    pub(crate) fn hanging_indent(mut self, enabled: bool) -> Self {
        self.hanging_indent = enabled;
        self
    }
}

pub(crate) fn truncate_to_width(text: &str, max_width: usize, ascii: bool) -> String {
    let text = crate::sanitize_body_line(text);
    if text.width() <= max_width {
        return text.into_owned();
    }
    if max_width == 0 {
        return String::new();
    }

    let ellipsis = ellipsis_for_width(max_width, ascii);
    let ellipsis_width = ellipsis.width();
    let target = max_width.saturating_sub(ellipsis_width);
    if target == 0 {
        return ellipsis.to_owned();
    }

    let mut out = fit_grapheme_prefix(text.as_ref(), target);
    out.push_str(ellipsis);
    out
}

pub(crate) fn truncate_left_to_width(text: &str, max_width: usize, ascii: bool) -> String {
    let text = crate::sanitize_body_line(text);
    if text.width() <= max_width {
        return text.into_owned();
    }
    if max_width == 0 {
        return String::new();
    }

    let ellipsis = ellipsis_for_width(max_width, ascii);
    let ellipsis_width = ellipsis.width();
    let target = max_width.saturating_sub(ellipsis_width);
    if target == 0 {
        return ellipsis.to_owned();
    }

    let suffix = fit_grapheme_suffix(text.as_ref(), target);
    format!("{ellipsis}{suffix}")
}

pub(crate) fn truncate_spans_to_width(
    spans: Vec<Span<'static>>,
    max_width: usize,
    ascii: bool,
    ellipsis_style: Style,
) -> Vec<Span<'static>> {
    truncate_spans_with_ellipsis(
        spans,
        max_width,
        ellipsis_for_width(max_width, ascii),
        ellipsis_style,
    )
}

pub(crate) fn truncate_spans_with_ellipsis(
    spans: Vec<Span<'static>>,
    max_width: usize,
    ellipsis: &str,
    ellipsis_style: Style,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    if spans_width(&spans) <= max_width {
        return spans;
    }

    let ellipsis = if ellipsis.width() <= max_width {
        Cow::Borrowed(ellipsis)
    } else {
        Cow::Owned(fit_grapheme_prefix(ellipsis, max_width))
    };
    let visible_limit = max_width.saturating_sub(ellipsis.width());
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        if used >= visible_limit {
            break;
        }
        let span_w = span.width();
        if used + span_w <= visible_limit {
            used += span_w;
            out.push(span);
            continue;
        }
        let fitted = fit_grapheme_prefix(&span.content, visible_limit - used);
        if !fitted.is_empty() {
            out.push(Span::styled(fitted, span.style));
        }
        break;
    }
    if !ellipsis.is_empty() {
        out.push(Span::styled(ellipsis.into_owned(), ellipsis_style));
    }
    out
}

fn fit_grapheme_prefix(text: &str, max_width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    let mut ascii_only = true;
    for grapheme in Span::raw(text).styled_graphemes(Style::default()) {
        let sym = grapheme.symbol;
        if ascii_only && sym.is_ascii() {
            let sym_w = sym.len();
            if used + sym_w > max_width {
                break;
            }
            out.push_str(sym);
            used += sym_w;
        } else {
            ascii_only = false;
            let prev_len = out.len();
            out.push_str(sym);
            if out.width() > max_width {
                out.truncate(prev_len);
                break;
            }
        }
    }
    out
}

fn fit_grapheme_suffix(text: &str, max_width: usize) -> String {
    let span = Span::raw(text);
    let graphemes: Vec<&str> = span
        .styled_graphemes(Style::default())
        .map(|g| g.symbol)
        .collect();
    let mut start = graphemes.len();
    let mut used = 0usize;
    let mut ascii_only = true;
    for idx in (0..graphemes.len()).rev() {
        let sym = graphemes[idx];
        if ascii_only && sym.is_ascii() {
            let sym_w = sym.len();
            if used + sym_w > max_width {
                break;
            }
            used += sym_w;
            start = idx;
        } else {
            ascii_only = false;
            if graphemes[idx..].concat().width() > max_width {
                break;
            }
            start = idx;
        }
    }
    graphemes[start..].concat()
}

pub(crate) const fn ellipsis_str(ascii: bool) -> &'static str {
    if ascii { "..." } else { "…" }
}

pub(crate) const fn ellipsis_for_width(max_width: usize, ascii: bool) -> &'static str {
    if max_width == 0 {
        ""
    } else if ascii {
        match max_width {
            1 => ".",
            2 => "..",
            _ => "...",
        }
    } else {
        "…"
    }
}

/// Returns `(start, end)` byte ranges into `raw_line` for each wrapped row.
pub(crate) fn wrap_raw_line_ranges(raw_line: &str, max_width: usize) -> Vec<(usize, usize)> {
    if max_width == 0 || raw_line.is_empty() {
        return vec![(0, raw_line.len())];
    }

    let options = Options::new(max_width)
        .word_splitter(WordSplitter::NoHyphenation)
        .break_words(true)
        .wrap_algorithm(WrapAlgorithm::OptimalFit(wrap_penalties(max_width)));

    let wrapped = textwrap::wrap(raw_line, options);
    recover_ranges(raw_line, &wrapped, "", "")
}

pub(crate) fn wrap_line(line: &Line<'_>, options: &WrapOptions<'_>) -> Vec<Line<'static>> {
    match classify_wrap(line, options) {
        WrapStrategy::EmptyOrZero => {
            let mut row_spans = Vec::with_capacity(options.initial_indent.len() + line.spans.len());
            push_cloned_spans(&options.initial_indent, &mut row_spans);
            push_cloned_spans(&line.spans, &mut row_spans);
            vec![build_line(row_spans, line)]
        }
        WrapStrategy::Fits => {
            let mut row_spans = Vec::with_capacity(options.initial_indent.len() + line.spans.len());
            push_cloned_spans(&options.initial_indent, &mut row_spans);
            for span in &line.spans {
                if !span.content.is_empty() {
                    row_spans.push(Span::styled(span.content.as_ref().to_owned(), span.style));
                }
            }
            vec![build_line(row_spans, line)]
        }
        WrapStrategy::Slow(initial_width) => wrap_line_slow(line, options, initial_width),
    }
}

pub(crate) fn wrap_owned_line(
    mut line: Line<'static>,
    options: &WrapOptions<'_>,
) -> Vec<Line<'static>> {
    match classify_wrap(&line, options) {
        WrapStrategy::EmptyOrZero => {
            if !options.initial_indent.is_empty() {
                let mut row_spans =
                    Vec::with_capacity(options.initial_indent.len() + line.spans.len());
                push_cloned_spans(&options.initial_indent, &mut row_spans);
                row_spans.extend(line.spans);
                line.spans = row_spans;
            }
            vec![line]
        }
        WrapStrategy::Fits => {
            if options.initial_indent.is_empty() {
                line.spans.retain(|span| !span.content.is_empty());
            } else {
                let mut row_spans =
                    Vec::with_capacity(options.initial_indent.len() + line.spans.len());
                push_cloned_spans(&options.initial_indent, &mut row_spans);
                row_spans.extend(
                    line.spans
                        .into_iter()
                        .filter(|span| !span.content.is_empty()),
                );
                line.spans = row_spans;
            }
            vec![line]
        }
        WrapStrategy::Slow(initial_width) => wrap_line_slow(&line, options, initial_width),
    }
}

pub(crate) fn wrap_lines(lines: &[Line<'_>], width: usize) -> Vec<Line<'static>> {
    wrap_lines_with_options(lines, &WrapOptions::new(width))
}

pub(crate) fn wrap_markdown_lines(lines: &[Line<'_>], width: usize) -> Vec<Line<'static>> {
    wrap_lines_with_options(lines, &WrapOptions::new(width).hanging_indent(true))
}

fn wrap_lines_with_options(lines: &[Line<'_>], options: &WrapOptions<'_>) -> Vec<Line<'static>> {
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        out.extend(wrap_line(line, options));
    }
    out
}

/// Collapses rows past `max_rows` onto the last row with an ellipsis.
///
/// Preserves each overflow span's style and applies `ellipsis_style` only to the ellipsis.
pub(crate) fn clamp_wrapped_lines(
    wrapped: &mut Vec<Line<'static>>,
    max_rows: usize,
    width: usize,
    ellipsis_style: Style,
    ascii: bool,
) {
    if max_rows == 0 || wrapped.len() <= max_rows {
        return;
    }
    let mut overflow_spans = Vec::new();
    let mut last_line_style = Style::default();
    let mut last_line_alignment = None;
    for (idx, row) in wrapped.drain(max_rows - 1..).enumerate() {
        if idx == 0 {
            last_line_style = row.style;
            last_line_alignment = row.alignment;
        } else {
            overflow_spans.push(Span::raw(" "));
        }
        overflow_spans.extend(row.spans);
    }
    let mut line = Line::from(truncate_spans_to_width(
        overflow_spans,
        width,
        ascii,
        ellipsis_style,
    ))
    .style(last_line_style);
    if let Some(alignment) = last_line_alignment {
        line = line.alignment(alignment);
    }
    wrapped.push(line);
}

enum WrapStrategy {
    EmptyOrZero,
    Fits,
    Slow(usize),
}

fn classify_wrap(line: &Line<'_>, options: &WrapOptions<'_>) -> WrapStrategy {
    let (is_empty, can_fast_path, line_width, last_char) = inspect_line(line, options.width);
    if options.width == 0 || is_empty {
        return WrapStrategy::EmptyOrZero;
    }

    let initial_width = spans_width(&options.initial_indent);
    // Match `textwrap::wrap` by falling back when trailing whitespace would be trimmed.
    if can_fast_path
        && !last_char.is_some_and(char::is_whitespace)
        && initial_width.saturating_add(line_width) <= options.width
    {
        WrapStrategy::Fits
    } else {
        WrapStrategy::Slow(initial_width)
    }
}

fn inspect_line(line: &Line<'_>, width: usize) -> (bool, bool, usize, Option<char>) {
    let mut is_empty = true;
    let mut can_fast_path = width > 0;
    let mut line_width = 0usize;
    let mut last_char: Option<char> = None;

    for span in &line.spans {
        let text = span.content.as_ref();
        if text.is_empty() {
            continue;
        }
        is_empty = false;
        if can_fast_path {
            if text.bytes().any(|b| b < b' ') {
                can_fast_path = false;
            } else {
                line_width = line_width.saturating_add(text.width());
                last_char = text.chars().next_back();
            }
        }
    }

    (is_empty, can_fast_path, line_width, last_char)
}

fn wrap_line_slow(
    line: &Line<'_>,
    options: &WrapOptions<'_>,
    initial_width: usize,
) -> Vec<Line<'static>> {
    let mut full_text = String::new();
    let mut span_bounds: Vec<(usize, usize, Style)> = Vec::with_capacity(line.spans.len());

    for span in &line.spans {
        let start = full_text.len();
        full_text.push_str(span.content.as_ref());
        let end = full_text.len();
        if start < end {
            span_bounds.push((start, end, span.style));
        }
    }

    let base_subsequent_w = spans_width(&options.subsequent_indent);
    // Require at least 2 remaining columns so 2-column CJK characters are never dropped.
    let extra_hanging_w = if options.hanging_indent {
        let hanging = list_hanging_indent_width(&full_text);
        if base_subsequent_w.saturating_add(hanging).saturating_add(2) <= options.width {
            hanging
        } else {
            0
        }
    } else {
        0
    };
    let initial_pad = " ".repeat(initial_width);
    let subsequent_pad = " ".repeat(base_subsequent_w + extra_hanging_w);
    let tw_options = Options::new(options.width)
        .initial_indent(&initial_pad)
        .subsequent_indent(&subsequent_pad)
        .word_splitter(WordSplitter::NoHyphenation)
        .break_words(true)
        .wrap_algorithm(WrapAlgorithm::OptimalFit(wrap_penalties(options.width)));

    let wrapped = textwrap::wrap(&full_text, tw_options);
    let ranges = recover_ranges(&full_text, &wrapped, &initial_pad, &subsequent_pad);

    ranges
        .into_iter()
        .enumerate()
        .map(|(row_idx, (start, end))| {
            let prefix = if row_idx == 0 {
                &options.initial_indent
            } else {
                &options.subsequent_indent
            };
            let has_hanging = row_idx > 0 && extra_hanging_w > 0;
            let mut row_spans = Vec::with_capacity(prefix.len() + usize::from(has_hanging) + 1);
            push_cloned_spans(prefix, &mut row_spans);
            if has_hanging {
                row_spans.push(Span::raw(" ".repeat(extra_hanging_w)));
            }
            slice_styled_spans(&full_text, &span_bounds, start, end, &mut row_spans);
            build_line(row_spans, line)
        })
        .collect()
}

/// Returns the hanging indent width in display columns for a rendered Markdown list item
/// (`• `, `* `, `<n>. `, optional `[ ] ` / `[x] `) or its indented continuation paragraph,
/// or `0` when the line has no hanging indent.
fn list_hanging_indent_width(text: &str) -> usize {
    let leading_spaces = text.bytes().take_while(|&b| b == b' ').count();
    let after_spaces = &text[leading_spaces..];
    if after_spaces.is_empty() {
        return 0;
    }

    if let Some(after_marker) = strip_list_marker(after_spaces) {
        let after_task = after_marker
            .strip_prefix(TASK_CHECKED)
            .or_else(|| after_marker.strip_prefix(TASK_UNCHECKED))
            .unwrap_or(after_marker);
        if after_task.is_empty() {
            return 0;
        }
        let prefix_len = text.len() - after_task.len();
        return text[..prefix_len].width();
    }

    leading_spaces
}

fn strip_list_marker(text: &str) -> Option<&str> {
    if let Some(rest) = text
        .strip_prefix(UNORDERED_BULLET)
        .or_else(|| text.strip_prefix(ASCII_UNORDERED_BULLET))
    {
        return Some(rest);
    }
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        return text[digits..].strip_prefix(". ");
    }
    None
}

// Keep `overflow_penalty` above the split cost so `OptimalFit` never prefers overflowing a line
// over splitting around an indent or multi-space run.
// cspell:ignore nline
fn wrap_penalties(width: usize) -> Penalties {
    let mut penalties = Penalties::new();
    penalties.overflow_penalty = penalties.overflow_penalty.max(
        width
            .saturating_mul(width)
            .saturating_mul(2)
            .saturating_add(penalties.nline_penalty)
            .saturating_add(penalties.short_last_line_penalty)
            .saturating_add(1),
    );
    penalties
}

fn recover_ranges(
    raw_line: &str,
    wrapped: &[Cow<'_, str>],
    initial_pad: &str,
    subsequent_pad: &str,
) -> Vec<(usize, usize)> {
    let mut ranges = Vec::with_capacity(wrapped.len());
    let mut cursor = 0usize;

    for (idx, fragment) in wrapped.iter().enumerate() {
        let pad = if idx == 0 {
            initial_pad
        } else {
            subsequent_pad
        };
        let content = fragment.strip_prefix(pad).unwrap_or(fragment.as_ref());

        if content.is_empty() {
            ranges.push((cursor, cursor));
            continue;
        }

        if let Some(rel) = raw_line[cursor..].find(content) {
            let start = cursor + rel;
            let end = start + content.len();
            ranges.push((start, end));
            cursor = end;
        } else {
            ranges.push((cursor, cursor));
        }
    }

    if ranges.is_empty() {
        ranges.push((0, 0));
    }

    ranges
}

pub(crate) fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.as_ref().width()).sum()
}

fn push_cloned_spans(spans: &[Span<'_>], out: &mut Vec<Span<'static>>) {
    out.extend(
        spans
            .iter()
            .map(|s| Span::styled(s.content.as_ref().to_owned(), s.style)),
    );
}

fn slice_styled_spans(
    full_text: &str,
    span_bounds: &[(usize, usize, Style)],
    start: usize,
    end: usize,
    out: &mut Vec<Span<'static>>,
) {
    for &(span_start, span_end, style) in span_bounds {
        if span_end <= start {
            continue;
        }
        if span_start >= end {
            break;
        }
        let ov_start = start.max(span_start);
        let ov_end = end.min(span_end);
        if ov_start < ov_end {
            out.push(Span::styled(full_text[ov_start..ov_end].to_owned(), style));
        }
    }
}

fn build_line(spans: Vec<Span<'static>>, template: &Line<'_>) -> Line<'static> {
    let mut line = Line::from(spans).style(template.style);
    if let Some(alignment) = template.alignment {
        line = line.alignment(alignment);
    }
    line
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Alignment;
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};
    use unicode_width::UnicodeWidthStr as _;

    use super::{
        WrapOptions, clamp_wrapped_lines, list_hanging_indent_width, spans_width,
        truncate_left_to_width, truncate_spans_to_width, truncate_spans_with_ellipsis,
        truncate_to_width, wrap_line, wrap_lines, wrap_markdown_lines, wrap_owned_line,
        wrap_raw_line_ranges,
    };
    use crate::test_support::line_text;

    #[test]
    fn truncate_to_width_handles_unicode_ascii_cjk_and_tiny_widths() {
        let cases = [
            ("hello", 10, false, "hello"),
            ("hello", 5, false, "hello"),
            ("hello", 4, false, "hel…"),
            ("hello", 1, false, "…"),
            ("hello", 0, false, ""),
            ("hello world", 8, true, "hello..."),
            ("hello", 3, true, "..."),
            ("hello", 2, true, ".."),
            ("hello", 1, true, "."),
            ("你好世界", 4, false, "你…"),
            ("你好世界", 5, false, "你好…"),
        ];

        for (input, max_width, ascii, expected) in cases {
            let actual = truncate_to_width(input, max_width, ascii);
            assert_eq!(
                actual, expected,
                "input={input:?}, max_width={max_width}, ascii={ascii}"
            );
        }
    }

    #[test]
    fn truncate_to_width_sanitizes_ansi_controls_and_tabs() {
        let cases = [
            (
                "csi",
                concat!("\x1b[31m", "hello\x1b[0m"),
                10,
                false,
                "hello",
            ),
            ("osc", "a\x1b]0;title\x07b", 10, false, "ab"),
            ("dcs", "a\x1bP+q\x1b\\b", 10, false, "ab"),
            ("tab fits", "a\tb", 6, false, "a    b"),
            ("tab truncates", "a\tb", 5, false, "a   …"),
            ("controls", "x\x07\r\ny", 10, false, "xy"),
        ];

        for (label, input, max_width, ascii, expected) in cases {
            let actual = truncate_to_width(input, max_width, ascii);
            assert_eq!(actual, expected, "{label}");
        }
    }

    #[test]
    fn truncate_to_width_handles_vs16_zwj_emoji_and_combining_marks() {
        let inputs = ["⚠️ alert", "a⚠️b", "👨‍👩‍👧‍👦 family", "e\u{0301}clair"];

        for input in inputs {
            let input_w = input.width();
            for ascii in [false, true] {
                for max_width in 0..=12 {
                    let actual = truncate_to_width(input, max_width, ascii);
                    let actual_w = actual.width();
                    assert!(
                        actual_w <= max_width,
                        "width overflow for input={input:?} max_width={max_width} ascii={ascii}: got {actual_w} ({actual:?})"
                    );
                    if input_w <= max_width {
                        assert_eq!(
                            actual, input,
                            "expected full fit for input={input:?} max_width={max_width} ascii={ascii}"
                        );
                    }
                }
            }
        }

        let exact_cases = [
            ("⚠️ alert", 8, false, "⚠️ alert"),
            ("⚠️ alert", 8, true, "⚠️ alert"),
            ("⚠️ alert", 4, false, "⚠️ …"),
            ("⚠️ alert", 3, false, "⚠️…"),
            ("⚠️ alert", 2, false, "…"),
            ("⚠️ alert", 1, false, "…"),
            ("⚠️ alert", 0, false, ""),
            ("⚠️ alert", 6, true, "⚠️ ..."),
            ("⚠️ alert", 5, true, "⚠️..."),
            ("⚠️ alert", 4, true, "..."),
            ("⚠️ alert", 3, true, "..."),
            ("⚠️ alert", 2, true, ".."),
            ("⚠️ alert", 1, true, "."),
            ("a⚠️b", 4, false, "a⚠️b"),
            ("a⚠️b", 3, false, "a…"),
            ("a⚠️b", 2, false, "a…"),
            ("a⚠️b", 1, false, "…"),
            ("a⚠️b", 3, true, "..."),
            ("👨‍👩‍👧‍👦 family", 9, false, "👨‍👩‍👧‍👦 family"),
            ("👨‍👩‍👧‍👦 family", 4, false, "👨‍👩‍👧‍👦 …"),
            ("👨‍👩‍👧‍👦 family", 3, false, "👨‍👩‍👧‍👦…"),
            ("👨‍👩‍👧‍👦 family", 2, false, "…"),
            ("👨‍👩‍👧‍👦 family", 5, true, "👨‍👩‍👧‍👦..."),
            ("👨‍👩‍👧‍👦 family", 4, true, "..."),
            ("e\u{0301}clair", 6, false, "e\u{0301}clair"),
            ("e\u{0301}clair", 3, false, "e\u{0301}c…"),
            ("e\u{0301}clair", 2, false, "e\u{0301}…"),
            ("e\u{0301}clair", 1, false, "…"),
            ("e\u{0301}clair", 5, true, "e\u{0301}c..."),
            ("e\u{0301}clair", 4, true, "e\u{0301}..."),
            ("e\u{0301}clair", 3, true, "..."),
        ];

        for (input, max_width, ascii, expected) in exact_cases {
            let actual = truncate_to_width(input, max_width, ascii);
            assert_eq!(
                actual, expected,
                "input={input:?} max_width={max_width} ascii={ascii}"
            );
        }
    }

    #[test]
    fn truncate_left_to_width_preserves_grapheme_clusters_and_vs16_widths() {
        let nfd = "src/cafe\u{0301}.rs";
        assert_eq!(truncate_left_to_width(nfd, 8, false), "…cafe\u{0301}.rs");
        assert_eq!(truncate_left_to_width(nfd, 5, false), "…e\u{0301}.rs");
        // Width 4 leaves 3 columns after `…`, so `e\u{0301}` must be dropped as a whole grapheme.
        assert_eq!(truncate_left_to_width(nfd, 4, false), "….rs");
        assert!(!truncate_left_to_width(nfd, 4, false).contains('\u{0301}'));

        let emoji = "dir/⚠️a.rs";
        assert_eq!(truncate_left_to_width(emoji, 7, false), "…⚠️a.rs");
        // Width 6 leaves 5 columns after `…`, so 2-column `⚠️` + 4-column `a.rs` cannot fit.
        let clipped_emoji = truncate_left_to_width(emoji, 6, false);
        assert_eq!(clipped_emoji, "…a.rs");
        assert!(clipped_emoji.width() <= 6);

        for width in 0..=12 {
            for ascii in [false, true] {
                assert!(
                    truncate_left_to_width(nfd, width, ascii).width() <= width,
                    "nfd width {width} ascii={ascii}"
                );
                assert!(
                    truncate_left_to_width(emoji, width, ascii).width() <= width,
                    "emoji width {width} ascii={ascii}"
                );
            }
        }
    }

    #[test]
    fn truncate_spans_to_width_preserves_styles_and_handles_ellipsis_and_cjk() {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let accent = Style::default().fg(Color::Cyan);
        let ellipsis_style = Style::default().fg(Color::DarkGray);
        let cases = [
            (
                "exact fit omits ellipsis",
                vec![Span::styled("hi", bold), Span::styled(" ok", accent)],
                5,
                false,
                vec![Span::styled("hi", bold), Span::styled(" ok", accent)],
            ),
            (
                "unicode ellipsis splits styled span",
                vec![Span::styled("hi", bold), Span::styled(" rust", accent)],
                5,
                false,
                vec![
                    Span::styled("hi", bold),
                    Span::styled(" r", accent),
                    Span::styled("…", ellipsis_style),
                ],
            ),
            (
                "ascii ellipsis uses three dots",
                vec![Span::styled("hi", bold), Span::styled(" rust", accent)],
                5,
                true,
                vec![
                    Span::styled("hi", bold),
                    Span::styled("...", ellipsis_style),
                ],
            ),
            (
                "two-column cjk boundary avoids splitting wide char",
                vec![Span::styled("你好世界", bold)],
                4,
                false,
                vec![Span::styled("你", bold), Span::styled("…", ellipsis_style)],
            ),
            (
                "two-column cjk odd boundary fits two chars plus ellipsis",
                vec![Span::styled("你好世界", bold)],
                5,
                false,
                vec![
                    Span::styled("你好", bold),
                    Span::styled("…", ellipsis_style),
                ],
            ),
            (
                "zero max width returns empty",
                vec![Span::styled("hello", bold)],
                0,
                false,
                Vec::new(),
            ),
        ];

        for (label, spans, max_width, ascii, expected) in cases {
            let actual = truncate_spans_to_width(spans, max_width, ascii, ellipsis_style);
            assert_eq!(actual, expected, "{label}");
        }
    }

    #[test]
    fn truncate_spans_to_width_handles_vs16_zwj_emoji_and_combining_marks() {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let accent = Style::default().fg(Color::Cyan);
        let ellipsis_style = Style::default().fg(Color::DarkGray);
        let inputs = [
            vec![Span::styled("⚠️", bold), Span::styled(" alert", accent)],
            vec![Span::styled("a", bold), Span::styled("⚠️b", accent)],
            vec![Span::styled("👨‍👩‍👧‍👦 family", bold)],
            vec![Span::styled("e\u{0301}clair", accent)],
        ];

        for spans in &inputs {
            let full_w = spans_width(spans);
            for ascii in [false, true] {
                for max_width in 0..=12 {
                    let actual =
                        truncate_spans_to_width(spans.clone(), max_width, ascii, ellipsis_style);
                    let actual_w = spans_width(&actual);
                    assert!(
                        actual_w <= max_width,
                        "width overflow for spans={spans:?} max_width={max_width} ascii={ascii}: got {actual_w} ({actual:?})"
                    );
                    if full_w <= max_width {
                        assert_eq!(
                            actual, *spans,
                            "expected full fit for spans={spans:?} max_width={max_width} ascii={ascii}"
                        );
                    }
                }
            }
        }

        let exact_cases = [
            (
                "vs16 emoji stays whole before ellipsis",
                vec![Span::styled("⚠️ alert", bold)],
                3,
                false,
                vec![Span::styled("⚠️", bold), Span::styled("…", ellipsis_style)],
            ),
            (
                "vs16 emoji drops whole rather than splitting codepoints",
                vec![Span::styled("a", bold), Span::styled("⚠️b", accent)],
                3,
                false,
                vec![Span::styled("a", bold), Span::styled("…", ellipsis_style)],
            ),
            (
                "zwj emoji fits whole before ellipsis",
                vec![Span::styled("👨‍👩‍👧‍👦 family", bold)],
                3,
                false,
                vec![Span::styled("👨‍👩‍👧‍👦", bold), Span::styled("…", ellipsis_style)],
            ),
            (
                "zwj emoji drops whole when only one visible column remains",
                vec![Span::styled("👨‍👩‍👧‍👦 family", bold)],
                2,
                false,
                vec![Span::styled("…", ellipsis_style)],
            ),
            (
                "combining mark stays attached to base character",
                vec![Span::styled("e\u{0301}clair", accent)],
                2,
                false,
                vec![
                    Span::styled("e\u{0301}", accent),
                    Span::styled("…", ellipsis_style),
                ],
            ),
        ];

        for (label, spans, max_width, ascii, expected) in exact_cases {
            let actual = truncate_spans_to_width(spans, max_width, ascii, ellipsis_style);
            assert_eq!(actual, expected, "{label}");
        }
    }

    #[test]
    fn truncate_spans_with_ellipsis_clamps_oversized_ellipsis_to_max_width() {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let ellipsis_style = Style::default().fg(Color::DarkGray);
        let cases = [
            (
                "ascii ellipsis clamped to max_width",
                vec![Span::styled("hello", bold)],
                2,
                "...",
                vec![Span::styled("..", ellipsis_style)],
            ),
            (
                "cjk ellipsis drops whole wide glyph when narrower than 2 cols",
                vec![Span::styled("hello", bold)],
                1,
                "你好",
                vec![Span::styled("h", bold)],
            ),
            (
                "cjk ellipsis clamps to fitting prefix and leaves room for content",
                vec![Span::styled("hello", bold)],
                3,
                "你好",
                vec![Span::styled("h", bold), Span::styled("你", ellipsis_style)],
            ),
            (
                "vs16 emoji ellipsis clamps on grapheme boundary",
                vec![Span::styled("hello", bold)],
                3,
                "⚠️...",
                vec![Span::styled("⚠️.", ellipsis_style)],
            ),
            (
                "vs16 emoji ellipsis drops whole emoji at width 1",
                vec![Span::styled("hello", bold)],
                1,
                "⚠️...",
                vec![Span::styled("h", bold)],
            ),
        ];

        for (label, spans, max_width, ellipsis, expected) in cases {
            let actual = truncate_spans_with_ellipsis(spans, max_width, ellipsis, ellipsis_style);
            assert!(
                spans_width(&actual) <= max_width,
                "{label}: width overflow ({actual:?})"
            );
            assert_eq!(actual, expected, "{label}");
        }
    }

    #[test]
    fn wrap_raw_line_ranges_handles_ascii_words_and_mid_word_breaks() {
        let text = "hello world foo";
        let ranges = wrap_raw_line_ranges(text, 10);
        let pieces: Vec<&str> = ranges.iter().map(|&(s, e)| &text[s..e]).collect();
        assert_eq!(pieces, vec!["hello", "world foo"]);

        let long = "0123456789";
        let long_ranges = wrap_raw_line_ranges(long, 4);
        let long_pieces: Vec<&str> = long_ranges.iter().map(|&(s, e)| &long[s..e]).collect();
        assert_eq!(long_pieces, vec!["0123", "4567", "89"]);
    }

    #[test]
    fn wrap_raw_line_ranges_handles_cjk_trailing_spaces_empty_and_zero_width() {
        let cjk = "你好世界";
        let cjk_ranges = wrap_raw_line_ranges(cjk, 4);
        let cjk_pieces: Vec<&str> = cjk_ranges.iter().map(|&(s, e)| &cjk[s..e]).collect();
        assert_eq!(cjk_pieces, vec!["你好", "世界"]);

        let trailing = "hello   ";
        let trailing_ranges = wrap_raw_line_ranges(trailing, 10);
        assert_eq!(trailing_ranges, vec![(0, 5)]);

        assert_eq!(wrap_raw_line_ranges("", 10), vec![(0, 0)]);
        assert_eq!(wrap_raw_line_ranges("hello", 0), vec![(0, 5)]);
    }

    #[test]
    fn optimal_fit_never_overflows_width_on_indented_long_tokens_or_multi_space_runs() {
        let width = 60;
        let long_token = "a".repeat(55);
        let indented_rows = wrap_line(
            &Line::from(long_token.as_str()),
            &WrapOptions::new(width).initial_indent(vec![Span::raw(" ".repeat(8))]),
        );
        let indented_texts: Vec<String> = indented_rows.iter().map(line_text).collect();
        assert_eq!(indented_texts, vec![" ".repeat(8), long_token]);
        for row in &indented_texts {
            assert!(
                row.width() <= width,
                "indented row overflowed {width}: {row:?}"
            );
        }

        let multi_space = format!("a{}{} {}", " ".repeat(11), "b".repeat(49), "c".repeat(60));
        let wrapped_rows = wrap_line(&Line::from(multi_space.as_str()), &WrapOptions::new(width));
        for row in &wrapped_rows {
            let text = line_text(row);
            assert!(
                text.width() <= width,
                "wrap_line multi-space row overflowed {width}: {text:?}"
            );
        }

        let ranges = wrap_raw_line_ranges(&multi_space, width);
        for &(start, end) in &ranges {
            let piece = &multi_space[start..end];
            assert!(
                piece.width() <= width,
                "wrap_raw_line_ranges multi-space row overflowed {width}: {piece:?}"
            );
        }
        assert_eq!(
            ranges
                .iter()
                .map(|&(s, e)| &multi_space[s..e])
                .collect::<Vec<_>>(),
            wrapped_rows.iter().map(line_text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn wrap_line_preserves_span_styles_line_style_and_alignment() {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let accent = Style::default().fg(Color::Cyan);
        let line_style = Style::default().bg(Color::Black);
        let line = Line::from(vec![
            Span::styled("alpha ", bold),
            Span::styled("beta gamma", accent),
        ])
        .style(line_style)
        .alignment(Alignment::Right);

        let wrapped = wrap_line(&line, &WrapOptions::new(10));
        assert_eq!(wrapped.len(), 2);
        assert_eq!(line_text(&wrapped[0]), "alpha beta");
        assert_eq!(line_text(&wrapped[1]), "gamma");
        assert_eq!(wrapped[0].spans[0].style, bold);
        assert_eq!(wrapped[0].spans[1].style, accent);
        assert_eq!(wrapped[1].spans[0].style, accent);
        assert_eq!(wrapped[0].style, line_style);
        assert_eq!(wrapped[1].style, line_style);
        assert_eq!(wrapped[0].alignment, Some(Alignment::Right));
        assert_eq!(wrapped[1].alignment, Some(Alignment::Right));
    }

    #[test]
    fn wrap_line_supports_symmetric_and_asymmetric_indents() {
        let gutter_style = Style::default().fg(Color::Green);
        let body_style = Style::default().fg(Color::White);
        let line = Line::from(Span::styled("one two three four", body_style));

        let symmetric = WrapOptions::new(12)
            .initial_indent(vec![Span::styled("▎ ", gutter_style)])
            .subsequent_indent(vec![Span::styled("▎ ", gutter_style)]);
        let symmetric_rows = wrap_line(&line, &symmetric);
        assert!(symmetric_rows.len() >= 2);
        for row in &symmetric_rows {
            assert_eq!(row.spans[0].content.as_ref(), "▎ ");
            assert_eq!(row.spans[0].style, gutter_style);
        }

        let asymmetric = WrapOptions::new(12)
            .initial_indent(vec![Span::styled("you> ", gutter_style)])
            .subsequent_indent(vec![Span::styled("  ", gutter_style)]);
        let asymmetric_rows = wrap_line(&line, &asymmetric);
        assert!(asymmetric_rows.len() >= 2);
        assert_eq!(asymmetric_rows[0].spans[0].content.as_ref(), "you> ");
        assert_eq!(asymmetric_rows[1].spans[0].content.as_ref(), "  ");
    }

    #[test]
    fn wrap_line_handles_cjk_empty_and_zero_width() {
        let cjk = Line::from("a你b好");
        let cjk_rows = wrap_line(&cjk, &WrapOptions::new(3));
        let texts: Vec<String> = cjk_rows.iter().map(line_text).collect();
        assert_eq!(texts, vec!["a你", "b好"]);

        let empty = Line::from("");
        let empty_rows = wrap_line(
            &empty,
            &WrapOptions::new(10).initial_indent(vec![Span::raw("▎ ")]),
        );
        assert_eq!(empty_rows.len(), 1);
        assert_eq!(line_text(&empty_rows[0]), "▎ ");

        let zero_rows = wrap_line(&Line::from("hello world"), &WrapOptions::new(0));
        assert_eq!(zero_rows.len(), 1);
        assert_eq!(line_text(&zero_rows[0]), "hello world");
    }

    #[test]
    fn wrap_line_fast_path_matches_textwrap_for_fitting_indented_and_trailing_space_lines() {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let accent = Style::default().fg(Color::Cyan);
        let line_style = Style::default().bg(Color::Black);
        let gutter = vec![Span::styled("▎ ", accent)];

        let cases = [
            (
                "short styled line omits empty spans",
                Line::from(vec![
                    Span::styled("alpha", bold),
                    Span::raw(""),
                    Span::styled(" beta", accent),
                ])
                .style(line_style)
                .alignment(Alignment::Center),
                WrapOptions::new(20),
                vec![vec![("alpha", bold), (" beta", accent)]],
            ),
            (
                "exact width with indent",
                Line::from(Span::styled("12345678", bold)),
                WrapOptions::new(10).initial_indent(gutter.clone()),
                vec![vec![("▎ ", accent), ("12345678", bold)]],
            ),
            (
                "exact width cjk with indent",
                Line::from(Span::styled("你好世界", bold)),
                WrapOptions::new(10).initial_indent(gutter.clone()),
                vec![vec![("▎ ", accent), ("你好世界", bold)]],
            ),
            (
                "trailing spaces trimmed like textwrap",
                Line::from(Span::styled("hello   ", bold)),
                WrapOptions::new(20).initial_indent(gutter.clone()),
                vec![vec![("▎ ", accent), ("hello", bold)]],
            ),
            (
                "tab control char falls back to textwrap",
                Line::from(Span::styled("a\tb", bold)),
                WrapOptions::new(20).initial_indent(gutter.clone()),
                vec![vec![("▎ ", accent), ("a\tb", bold)]],
            ),
            (
                "embedded newline splits like textwrap",
                Line::from(Span::styled("one\ntwo", bold)),
                WrapOptions::new(20).initial_indent(gutter),
                vec![vec![("▎ ", accent), ("one", bold)], vec![("two", bold)]],
            ),
        ];

        for (name, line, options, expected_rows) in cases {
            let wrapped = wrap_line(&line, &options);
            let actual_rows: Vec<Vec<(&str, Style)>> = wrapped
                .iter()
                .map(|row| {
                    row.spans
                        .iter()
                        .map(|span| (span.content.as_ref(), span.style))
                        .collect()
                })
                .collect();

            assert_eq!(actual_rows, expected_rows, "{name}");
            for row in &wrapped {
                assert_eq!(row.style, line.style, "{name}: line style");
                assert_eq!(row.alignment, line.alignment, "{name}: alignment");
            }
        }
    }

    #[test]
    fn wrap_owned_line_matches_wrap_line_across_fast_and_slow_paths() {
        let accent = Style::default().fg(Color::Cyan);
        let line_style = Style::default().bg(Color::Black);
        let gutter = vec![Span::styled("▎ ", accent)];
        let cases = [
            (Line::from("fits"), WrapOptions::new(10)),
            (
                Line::from(vec![Span::raw("a"), Span::raw(""), Span::raw("b")])
                    .style(line_style)
                    .alignment(Alignment::Right),
                WrapOptions::new(10).initial_indent(gutter.clone()),
            ),
            (
                Line::from(Span::styled("styled fits", accent))
                    .style(line_style)
                    .alignment(Alignment::Center),
                WrapOptions::new(20),
            ),
            (Line::from("zero width"), WrapOptions::new(0)),
            (
                Line::from("zero width"),
                WrapOptions::new(0).initial_indent(gutter.clone()),
            ),
            (
                Line::from("trailing   "),
                WrapOptions::new(20).initial_indent(gutter.clone()),
            ),
            (Line::default(), WrapOptions::new(10)),
            (
                Line::default(),
                WrapOptions::new(10).initial_indent(gutter.clone()),
            ),
            (Line::from("hello world foo"), WrapOptions::new(8)),
            (
                Line::from("hello world foo"),
                WrapOptions::new(8).initial_indent(gutter),
            ),
        ];

        for (line, options) in cases {
            let expected = wrap_line(&line, &options);
            let actual = wrap_owned_line(line, &options);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn wrap_lines_wraps_multiple_lines_and_preserves_empty_rows() {
        let lines = vec![Line::from("hello world"), Line::default(), Line::from("ok")];
        let wrapped = wrap_lines(&lines, 6);
        let texts: Vec<String> = wrapped.iter().map(line_text).collect();
        assert_eq!(texts, vec!["hello", "world", "", "ok"]);
    }

    #[test]
    fn wrap_markdown_lines_applies_hanging_indent_for_lists_and_continuations() {
        let indent_cases = [
            ("• item", 2),
            ("* item", 2),
            ("1. item", 3),
            ("10. item", 4),
            ("• [ ] task", 6),
            ("• [x] done", 6),
            ("   • nested", 5),
            ("   continuation", 3),
            ("plain text", 0),
            ("• ", 0),
            ("   ", 0),
        ];
        for (input, expected) in indent_cases {
            assert_eq!(
                list_hanging_indent_width(input),
                expected,
                "input={input:?}"
            );
        }

        let wrap_cases = [
            (
                "unordered bullet",
                "• alpha beta gamma",
                12,
                vec!["• alpha beta", "  gamma"],
            ),
            (
                "ascii bullet",
                "* alpha beta gamma",
                12,
                vec!["* alpha beta", "  gamma"],
            ),
            (
                "ordered single digit",
                "1. alpha beta gamma",
                13,
                vec!["1. alpha beta", "   gamma"],
            ),
            (
                "ordered double digit",
                "10. alpha beta gamma",
                14,
                vec!["10. alpha beta", "    gamma"],
            ),
            (
                "unchecked task",
                "• [ ] alpha beta gamma",
                16,
                vec!["• [ ] alpha beta", "      gamma"],
            ),
            (
                "checked task",
                "• [x] alpha beta gamma",
                16,
                vec!["• [x] alpha beta", "      gamma"],
            ),
            (
                "nested under ordered",
                "   • alpha beta gamma",
                15,
                vec!["   • alpha beta", "     gamma"],
            ),
            (
                "continuation paragraph",
                "   alpha beta gamma",
                13,
                vec!["   alpha beta", "   gamma"],
            ),
        ];
        for (label, input, width, expected) in wrap_cases {
            let wrapped = wrap_markdown_lines(&[Line::from(input)], width);
            let actual: Vec<String> = wrapped.iter().map(line_text).collect();
            assert_eq!(actual, expected, "{label}");
        }

        let plain = wrap_lines(&[Line::from("1. alpha beta gamma")], 13);
        let plain_texts: Vec<String> = plain.iter().map(line_text).collect();
        assert_eq!(
            plain_texts,
            vec!["1. alpha beta", "gamma"],
            "plain wrap_lines must not apply markdown hanging indent"
        );

        // When hanging indent would leave only 1 column, skip it so 2-col CJK chars are preserved.
        let narrow_cjk = wrap_markdown_lines(&[Line::from("• 你好世界")], 3);
        let cjk_rows: Vec<String> = narrow_cjk.iter().map(line_text).collect();
        assert_eq!(
            cjk_rows,
            vec!["•", "你", "好", "世", "界"],
            "narrow CJK list item must not drop 2-column characters"
        );
    }

    #[test]
    fn clamp_wrapped_lines_truncates_overflow_onto_last_row() {
        let ellipsis_style = Style::default().fg(Color::Yellow);
        let mut lines = vec![
            Line::from("first"),
            Line::from("second"),
            Line::from("third"),
        ];

        clamp_wrapped_lines(&mut lines, 2, 10, ellipsis_style, false);

        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(texts, vec!["first", "second th…"]);
        assert_eq!(
            lines[1].spans.last(),
            Some(&Span::styled("…", ellipsis_style))
        );

        let mut short = vec![Line::from("only")];

        clamp_wrapped_lines(&mut short, 2, 10, ellipsis_style, true);

        assert_eq!(short.len(), 1);
    }

    #[test]
    fn clamp_wrapped_lines_preserves_multi_span_styles_and_styles_only_ellipsis() {
        let body_style = Style::default().fg(Color::White);
        let sep_style = Style::default().fg(Color::DarkGray);
        let dismiss_style = Style::default().fg(Color::Cyan);
        let ellipsis_style = Style::default().fg(Color::Yellow);
        let mut lines = vec![
            Line::from(Span::styled("first row", body_style)),
            Line::from(vec![
                Span::styled("second", body_style),
                Span::styled(" ·", sep_style),
            ]),
            Line::from(Span::styled("Esc to dismiss", dismiss_style)),
        ];

        clamp_wrapped_lines(&mut lines, 2, 14, ellipsis_style, false);

        assert_eq!(lines.len(), 2);
        assert_eq!(line_text(&lines[1]), "second · Esc …");
        assert_eq!(
            lines[1].spans,
            vec![
                Span::styled("second", body_style),
                Span::styled(" ·", sep_style),
                Span::raw(" "),
                Span::styled("Esc ", dismiss_style),
                Span::styled("…", ellipsis_style),
            ]
        );
    }
}
