//! Lightweight Markdown renderer with incremental block caching for assistant transcripts.

use pulldown_cmark::{Alignment, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::render::highlight::{HighlightState, highlight_code_line};
use crate::style::theme::Theme;

/// Horizontal rule glyph repeated for Markdown thematic breaks.
const THEMATIC_BREAK_RULE: &str = "────────────────────";
/// ASCII fallback for Markdown thematic breaks.
const ASCII_THEMATIC_BREAK_RULE: &str = "--------------------";

/// A parsed hyperlink extracted from Markdown text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hyperlink {
    /// Visible label shown to the reader.
    pub label: String,
    /// Target URL or reference destination.
    pub url: String,
}

/// Wraps `label` in an OSC 8 terminal hyperlink escape sequence pointing to `url`.
///
/// Intended for non-Ratatui stdout renderers. Do not pass the returned string into Ratatui
/// [`Span`] buffers, which measure raw escape bytes as visible columns.
pub fn format_osc8(url: &str, label: &str) -> String {
    format!("\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\")
}

/// Extracts Markdown links, bare URLs, and GitHub-style `owner/repo#123` references from `text`.
///
/// Skips fenced code blocks and inline code spans.
pub fn extract_links(text: &str) -> Vec<Hyperlink> {
    let mut links = Vec::new();
    let mut in_code_block = false;

    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") {
            in_code_block = !in_code_block;
            continue;
        }
        if in_code_block {
            continue;
        }
        extract_inline_links(raw_line, &mut links);
    }

    links
}

/// Incremental Markdown block cache for streaming assistant responses.
///
/// Caches rendered lines for closed top-level blocks (complete lines outside open fenced code
/// blocks) so each streaming update only re-parses the trailing unclosed block.
#[derive(Debug, Clone, Default)]
pub struct MarkdownCache {
    cached_prefix: String,
    cached_lines: Vec<Line<'static>>,
    theme: Option<Theme>,
    first_prefix: Option<(String, Style)>,
    width: Option<u16>,
    ascii: bool,
}

impl MarkdownCache {
    /// Creates an empty incremental Markdown cache.
    pub const fn new() -> Self {
        Self {
            cached_prefix: String::new(),
            cached_lines: Vec::new(),
            theme: None,
            first_prefix: None,
            width: None,
            ascii: false,
        }
    }

    /// Clears all cached blocks.
    pub fn clear(&mut self) {
        self.cached_prefix.clear();
        self.cached_lines.clear();
        self.theme = None;
        self.first_prefix = None;
        self.width = None;
        self.ascii = false;
    }

    /// Returns the byte length of the cached closed-block prefix.
    pub const fn cached_len(&self) -> usize {
        self.cached_prefix.len()
    }
}

/// Renders a Markdown string into styled Ratatui lines.
///
/// Supports headings, bullet lists, blockquotes, thematic breaks, GFM tables, inline code, bold
/// text, and syntax-highlighted fenced code blocks.
pub fn render_markdown(
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
) -> Vec<Line<'static>> {
    render_markdown_with_width(text, first_prefix, theme, None)
}

/// Renders a Markdown string into styled Ratatui lines using an optional viewport `width` for
/// horizontal rules, tables, and code fence headers.
pub fn render_markdown_with_width(
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
    width: Option<u16>,
) -> Vec<Line<'static>> {
    render_markdown_with_options(text, first_prefix, theme, width, false)
}

/// Renders a Markdown string into styled Ratatui lines using an optional viewport `width` and
/// optional 7-bit ASCII chrome fallback.
pub fn render_markdown_with_options(
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
    width: Option<u16>,
    ascii: bool,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut in_code_block = false;
    let mut code_lang = String::new();
    let mut highlight_state = HighlightState::default();
    let mut is_first = true;
    let rule_width = width.map(|w| usize::from(w).clamp(12, 60));

    let lines: Vec<&str> = text.split('\n').collect();
    let mut idx = 0;

    while idx < lines.len() {
        let raw_line = lines[idx];
        let trimmed = raw_line.trim_start();
        if let Some(lang) = trimmed.strip_prefix("```") {
            in_code_block = !in_code_block;
            if in_code_block {
                lang.trim().clone_into(&mut code_lang);
            } else {
                code_lang.clear();
            }
            highlight_state = HighlightState::default();
            let fence_label = format_code_fence(in_code_block, lang.trim(), rule_width, ascii);
            push_with_prefix(
                &mut out,
                &mut is_first,
                first_prefix,
                vec![Span::styled(fence_label, theme.markdown.code_fence)],
            );
            idx += 1;
            continue;
        }

        if in_code_block {
            let gutter = if ascii { "| " } else { "│ " };
            let mut spans = vec![Span::styled(gutter, theme.markdown.code_fence)];
            spans.extend(highlight_code_line(
                raw_line,
                &code_lang,
                &mut highlight_state,
                theme,
            ));
            push_with_prefix(&mut out, &mut is_first, first_prefix, spans);
            idx += 1;
            continue;
        }

        if let Some((table, next_idx)) = try_parse_table_at(&lines, idx, theme) {
            for table_line in render_table(&table, theme, width, ascii) {
                push_with_prefix(&mut out, &mut is_first, first_prefix, table_line.spans);
            }
            idx = next_idx;
            continue;
        }

        if is_thematic_break(trimmed) {
            let rule = format_thematic_break(rule_width, ascii);
            push_with_prefix(
                &mut out,
                &mut is_first,
                first_prefix,
                vec![Span::styled(rule, theme.markdown.rule)],
            );
            idx += 1;
            continue;
        }

        if let Some(heading) = strip_heading(trimmed) {
            push_with_prefix(
                &mut out,
                &mut is_first,
                first_prefix,
                vec![Span::styled(heading.to_owned(), theme.markdown.heading)],
            );
            idx += 1;
            continue;
        }

        if let Some(quote) = strip_blockquote(trimmed) {
            let gutter = if ascii { "| " } else { "│ " };
            let mut spans = vec![Span::styled(gutter, theme.markdown.blockquote)];
            spans.extend(parse_inline(quote, theme.markdown.blockquote, theme));
            push_with_prefix(&mut out, &mut is_first, first_prefix, spans);
            idx += 1;
            continue;
        }

        if let Some((indent, item)) = strip_bullet(raw_line) {
            let bullet = if ascii { "* " } else { "• " };
            let mut spans = vec![Span::styled(
                format!("{indent}{bullet}"),
                theme.markdown.bullet,
            )];
            spans.extend(parse_inline(item, theme.message.assistant_body, theme));
            push_with_prefix(&mut out, &mut is_first, first_prefix, spans);
            idx += 1;
            continue;
        }

        let spans = parse_inline(raw_line, theme.message.assistant_body, theme);
        push_with_prefix(&mut out, &mut is_first, first_prefix, spans);
        idx += 1;
    }

    out
}

fn format_thematic_break(rule_width: Option<usize>, ascii: bool) -> String {
    rule_width.map_or_else(
        || {
            if ascii {
                ASCII_THEMATIC_BREAK_RULE.to_owned()
            } else {
                THEMATIC_BREAK_RULE.to_owned()
            }
        },
        |w| if ascii { "-" } else { "─" }.repeat(w),
    )
}

/// Incrementally renders a Markdown string using `cache`, reusing closed top-level blocks.
///
/// Produces output identical to [`render_markdown`] while avoiding re-parsing closed blocks during
/// streaming updates.
pub fn render_markdown_incremental(
    cache: &mut MarkdownCache,
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
) -> Vec<Line<'static>> {
    render_markdown_incremental_with_width(cache, text, first_prefix, theme, None)
}

/// Incrementally renders a Markdown string using `cache` and an optional viewport `width`.
pub fn render_markdown_incremental_with_width(
    cache: &mut MarkdownCache,
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
    width: Option<u16>,
) -> Vec<Line<'static>> {
    render_markdown_incremental_with_options(cache, text, first_prefix, theme, width, false)
}

/// Incrementally renders a Markdown string using `cache`, an optional viewport `width`, and
/// optional 7-bit ASCII chrome fallback.
pub fn render_markdown_incremental_with_options(
    cache: &mut MarkdownCache,
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
    width: Option<u16>,
    ascii: bool,
) -> Vec<Line<'static>> {
    let prefix_changed = match (&cache.first_prefix, first_prefix) {
        (Some((cached_text, cached_style)), Some((prefix, style))) => {
            cached_text != prefix || *cached_style != style
        }

        (None, None) => false,

        _ => true,
    };

    if cache.theme.as_ref() != Some(theme)
        || cache.width != width
        || cache.ascii != ascii
        || prefix_changed
        || !text.starts_with(&cache.cached_prefix)
    {
        cache.clear();
        cache.theme = Some(theme.clone());
        cache.first_prefix = first_prefix.map(|(prefix, style)| (prefix.to_owned(), style));
        cache.width = width;
        cache.ascii = ascii;
    }

    let remaining = &text[cache.cached_prefix.len()..];
    let newly_closed = complete_blocks_len(remaining);
    if newly_closed > 0 {
        let block_prefix = if cache.cached_prefix.is_empty() {
            first_prefix
        } else {
            None
        };
        let closed_lines = render_markdown_with_options(
            &remaining[..newly_closed - 1],
            block_prefix,
            theme,
            width,
            ascii,
        );
        cache.cached_lines.extend(closed_lines);
        cache.cached_prefix.push_str(&remaining[..newly_closed]);
    }

    let tail = &text[cache.cached_prefix.len()..];
    let tail_prefix = if cache.cached_prefix.is_empty() {
        first_prefix
    } else {
        None
    };
    let tail_lines = render_markdown_with_options(tail, tail_prefix, theme, width, ascii);

    let mut out = Vec::with_capacity(cache.cached_lines.len() + tail_lines.len());
    out.extend(cache.cached_lines.iter().cloned());
    out.extend(tail_lines);
    out
}

fn format_code_fence(opening: bool, lang: &str, rule_width: Option<usize>, ascii: bool) -> String {
    let (open_wide, close_wide, open_narrow, close_narrow, dash) = if ascii {
        ('+', '+', '+', '+', "-")
    } else {
        ('╭', '╰', '┌', '└', "─")
    };

    match (opening, rule_width) {
        (true, Some(w)) if !lang.is_empty() => {
            let header = format!("{open_wide}{dash} {lang} ");
            let pad = w.saturating_sub(header.width());
            format!("{header}{}", dash.repeat(pad))
        }

        (true, Some(w)) => format!("{open_wide}{}", dash.repeat(w.saturating_sub(1))),

        (false, Some(w)) => format!("{close_wide}{}", dash.repeat(w.saturating_sub(1))),

        (true, None) if !lang.is_empty() => format!("{open_narrow}{dash} {lang} "),

        (true, None) => format!("{open_narrow}{}", dash.repeat(3)),

        (false, None) => format!("{close_narrow}{}", dash.repeat(3)),
    }
}

/// Returns the byte length of the longest prefix of `text` ending with `'\n'` whose top-level
/// blocks are all closed (not inside an unclosed fenced code block or table).
fn complete_blocks_len(text: &str) -> usize {
    let mut in_code_block = false;
    let mut in_table = false;
    let mut last_closed = 0;
    let mut offset = 0;

    for segment in text.split_inclusive('\n') {
        let prev_offset = offset;
        offset += segment.len();
        let has_newline = segment.ends_with('\n');
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        if line.trim_start().starts_with("```") {
            if !in_code_block && in_table {
                in_table = false;
                last_closed = prev_offset;
            }
            in_code_block = !in_code_block;
        } else if !in_code_block {
            if !line.trim().is_empty() && line.contains('|') {
                in_table = true;
            } else if in_table && has_newline {
                in_table = false;
                last_closed = prev_offset;
            }
        }
        if has_newline && !in_code_block && !in_table {
            last_closed = offset;
        }
    }

    last_closed
}

struct ParsedTable {
    alignments: Vec<Alignment>,
    header: Vec<Vec<Span<'static>>>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
}

fn try_parse_table_at(lines: &[&str], idx: usize, theme: &Theme) -> Option<(ParsedTable, usize)> {
    if idx + 1 >= lines.len()
        || !lines[idx].contains('|')
        || !is_gfm_table_delimiter(lines[idx + 1])
    {
        return None;
    }

    let mut end = idx + 2;
    while end < lines.len()
        && !lines[end].trim().is_empty()
        && lines[end].contains('|')
        && !lines[end].trim_start().starts_with("```")
    {
        end += 1;
    }
    let table_block = lines[idx..end].join("\n");
    parse_gfm_table(&table_block, theme).map(|table| (table, end))
}

fn is_gfm_table_delimiter(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('-') || !trimmed.contains('|') {
        return false;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut has_cell = false;
    for cell in inner.split('|') {
        let cell = cell.trim();
        if cell.is_empty() {
            return false;
        }
        let core = cell.strip_prefix(':').unwrap_or(cell);
        let core = core.strip_suffix(':').unwrap_or(core);
        if core.is_empty() || !core.bytes().all(|b| b == b'-') {
            return false;
        }
        has_cell = true;
    }
    has_cell
}

fn parse_gfm_table(block: &str, theme: &Theme) -> Option<ParsedTable> {
    let parser = Parser::new_ext(block, Options::ENABLE_TABLES);
    let mut alignments = Vec::new();
    let mut header = Vec::new();
    let mut rows = Vec::new();

    let mut in_table = false;
    let mut in_head = false;
    let mut current_row: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current_cell: Vec<Span<'static>> = Vec::new();
    let mut bold = false;
    let mut italic = false;
    let mut in_link = false;

    for event in parser {
        match event {
            Event::Start(Tag::Table(aligns)) => {
                in_table = true;
                alignments = aligns;
            }
            Event::End(TagEnd::Table) => {
                break;
            }
            Event::Start(Tag::TableHead) if in_table => {
                in_head = true;
                current_row.clear();
            }
            Event::End(TagEnd::TableHead) if in_table => {
                header = std::mem::take(&mut current_row);
                in_head = false;
            }
            Event::Start(Tag::TableRow) if in_table => {
                current_row.clear();
            }
            Event::End(TagEnd::TableRow) if in_table => {
                rows.push(std::mem::take(&mut current_row));
            }
            Event::Start(Tag::TableCell) if in_table => {
                current_cell.clear();
                bold = false;
                italic = false;
                in_link = false;
            }
            Event::End(TagEnd::TableCell) if in_table => {
                current_row.push(std::mem::take(&mut current_cell));
            }
            Event::Start(Tag::Strong) if in_table => bold = true,
            Event::End(TagEnd::Strong) if in_table => bold = false,
            Event::Start(Tag::Emphasis) if in_table => italic = true,
            Event::End(TagEnd::Emphasis) if in_table => italic = false,
            Event::Start(Tag::Link { .. }) if in_table => in_link = true,
            Event::End(TagEnd::Link) if in_table => in_link = false,
            Event::Code(code) if in_table => {
                current_cell.push(Span::styled(code.into_string(), theme.markdown.inline_code));
            }
            Event::Text(text) if in_table => {
                let mut style = if in_head {
                    theme.markdown.table_header
                } else {
                    theme.message.assistant_body
                };
                if bold {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if italic {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                if in_link {
                    style = style.patch(theme.markdown.link);
                }
                current_cell.push(Span::styled(text.into_string(), style));
            }
            Event::SoftBreak | Event::HardBreak if in_table => {
                let style = if in_head {
                    theme.markdown.table_header
                } else {
                    theme.message.assistant_body
                };
                current_cell.push(Span::styled(" ".to_owned(), style));
            }
            _ => {}
        }
    }

    if !in_table || (header.is_empty() && rows.is_empty()) {
        return None;
    }

    Some(ParsedTable {
        alignments,
        header,
        rows,
    })
}

fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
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
            while widths.iter().sum::<usize>() > budget {
                let Some((widest_idx, &widest)) = widths.iter().enumerate().max_by_key(|&(_, w)| w)
                else {
                    break;
                };
                if widest <= 1 {
                    break;
                }
                widths[widest_idx] -= 1;
            }
        }
    }

    widths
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
            let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + ch_w > content_limit {
                if !buf.is_empty() {
                    out.push(Span::styled(buf, span.style));
                }
                out.push(Span::styled(ellipsis.to_owned(), base));
                return out;
            }
            buf.push(ch);
            used += ch_w;
        }
        if !buf.is_empty() {
            out.push(Span::styled(buf, span.style));
        }
    }

    out.push(Span::styled(ellipsis.to_owned(), base));
    out
}

fn format_table_cell(
    cell: &[Span<'static>],
    target_width: usize,
    alignment: Alignment,
    base: Style,
    ascii: bool,
) -> Vec<Span<'static>> {
    let raw_width = spans_display_width(cell);
    let fitted = if raw_width > target_width {
        truncate_spans(cell, target_width, base, ascii)
    } else {
        cell.to_vec()
    };
    let fitted_width = spans_display_width(&fitted);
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

fn render_table(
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

fn push_with_prefix(
    out: &mut Vec<Line<'static>>,
    is_first: &mut bool,
    first_prefix: Option<(&str, Style)>,
    mut spans: Vec<Span<'static>>,
) {
    if *is_first {
        *is_first = false;
        if let Some((prefix, style)) = first_prefix {
            spans.insert(0, Span::styled(prefix.to_owned(), style));
        }
    }
    out.push(Line::from(spans));
}

fn is_thematic_break(trimmed: &str) -> bool {
    let mut marker = None;
    let mut count = 0usize;

    for ch in trimmed.chars() {
        match ch {
            ' ' | '\t' => {}

            '-' | '*' | '_' => {
                if let Some(prev) = marker {
                    if prev != ch {
                        return false;
                    }
                } else {
                    marker = Some(ch);
                }
                count += 1;
            }

            _ => return false,
        }
    }

    count >= 3
}

fn strip_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        trimmed[hashes..].strip_prefix(' ')
    } else {
        None
    }
}

fn strip_blockquote(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("> ")
        .or_else(|| trimmed.strip_prefix('>').filter(|rest| rest.is_empty()))
}

fn strip_bullet(line: &str) -> Option<(&str, &str)> {
    let indent_len = line.bytes().take_while(|&b| b == b' ').count();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];
    rest.strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .map(|item| (indent, item))
}

enum InlineToken<'a> {
    Code {
        start: usize,
        end: usize,
        text: &'a str,
    },
    Bold {
        start: usize,
        end: usize,
        text: &'a str,
    },
    Link {
        start: usize,
        end: usize,
        label: &'a str,
        url: String,
    },
}

impl InlineToken<'_> {
    const fn start(&self) -> usize {
        match self {
            Self::Code { start, .. } | Self::Bold { start, .. } | Self::Link { start, .. } => {
                *start
            }
        }
    }
}

fn find_next_code(s: &str) -> Option<InlineToken<'_>> {
    let start = s.find('`')?;
    let after = &s[start + 1..];
    let rel_end = after.find('`')?;
    Some(InlineToken::Code {
        start,
        end: start + 1 + rel_end + 1,
        text: &after[..rel_end],
    })
}

fn find_next_bold(s: &str) -> Option<InlineToken<'_>> {
    let start = s.find("**")?;
    let after = &s[start + 2..];
    let rel_end = after.find("**")?;
    Some(InlineToken::Bold {
        start,
        end: start + 2 + rel_end + 2,
        text: &after[..rel_end],
    })
}

fn find_next_markdown_link(s: &str) -> Option<InlineToken<'_>> {
    let mut offset = 0;
    while let Some(rel_open) = s[offset..].find('[') {
        let start = offset + rel_open;
        let after_open = &s[start + 1..];
        if let Some(rel_close) = after_open.find("](") {
            let label = &after_open[..rel_close];
            let url_start = start + 1 + rel_close + 2;
            let after_url_open = &s[url_start..];
            if let Some(rel_url_end) = after_url_open.find(')') {
                let url = &after_url_open[..rel_url_end];
                let valid_label = !label.is_empty() && !label.contains(['[', ']']);
                let valid_url = !url.is_empty() && !url.chars().any(char::is_whitespace);
                if valid_label && valid_url {
                    return Some(InlineToken::Link {
                        start,
                        end: url_start + rel_url_end + 1,
                        label,
                        url: url.to_owned(),
                    });
                }
            }
        }
        offset = start + 1;
    }
    None
}

fn find_next_bare_url(s: &str) -> Option<InlineToken<'_>> {
    const SCHEMES: [&str; 3] = ["https://", "http://", "file://"];
    let mut offset = 0;
    while offset < s.len() {
        let mut best: Option<(usize, usize)> = None;
        for scheme in SCHEMES {
            if let Some(rel_pos) = s[offset..].find(scheme) {
                let pos = offset + rel_pos;
                if best.is_none_or(|(best_pos, _)| pos < best_pos) {
                    best = Some((pos, scheme.len()));
                }
            }
        }
        let (start, scheme_len) = best?;
        let tail = &s[start..];
        let raw_end = tail
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>'))
            .unwrap_or(tail.len());
        let raw = &tail[..raw_end];
        let trimmed = raw.trim_end_matches(|ch: char| {
            matches!(
                ch,
                '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '\'' | '"'
            )
        });
        if trimmed.len() <= scheme_len {
            offset = start + raw_end;
            continue;
        }
        return Some(InlineToken::Link {
            start,
            end: start + trimmed.len(),
            label: trimmed,
            url: trimmed.to_owned(),
        });
    }
    None
}

fn is_repo_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
}

fn find_next_issue_ref(s: &str) -> Option<InlineToken<'_>> {
    let bytes = s.as_bytes();
    let mut offset = 0;
    while let Some(rel_hash) = s[offset..].find('#') {
        let hash = offset + rel_hash;
        offset = hash + 1;

        let digits_end = bytes[hash + 1..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits_end == 0 {
            continue;
        }
        let end = hash + 1 + digits_end;
        if end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            continue;
        }

        let mut repo_start = hash;
        while repo_start > 0 && is_repo_ident_byte(bytes[repo_start - 1]) {
            repo_start -= 1;
        }
        if repo_start == hash || repo_start == 0 || bytes[repo_start - 1] != b'/' {
            continue;
        }
        let slash = repo_start - 1;

        let mut owner_start = slash;
        while owner_start > 0 && is_repo_ident_byte(bytes[owner_start - 1]) {
            owner_start -= 1;
        }
        if owner_start == slash {
            continue;
        }
        if owner_start > 0 {
            let prev = bytes[owner_start - 1];
            if !prev.is_ascii_whitespace()
                && !matches!(prev, b'(' | b'[' | b'{' | b',' | b':' | b'\'' | b'"')
            {
                continue;
            }
        }

        let owner = &s[owner_start..slash];
        let repo = &s[repo_start..hash];
        let number = &s[hash + 1..end];
        if owner.starts_with('.') || owner.ends_with('.') || repo.starts_with('.') {
            continue;
        }

        return Some(InlineToken::Link {
            start: owner_start,
            end,
            label: &s[owner_start..end],
            url: format!("https://github.com/{owner}/{repo}/issues/{number}"),
        });
    }
    None
}

fn next_inline_token(s: &str) -> Option<InlineToken<'_>> {
    let candidates = [
        find_next_code(s),
        find_next_bold(s),
        find_next_markdown_link(s),
        find_next_bare_url(s),
        find_next_issue_ref(s),
    ];
    candidates
        .into_iter()
        .flatten()
        .min_by_key(InlineToken::start)
}

fn extract_inline_links(text: &str, out: &mut Vec<Hyperlink>) {
    let mut rest = text;
    while !rest.is_empty() {
        match next_inline_token(rest) {
            Some(InlineToken::Code { end, .. }) => {
                rest = &rest[end..];
            }

            Some(InlineToken::Bold { text, end, .. }) => {
                extract_inline_links(text, out);
                rest = &rest[end..];
            }

            Some(InlineToken::Link {
                end, label, url, ..
            }) => {
                out.push(Hyperlink {
                    label: label.to_owned(),
                    url,
                });
                rest = &rest[end..];
            }

            None => break,
        }
    }
}

fn parse_inline(text: &str, base: Style, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;

    while !rest.is_empty() {
        let Some(token) = next_inline_token(rest) else {
            spans.push(Span::styled(rest.to_owned(), base));
            break;
        };

        let start = token.start();
        if start > 0 {
            spans.push(Span::styled(rest[..start].to_owned(), base));
        }

        match token {
            InlineToken::Code { end, text, .. } => {
                spans.push(Span::styled(text.to_owned(), theme.markdown.inline_code));
                rest = &rest[end..];
            }

            InlineToken::Bold { end, text, .. } => {
                spans.push(Span::styled(
                    text.to_owned(),
                    base.add_modifier(Modifier::BOLD),
                ));
                rest = &rest[end..];
            }

            InlineToken::Link { end, label, .. } => {
                spans.push(Span::styled(
                    label.to_owned(),
                    base.patch(theme.markdown.link),
                ));
                rest = &rest[end..];
            }
        }
    }

    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ratatui::style::Modifier;

    use crate::style::theme::Theme;

    use super::{
        MarkdownCache, THEMATIC_BREAK_RULE, complete_blocks_len, is_thematic_break,
        render_markdown, render_markdown_incremental,
    };

    #[test]
    fn render_markdown_styles_headings_bullets_inline_and_fenced_code() {
        let theme = Theme::default();
        let md = indoc! {"
            # Summary
            - Run `cargo test` with **bold**
            ```rust
            fn main() {}
            ```
        "}
        .trim_end();

        let lines = render_markdown(md, Some(("ox> ", theme.message.assistant_prefix)), &theme);
        assert_eq!(lines.len(), 5);

        // First line has prefix + heading
        assert_eq!(lines[0].spans[0].content, "ox> ");
        assert_eq!(lines[0].spans[1].content, "Summary");
        assert_eq!(lines[0].spans[1].style, theme.markdown.heading);

        // Bullet line has bullet + inline code + bold
        assert_eq!(lines[1].spans[0].content, "• ");
        assert_eq!(lines[1].spans[2].content, "cargo test");
        assert_eq!(lines[1].spans[2].style, theme.markdown.inline_code);
        assert!(
            lines[1].spans[4]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );

        // Fenced code block
        assert_eq!(lines[2].spans[0].content, "┌─ rust ");
        assert_eq!(lines[3].spans[0].content, "│ ");
        assert_eq!(lines[3].spans[1].content, "fn");
        assert_eq!(lines[3].spans[1].style, theme.code.keyword);
        assert_eq!(lines[3].spans[2].content, " main() {}");
        assert_eq!(lines[4].spans[0].content, "└───");
    }

    #[test]
    fn render_markdown_styles_blockquotes_and_thematic_breaks() {
        let theme = Theme::default();
        let md = indoc! {"
            > Quoted with `code`
            >
            ---
            ***
            ___
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        assert_eq!(lines.len(), 5);

        // Blockquote with inline code
        assert_eq!(lines[0].spans[0].content, "│ ");
        assert_eq!(lines[0].spans[0].style, theme.markdown.blockquote);
        assert_eq!(lines[0].spans[1].content, "Quoted with ");
        assert_eq!(lines[0].spans[2].content, "code");
        assert_eq!(lines[0].spans[2].style, theme.markdown.inline_code);

        // Empty blockquote line
        assert_eq!(lines[1].spans[0].content, "│ ");

        // Thematic breaks
        for line in &lines[2..5] {
            assert_eq!(line.spans[0].content, THEMATIC_BREAK_RULE);
            assert_eq!(line.spans[0].style, theme.markdown.rule);
        }
    }

    #[test]
    fn render_markdown_incremental_matches_full_rendering_across_streaming_chunks() {
        let theme = Theme::default();
        let prefix = Some(("ox> ", theme.message.assistant_prefix));
        let full = indoc! {"
            # Plan
            > Important note
            ---
            - Step one with `ox`
            ```rust
            fn hello() {
                println!(\"hi\");
            }
            ```
            Done with **streaming**.
        "};

        let mut cache = MarkdownCache::new();
        for end in 0..=full.len() {
            if !full.is_char_boundary(end) {
                continue;
            }
            let slice = &full[..end];
            let incremental = render_markdown_incremental(&mut cache, slice, prefix, &theme);
            let expected = render_markdown(slice, prefix, &theme);
            assert_eq!(incremental, expected, "mismatch at byte offset {end}");
        }
        assert_eq!(cache.cached_len(), full.len());
    }

    #[test]
    fn render_markdown_incremental_resets_cache_on_theme_or_prefix_or_divergence() {
        let default_theme = Theme::default();
        let latte_theme =
            Theme::by_name("catppuccin-latte").expect("catppuccin-latte palette should load");
        let mut cache = MarkdownCache::new();

        let first = "# One\nTwo";
        let lines = render_markdown_incremental(&mut cache, first, None, &default_theme);
        assert_eq!(lines, render_markdown(first, None, &default_theme));
        assert!(cache.cached_len() > 0);

        // Theme change invalidates cache
        let latte_lines = render_markdown_incremental(&mut cache, first, None, &latte_theme);
        assert_eq!(latte_lines, render_markdown(first, None, &latte_theme));

        // Prefix change invalidates cache
        let prefixed = render_markdown_incremental(
            &mut cache,
            first,
            Some(("ox> ", latte_theme.message.assistant_prefix)),
            &latte_theme,
        );
        assert_eq!(
            prefixed,
            render_markdown(
                first,
                Some(("ox> ", latte_theme.message.assistant_prefix)),
                &latte_theme
            )
        );

        // Divergent text invalidates cache
        let diverged = "# Different\nBody";
        let diverged_lines = render_markdown_incremental(&mut cache, diverged, None, &latte_theme);
        assert_eq!(
            diverged_lines,
            render_markdown(diverged, None, &latte_theme)
        );
    }

    #[test]
    fn complete_blocks_len_defers_unclosed_fenced_code_blocks() {
        assert_eq!(complete_blocks_len("no newline yet"), 0);
        assert_eq!(complete_blocks_len("line 1\nline 2"), "line 1\n".len());

        let unclosed = indoc! {"
            intro
            ```rust
            fn main() {}
        "};
        assert_eq!(complete_blocks_len(unclosed), "intro\n".len());

        let closed_prefix = indoc! {"
            intro
            ```rust
            fn main() {}
            ```
        "};
        let closed_with_tail = indoc! {"
            intro
            ```rust
            fn main() {}
            ```
            tail
        "}
        .trim_end();
        assert_eq!(complete_blocks_len(closed_with_tail), closed_prefix.len());
    }

    #[test]
    fn is_thematic_break_validates_rule_syntax() {
        assert!(is_thematic_break("---"));
        assert!(is_thematic_break("- - -"));
        assert!(is_thematic_break("*****"));
        assert!(is_thematic_break("___"));
        assert!(!is_thematic_break("--"));
        assert!(!is_thematic_break("-*-"));
        assert!(!is_thematic_break("--- text"));
    }

    #[test]
    fn render_markdown_with_width_formats_code_fences_and_rules() {
        let theme = Theme::default();
        let cases = [
            (
                "labeled fence with width",
                indoc! {"
                    ```rust
                    fn main() {}
                    ```
                "}
                .trim_end(),
                Some(20),
                "╭─ rust ────────────",
                "╰───────────────────",
            ),
            (
                "unlabeled fence with width",
                indoc! {"
                    ```
                    plain
                    ```
                "}
                .trim_end(),
                Some(16),
                "╭───────────────",
                "╰───────────────",
            ),
        ];

        for (name, md, width, expected_open, expected_close) in cases {
            let lines = super::render_markdown_with_width(md, None, &theme, width);
            let rendered: Vec<String> = lines
                .iter()
                .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect();

            assert_eq!(
                rendered.first().map(String::as_str),
                Some(expected_open),
                "{name}"
            );
            assert_eq!(
                rendered.last().map(String::as_str),
                Some(expected_close),
                "{name}"
            );
        }
    }

    #[test]
    fn render_markdown_renders_gfm_table_borders_alignment_and_inline_styles() {
        let theme = Theme::default();
        let md = indoc! {"
            | Left | Center | Right |
            | :--- | :---: | ---: |
            | `ox` | **hi** | 7 |
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        assert_eq!(lines.len(), 5);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();

        assert_eq!(rendered[0], "┌──────┬────────┬───────┐");
        assert_eq!(rendered[1], "│ Left │ Center │ Right │");
        assert_eq!(rendered[2], "├──────┼────────┼───────┤");
        assert_eq!(rendered[3], "│ ox   │   hi   │     7 │");
        assert_eq!(rendered[4], "└──────┴────────┴───────┘");

        // Borders and header use dedicated table theme styles.
        assert_eq!(lines[0].spans[0].style, theme.markdown.table_border);
        assert_eq!(lines[2].spans[0].style, theme.markdown.table_border);
        assert_eq!(lines[4].spans[0].style, theme.markdown.table_border);
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|s| s.content == "Left" && s.style == theme.markdown.table_header)
        );

        // Inline code and bold inside body cells retain their styles.
        assert!(
            lines[3]
                .spans
                .iter()
                .any(|s| s.content == "ox" && s.style == theme.markdown.inline_code)
        );
        assert!(
            lines[3]
                .spans
                .iter()
                .any(|s| s.content == "hi" && s.style.add_modifier.contains(Modifier::BOLD))
        );
    }

    #[test]
    fn render_markdown_aligns_cjk_and_emoji_table_cells_by_display_width() {
        let theme = Theme::default();
        let md = indoc! {"
            | Lang | Tag |
            | :--- | ---: |
            | 日本語 | 🦀 |
            | Rust | ok |
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        assert_eq!(lines.len(), 6);

        let widths: Vec<usize> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
                    .sum()
            })
            .collect();

        let expected_width = widths[0];
        for (idx, w) in widths.iter().enumerate() {
            assert_eq!(
                *w, expected_width,
                "row {idx} display width should match top border"
            );
        }
    }

    #[test]
    fn render_markdown_truncates_narrow_table_with_multibyte_utf8_without_panicking() {
        let theme = Theme::default();
        let md = indoc! {"
            | Column | Description |
            | --- | --- |
            | 日本語テスト | 🦀 very long description |
        "}
        .trim_end();

        let lines = super::render_markdown_with_width(md, None, &theme, Some(20));
        assert_eq!(lines.len(), 5);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();

        assert!(rendered[3].contains('…'));
        for (idx, row) in rendered.iter().enumerate() {
            assert!(
                unicode_width::UnicodeWidthStr::width(row.as_str()) <= 20,
                "row {idx} exceeded max width 20: {row:?}"
            );
        }
    }

    #[test]
    fn render_markdown_handles_uneven_table_row_column_counts() {
        let theme = Theme::default();
        let md = indoc! {"
            | A | B | C |
            | --- | --- | --- |
            | only |
            | x | y | z | extra |
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        assert_eq!(lines.len(), 6);

        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();

        // Short row is padded with empty cells so all borders align.
        assert_eq!(rendered[0].chars().count(), rendered[3].chars().count());
        assert_eq!(rendered[0].chars().count(), rendered[4].chars().count());
    }

    #[test]
    fn render_markdown_incremental_matches_full_for_tables_and_multiline_code() {
        let theme = Theme::default();
        let prefix = Some(("ox> ", theme.message.assistant_prefix));
        let full = indoc! {"
            | Key | Value |
            | :--- | ---: |
            | `a` | 1 |
            ```rust
            /* multi
            line */
            fn run() -> usize { 42 }
            ```
            Done.
        "};

        let mut cache = MarkdownCache::new();
        for end in 0..=full.len() {
            if !full.is_char_boundary(end) {
                continue;
            }
            let slice = &full[..end];
            let incremental = render_markdown_incremental(&mut cache, slice, prefix, &theme);
            let expected = render_markdown(slice, prefix, &theme);
            assert_eq!(incremental, expected, "mismatch at byte offset {end}");
        }
        assert_eq!(cache.cached_len(), full.len());
    }

    #[test]
    fn render_markdown_incremental_matches_full_for_leading_pipe_free_table() {
        let theme = Theme::default();
        let full = indoc! {"
            a | b
            ---|---
            1 | 2
            Done.
        "};

        let mut cache = MarkdownCache::new();
        for end in 0..=full.len() {
            if !full.is_char_boundary(end) {
                continue;
            }
            let slice = &full[..end];
            let incremental = render_markdown_incremental(&mut cache, slice, None, &theme);
            let expected = render_markdown(slice, None, &theme);
            assert_eq!(incremental, expected, "mismatch at byte offset {end}");
        }
        assert_eq!(cache.cached_len(), full.len());
    }

    #[test]
    fn format_osc8_wraps_label_with_escape_sequence() {
        assert_eq!(
            super::format_osc8("https://example.com", "Example"),
            "\x1b]8;;https://example.com\x1b\\Example\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn render_markdown_renders_inline_links_without_escape_bytes_and_extracts_links() {
        let theme = Theme::default();
        let md = indoc! {"
            See [docs](https://example.com/docs), https://example.com/bare., and hakula139/oxide-code#1007.
            Skip `https://ignored.example.com` and code blocks:
            ```
            https://also-ignored.example.com
            ```
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        let first_line = &lines[0];
        for span in &first_line.spans {
            assert!(
                !span.content.contains('\x1b'),
                "Ratatui spans must never contain escape bytes: {:?}",
                span.content
            );
        }

        let link_spans: Vec<&str> = first_line
            .spans
            .iter()
            .filter(|s| {
                s.style.fg == theme.markdown.link.fg
                    && s.style.add_modifier.contains(Modifier::UNDERLINED)
            })
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(
            link_spans,
            vec![
                "docs",
                "https://example.com/bare",
                "hakula139/oxide-code#1007",
            ]
        );

        let extracted = super::extract_links(md);
        assert_eq!(
            extracted,
            vec![
                super::Hyperlink {
                    label: "docs".into(),
                    url: "https://example.com/docs".into(),
                },
                super::Hyperlink {
                    label: "https://example.com/bare".into(),
                    url: "https://example.com/bare".into(),
                },
                super::Hyperlink {
                    label: "hakula139/oxide-code#1007".into(),
                    url: "https://github.com/hakula139/oxide-code/issues/1007".into(),
                },
            ]
        );
    }

    #[test]
    fn render_markdown_underlines_links_inside_gfm_tables() {
        let theme = Theme::default();
        let md = indoc! {"
            | Item | Link |
            | --- | --- |
            | Guide | [docs](https://example.com) |
            | Plain | text |
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        assert_eq!(lines.len(), 6);
        for line in &lines {
            for span in &line.spans {
                assert!(
                    !span.content.contains('\x1b'),
                    "table spans must never contain escape bytes: {:?}",
                    span.content
                );
            }
        }

        let docs_span = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content == "docs")
            .expect("table link span");
        assert_eq!(docs_span.style.fg, theme.markdown.link.fg);
        assert!(docs_span.style.add_modifier.contains(Modifier::UNDERLINED));

        let row_widths: Vec<usize> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()))
                    .sum()
            })
            .collect();
        assert!(
            row_widths.iter().all(|&w| w == row_widths[0]),
            "all table rows must preserve exact column alignment: {row_widths:?}"
        );
    }

    #[test]
    fn extract_links_handles_http_file_punctuation_and_rejects_malformed_inputs() {
        let md = indoc! {"
            Visit http://example.com/a, (file:///tmp/notes.md), and [ok](https://example.com/ok).
            Ignore https:// and http://. and [empty]() and [bad](a b).
            Use https:// prefix, e.g. https://example.com/after-bare-scheme.
            Reject foo/bar#123abc foo/#123 /bar#123 bad!owner/repo#123 .owner/repo#123 owner/.repo#123.
            Accept (owner/repo#42) at boundary.
        "}
        .trim_end();

        let extracted = super::extract_links(md);
        assert_eq!(
            extracted,
            vec![
                super::Hyperlink {
                    label: "http://example.com/a".into(),
                    url: "http://example.com/a".into(),
                },
                super::Hyperlink {
                    label: "file:///tmp/notes.md".into(),
                    url: "file:///tmp/notes.md".into(),
                },
                super::Hyperlink {
                    label: "ok".into(),
                    url: "https://example.com/ok".into(),
                },
                super::Hyperlink {
                    label: "https://example.com/after-bare-scheme".into(),
                    url: "https://example.com/after-bare-scheme".into(),
                },
                super::Hyperlink {
                    label: "owner/repo#42".into(),
                    url: "https://github.com/owner/repo/issues/42".into(),
                },
            ]
        );
    }

    #[test]
    fn render_markdown_incremental_matches_full_with_inline_links() {
        let theme = Theme::default();
        let prefix = Some(("ox> ", theme.message.assistant_prefix));
        let full = indoc! {"
            See [docs](https://example.com) and http://example.com/path.
            Ref hakula139/oxide-code#1007 and `https://ignored.example.com`.
            Done.
        "};

        let mut cache = MarkdownCache::new();
        for end in 0..=full.len() {
            if !full.is_char_boundary(end) {
                continue;
            }
            let slice = &full[..end];
            let incremental = render_markdown_incremental(&mut cache, slice, prefix, &theme);
            let expected = render_markdown(slice, prefix, &theme);
            assert_eq!(incremental, expected, "mismatch at byte offset {end}");
        }
        assert_eq!(cache.cached_len(), full.len());
    }

    #[test]
    fn extract_links_finds_links_inside_bold_spans() {
        let extracted = super::extract_links("See **[docs](https://example.com)** for details.");
        assert_eq!(
            extracted,
            vec![super::Hyperlink {
                label: "docs".into(),
                url: "https://example.com".into(),
            }]
        );
    }
}
