//! GFM table layout and box-drawing renderer.

use pulldown_cmark::Alignment;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::style::theme::Theme;

pub(super) struct ParsedTable {
    pub(super) alignments: Vec<Alignment>,
    pub(super) header: Vec<Vec<Span<'static>>>,
    pub(super) rows: Vec<Vec<Vec<Span<'static>>>>,
}

pub(super) fn render_table(
    table: &ParsedTable,
    theme: &Theme,
    width: Option<u16>,
    ascii: bool,
) -> Vec<Line<'static>> {
    let widths = compute_column_widths(table, width);
    if widths.is_empty() {
        return Vec::new();
    }

    let (fill, top, mid, bot) = if ascii {
        ('-', ('+', '+', '+'), ('+', '+', '+'), ('+', '+', '+'))
    } else {
        ('─', ('┌', '┬', '┐'), ('├', '┼', '┤'), ('└', '┴', '┘'))
    };

    let mut lines = Vec::with_capacity(table.rows.len() + 4);
    lines.push(build_table_border(
        &widths,
        top.0,
        top.1,
        top.2,
        fill,
        theme.markdown.table_border,
    ));
    lines.push(build_table_row(
        &table.header,
        &widths,
        &table.alignments,
        theme.markdown.table_header,
        theme.markdown.table_border,
        ascii,
    ));
    lines.push(build_table_border(
        &widths,
        mid.0,
        mid.1,
        mid.2,
        fill,
        theme.markdown.table_border,
    ));
    for row in &table.rows {
        lines.push(build_table_row(
            row,
            &widths,
            &table.alignments,
            theme.message.assistant_body,
            theme.markdown.table_border,
            ascii,
        ));
    }
    lines.push(build_table_border(
        &widths,
        bot.0,
        bot.1,
        bot.2,
        fill,
        theme.markdown.table_border,
    ));
    lines
}

fn compute_column_widths(table: &ParsedTable, max_width: Option<u16>) -> Vec<usize> {
    let cols = table
        .alignments
        .len()
        .max(table.header.len())
        .max(table.rows.iter().map(Vec::len).max().unwrap_or(0));
    if cols == 0 {
        return Vec::new();
    }

    let mut widths = vec![1usize; cols];
    for (col, cell) in table.header.iter().enumerate() {
        widths[col] = widths[col].max(spans_display_width(cell));
    }
    for row in &table.rows {
        for (col, cell) in row.iter().enumerate() {
            widths[col] = widths[col].max(spans_display_width(cell));
        }
    }

    if let Some(limit) = max_width {
        let limit = usize::from(limit);
        let overhead = 3 * cols + 1;
        if limit <= overhead {
            widths.fill(1);
        } else {
            let budget = limit - overhead;
            let mut total: usize = widths.iter().sum();
            while total > budget {
                let Some((widest_idx, &widest)) = widths.iter().enumerate().max_by_key(|&(_, w)| w)
                else {
                    break;
                };
                if widest <= 1 {
                    break;
                }
                widths[widest_idx] -= 1;
                total -= 1;
            }
        }
    }

    widths
}

fn build_table_border(
    widths: &[usize],
    left: char,
    mid: char,
    right: char,
    fill: char,
    style: Style,
) -> Line<'static> {
    let mut line = String::new();
    line.push(left);
    for (idx, &w) in widths.iter().enumerate() {
        if idx > 0 {
            line.push(mid);
        }
        for _ in 0..(w + 2) {
            line.push(fill);
        }
    }
    line.push(right);
    Line::from(vec![Span::styled(line, style)])
}

fn build_table_row(
    cells: &[Vec<Span<'static>>],
    widths: &[usize],
    alignments: &[Alignment],
    base: Style,
    border_style: Style,
    ascii: bool,
) -> Line<'static> {
    let sep = if ascii { "|" } else { "│" };
    let mut spans = Vec::new();
    spans.push(Span::styled(sep, border_style));
    for (col, &w) in widths.iter().enumerate() {
        let cell = cells.get(col).map_or(&[][..], Vec::as_slice);
        let align = alignments.get(col).copied().unwrap_or(Alignment::None);
        spans.push(Span::styled(" ", base));
        spans.extend(format_table_cell(cell, w, align, base, ascii));
        spans.push(Span::styled(" ", base));
        spans.push(Span::styled(sep, border_style));
    }
    Line::from(spans)
}

fn format_table_cell(
    cell: &[Span<'static>],
    target_width: usize,
    alignment: Alignment,
    base: Style,
    ascii: bool,
) -> Vec<Span<'static>> {
    let raw_width = spans_display_width(cell);
    let (fitted, fitted_width) = if raw_width > target_width {
        let truncated = truncate_spans(cell, target_width, base, ascii);
        let width = spans_display_width(&truncated);
        (truncated, width)
    } else {
        (cell.to_vec(), raw_width)
    };
    let pad = target_width.saturating_sub(fitted_width);
    let (left_pad, right_pad) = match alignment {
        Alignment::None | Alignment::Left => (0, pad),
        Alignment::Right => (pad, 0),
        Alignment::Center => (pad / 2, pad - pad / 2),
    };

    let mut out = Vec::with_capacity(fitted.len() + 2);
    if left_pad > 0 {
        out.push(Span::styled(" ".repeat(left_pad), base));
    }
    out.extend(fitted);
    if right_pad > 0 {
        out.push(Span::styled(" ".repeat(right_pad), base));
    }
    out
}

fn truncate_spans(
    spans: &[Span<'static>],
    max_width: usize,
    base: Style,
    ascii: bool,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let ellipsis = if ascii { "." } else { "…" };
    let content_limit = max_width.saturating_sub(1);
    let mut out = Vec::new();
    let mut used = 0usize;

    for span in spans {
        let mut buf = String::new();
        for ch in span.content.chars() {
            let ch_w = ch.width().unwrap_or(0);
            if used + ch_w > content_limit {
                if !buf.is_empty() {
                    out.push(Span::styled(buf, span.style));
                }
                out.push(Span::styled(ellipsis, base));
                return out;
            }
            buf.push(ch);
            used += ch_w;
        }
        if !buf.is_empty() {
            out.push(Span::styled(buf, span.style));
        }
    }

    out.push(Span::styled(ellipsis, base));
    out
}

fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| span.content.as_ref().width()).sum()
}
