//! Styled Ratatui line wrapping backed by `textwrap`.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use textwrap::wrap_algorithms::Penalties;
use textwrap::{Options, WordSplitter, WrapAlgorithm};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

/// Configuration for wrapping a single Ratatui [`Line`].
#[derive(Debug, Clone)]
pub(crate) struct WrapOptions<'a> {
    width: usize,
    initial_indent: Vec<Span<'a>>,
    subsequent_indent: Vec<Span<'a>>,
}

impl<'a> WrapOptions<'a> {
    /// Creates wrapping options for `width` columns with word breaking enabled.
    pub(crate) fn new(width: usize) -> Self {
        Self {
            width,
            initial_indent: Vec::new(),
            subsequent_indent: Vec::new(),
        }
    }

    /// Sets the styled prefix prepended to the first wrapped visual row.
    pub(crate) fn initial_indent(mut self, spans: Vec<Span<'a>>) -> Self {
        self.initial_indent = spans;
        self
    }

    /// Sets the styled prefix prepended to each wrapped visual row after the first.
    pub(crate) fn subsequent_indent(mut self, spans: Vec<Span<'a>>) -> Self {
        self.subsequent_indent = spans;
        self
    }
}

/// Truncates `text` to at most `max_width` display columns, appending an ellipsis (`…` or `...`
/// when `ascii` is true) if truncation occurs.
pub(crate) fn truncate_to_width(text: &str, max_width: usize, ascii: bool) -> String {
    if text.width() <= max_width {
        return text.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }

    let ellipsis = if ascii {
        if max_width < 3 {
            return ".".repeat(max_width);
        }
        "..."
    } else {
        "…"
    };
    let ellipsis_width = ellipsis.width();
    let target = max_width.saturating_sub(ellipsis_width);
    if target == 0 {
        return ellipsis.to_owned();
    }

    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if used + ch_width > target {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push_str(ellipsis);
    out
}

/// Wraps a single raw line and returns `(start, end)` byte ranges into `raw_line`.
pub(crate) fn wrap_raw_line_ranges(raw_line: &str, max_width: usize) -> Vec<(usize, usize)> {
    if max_width == 0 || raw_line.is_empty() {
        return vec![(0, raw_line.len())];
    }

    let options = Options::new(max_width)
        .word_splitter(WordSplitter::NoHyphenation)
        .break_words(true)
        .wrap_algorithm(WrapAlgorithm::OptimalFit(Penalties::new()));

    let wrapped = textwrap::wrap(raw_line, options);
    recover_ranges(raw_line, &wrapped, "", "")
}

/// Wraps a styled Ratatui [`Line`] into owned visual lines according to `options`.
pub(crate) fn wrap_line(line: &Line<'_>, options: &WrapOptions<'_>) -> Vec<Line<'static>> {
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

    if options.width == 0 || full_text.is_empty() {
        let mut row_spans = clone_spans_owned(&options.initial_indent);
        row_spans.extend(clone_spans_owned(&line.spans));
        return vec![build_line(row_spans, line)];
    }

    let initial_pad = " ".repeat(spans_width(&options.initial_indent));
    let subsequent_pad = " ".repeat(spans_width(&options.subsequent_indent));
    let tw_options = Options::new(options.width)
        .initial_indent(&initial_pad)
        .subsequent_indent(&subsequent_pad)
        .word_splitter(WordSplitter::NoHyphenation)
        .break_words(true)
        .wrap_algorithm(WrapAlgorithm::OptimalFit(Penalties::new()));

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
            let mut row_spans = clone_spans_owned(prefix);
            slice_styled_spans(&full_text, &span_bounds, start, end, &mut row_spans);
            build_line(row_spans, line)
        })
        .collect()
}

/// Wraps every line in `lines` to `width` display columns.
pub(crate) fn wrap_lines(lines: &[Line<'_>], width: usize) -> Vec<Line<'static>> {
    let options = WrapOptions::new(width);
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        out.extend(wrap_line(line, &options));
    }
    out
}

fn recover_ranges(
    raw_line: &str,
    wrapped: &[std::borrow::Cow<'_, str>],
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

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.as_ref().width()).sum()
}

fn clone_spans_owned(spans: &[Span<'_>]) -> Vec<Span<'static>> {
    spans
        .iter()
        .map(|s| Span::styled(s.content.as_ref().to_owned(), s.style))
        .collect()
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

    use super::{WrapOptions, truncate_to_width, wrap_line, wrap_lines, wrap_raw_line_ranges};

    fn line_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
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
    fn wrap_lines_wraps_multiple_lines_and_preserves_empty_rows() {
        let lines = vec![Line::from("hello world"), Line::default(), Line::from("ok")];
        let wrapped = wrap_lines(&lines, 6);
        let texts: Vec<String> = wrapped.iter().map(line_text).collect();
        assert_eq!(texts, vec!["hello", "world", "", "ok"]);
    }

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
}
